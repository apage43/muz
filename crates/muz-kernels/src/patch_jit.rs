use crate::patch_interp::{Backend, PatchError, STRIDE, node};
use cranelift_codegen::{
    ir::{AbiParam, InstBuilder, MemFlagsData, types},
    settings::{self, Configurable},
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module, default_libcall_names};
use muz_types::{PatchOp, PatchProgram};

type Step = unsafe extern "C" fn(*mut f32, *mut f32, *const f32, f32, f32, f32, f32);
pub struct Native {
    module: Option<JITModule>,
    step: Step,
}
impl Drop for Native {
    fn drop(&mut self) {
        if let Some(module) = self.module.take() {
            // Exclusive ownership of the private entry point ends here.
            unsafe { module.free_memory() }
        }
    }
}
unsafe extern "C" fn run_node(
    op: *const PatchOp,
    r: *const f32,
    s: *mut f32,
    n: usize,
    m: usize,
    base: usize,
    gate: f32,
    rate: f32,
) -> f32 {
    // The compiler embeds the validated program's immutable instruction addresses and arena sizes.
    unsafe {
        node(
            &*op,
            std::slice::from_raw_parts(r, n),
            std::slice::from_raw_parts_mut(s, m),
            base,
            gate,
            rate,
        )
    }
}
impl Native {
    pub(crate) fn compile(p: &PatchProgram) -> Result<Self, PatchError> {
        let err = |_| PatchError::UnsupportedTarget;
        let mut flags = settings::builder();
        flags.set("use_colocated_libcalls", "false").map_err(err)?;
        flags.set("is_pic", "false").map_err(err)?;
        let isa = cranelift_native::builder()
            .map_err(|_| PatchError::UnsupportedTarget)?
            .finish(settings::Flags::new(flags))
            .map_err(|_| PatchError::UnsupportedTarget)?;
        let mut builder = JITBuilder::with_isa(isa, default_libcall_names());
        builder.symbol("mz_node", run_node as *const u8);
        let mut module = JITModule::new(builder);
        let ptr = module.target_config().pointer_type();
        let f = types::F32;
        let mut sig = module.make_signature();
        sig.params
            .extend([ptr, ptr, ptr, f, f, f, f].map(AbiParam::new));
        let mut helper = module.make_signature();
        helper
            .params
            .extend([ptr, ptr, ptr, ptr, ptr, ptr, f, f].map(AbiParam::new));
        helper.returns.push(AbiParam::new(f));
        let fail = |_| PatchError::UnsupportedTarget;
        let cb = module
            .declare_function("mz_node", Linkage::Import, &helper)
            .map_err(fail)?;
        let entry = module
            .declare_function("step", Linkage::Local, &sig)
            .map_err(fail)?;
        let mut ctx = module.make_context();
        ctx.func.signature = sig;
        let callback = module.declare_func_in_func(cb, &mut ctx.func);
        let mut fc = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fc);
        let block = b.create_block();
        b.switch_to_block(block);
        b.append_block_params_for_function_params(block);
        let args = b.block_params(block).to_vec();
        let n = b.ins().iconst(ptr, p.ops.len() as i64);
        let base = b.ins().iconst(ptr, i64::from(p.state_f32_slots));
        let m = b.ins().iconst(
            ptr,
            (p.state_f32_slots as usize + p.delay_line_slots as usize * STRIDE) as i64,
        );
        let mut regs = Vec::with_capacity(p.ops.len());
        let flags = MemFlagsData::trusted();
        for (i, op) in p.ops.iter().enumerate() {
            use PatchOp::*;
            let at = |j: u16| regs[j as usize];
            let value = match op {
                &Const(v) => b.ins().f32const(v),
                &Param(idx) => b.ins().load(f, flags, args[2], i32::from(idx.0) * 4),
                NoteFreq => args[3],
                NoteVelocity => args[4],
                NoteGate => args[5],
                &DetuneRatio { cents } => b.ins().f32const(2f32.powf(cents / 1200.)),
                &Add(a, c) => b.ins().fadd(at(a), at(c)),
                &Sub(a, c) => b.ins().fsub(at(a), at(c)),
                &Mul(a, c) => b.ins().fmul(at(a), at(c)),
                &Div(a, c) => b.ins().fdiv(at(a), at(c)),
                _ => {
                    let address = b.ins().iconst(ptr, op as *const _ as usize as i64);
                    let call = b.ins().call(
                        callback,
                        &[address, args[0], args[1], n, m, base, args[5], args[6]],
                    );
                    b.inst_results(call)[0]
                }
            };
            b.ins().store(flags, value, args[0], (i * 4) as i32);
            regs.push(value);
        }
        b.ins().return_(&[]);
        b.seal_all_blocks();
        b.finalize(module.target_config());
        module.define_function(entry, &mut ctx).map_err(fail)?;
        module.finalize_definitions().map_err(fail)?;
        // The entry signature above uses the native C calling convention.
        let step =
            unsafe { std::mem::transmute::<*const u8, Step>(module.get_finalized_function(entry)) };
        Ok(Self {
            module: Some(module),
            step,
        })
    }
}
impl Backend for Native {
    fn step(
        &self,
        _: &PatchProgram,
        r: &mut [f32],
        s: &mut [f32],
        p: &[f32],
        [freq, vel, gate, rate]: [f32; 4],
    ) {
        // Patch owns the original immutable program and disjoint, pre-sized voice arenas.
        unsafe {
            (self.step)(
                r.as_mut_ptr(),
                s.as_mut_ptr(),
                p.as_ptr(),
                freq,
                vel,
                gate,
                rate,
            )
        }
    }
}
