use crate::patch_interp::{Backend, PatchError, StepContext};
use cranelift_codegen::{
    ir::{AbiParam, InstBuilder, MemFlagsData, types},
    settings::{self, Configurable},
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module, default_libcall_names};
use muz_types::{PatchOp, PatchProgram};
use std::ffi::c_void;

type Step = unsafe extern "C" fn(*mut f32, *mut c_void, *const f32, f32, f32, f32);
pub struct Native {
    module: Option<JITModule>,
    step: Option<Step>,
}
impl Drop for Native {
    fn drop(&mut self) {
        if let Some(module) = self.module.take() {
            // Exclusive ownership of the private entry point ends here.
            unsafe { module.free_memory() }
        }
    }
}
unsafe extern "C" fn run_node(frame: *mut c_void, regs: *const f32, index: usize) -> f32 {
    // The private entry point receives these disjoint arenas from try_step.
    // It only reads registers written by preceding instructions.
    unsafe {
        let frame = &mut *frame.cast::<StepContext<'_>>();
        frame.eval(index, std::slice::from_raw_parts(regs, frame.len()))
    }
}
impl Native {
    pub(crate) fn compile(p: &PatchProgram) -> Self {
        Self::compile_inner(p).unwrap_or(Self {
            module: None,
            step: None,
        })
    }

    fn compile_inner(p: &PatchProgram) -> Result<Self, PatchError> {
        use PatchOp::*;
        let callbacks = p
            .ops
            .iter()
            .filter(|op| {
                !matches!(
                    op,
                    Const(_)
                        | Param(_)
                        | NoteFreq
                        | NoteVelocity
                        | NoteGate
                        | DetuneRatio { .. }
                        | Add(..)
                        | Sub(..)
                        | Mul(..)
                        | Div(..)
                        | Abs(_)
                )
            })
            .count();
        // Prefer the interpreter when more than one in eight ops would call back into it.
        if callbacks.saturating_mul(8) > p.ops.len() {
            return Err(PatchError::UnsupportedTarget);
        }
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
            .extend([ptr, ptr, ptr, f, f, f].map(AbiParam::new));
        let mut helper = module.make_signature();
        helper.params.extend([ptr, ptr, ptr].map(AbiParam::new));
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
                &Abs(a) => b.ins().fabs(at(a)),
                _ => {
                    let index = b.ins().iconst(ptr, i as i64);
                    let call = b.ins().call(callback, &[args[1], args[0], index]);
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
            step: Some(step),
        })
    }
}
impl Backend for Native {
    fn try_step(&self, r: &mut [f32], frame: &mut StepContext<'_>) -> bool {
        let Some(step) = self.step else {
            return false;
        };
        let [freq, vel, gate, _] = frame.note();
        let params = frame.params.as_ptr();
        // The code and these pre-sized arenas belong to the same validated program.
        unsafe {
            step(
                r.as_mut_ptr(),
                (frame as *mut StepContext<'_>).cast(),
                params,
                freq,
                vel,
                gate,
            )
        }
        true
    }
}
