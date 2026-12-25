//! Cranelift backend for patch programs.
//!
//! Instructions are emitted as native code that reads and writes the per-voice
//! arenas the interpreter snapshots, delay lines included, so the two backends
//! exchange state freely. Each lowering mirrors the interpreter's operation
//! order exactly; transcendental functions reach the same maths-library entry
//! points. Wavetables, shaper tables and sample zones are read natively from
//! the same flattened arrays. No instruction calls back into the interpreter.
//! Delay lines are written natively after every instruction has run, in the
//! same order as the interpreter's `finish`.

use crate::patch_interp::{
    Assets, BAND_SCALE, BANDS, Backend, BandSelection, DELAY_HEADER, DelayLayout, DelayWritePlan,
    LINE, Level, NodeState, PatchError, STRING_STRIDE, StepContext, Zone, detune_ratio,
    exponential_curve_scale, footprint, needs, patch_pow, segment_seconds, validate,
};
use cranelift_codegen::{
    CodegenError,
    ir::{
        AbiParam, BlockArg, FuncRef, Function, InstBuilder, MemFlagsData, SourceLoc, Type, Value,
        condcodes::{FloatCC, IntCC},
        entities::AnyEntity,
        types,
    },
    settings::{self, Configurable},
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module, ModuleError, default_libcall_names};
use muz_types::{PatchOp, PatchProgram};
use std::{
    f32::consts::{PI, TAU},
    mem::{offset_of, size_of},
    ops::Range,
    sync::{Arc, Mutex},
};

mod cache;

const F32: Type = types::F32;
const F64: Type = types::F64;
const I32: Type = types::I32;
const I64: Type = types::I64;
const NO_ARGS: &[BlockArg] = &[];

/// Where native compilation of a validated program stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitStage {
    Settings,
    Declare,
    Define,
    Finalize,
}

/// How a compiled program's instructions were lowered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitReport {
    /// Instructions emitted as native code, including direct maths-library calls.
    pub native_ops: usize,
    /// Instructions that call back into the interpreter once per sample. No
    /// instruction does any more; the count is kept for callers that report it.
    pub interpreted_ops: usize,
}

// One voice's view of a sample, shared with native code by fixed offsets.
#[repr(C)]
pub(crate) struct Frame {
    pub(crate) state: *mut f32,
    pub(crate) cursors: *mut u32,
    pub(crate) nodes: *mut NodeState,
    pub(crate) bands: *mut BandSelection,
    pub(crate) params: *const f32,
    pub(crate) expression: *const f32,
    // Delay line placement, which follows the sample rate.
    pub(crate) delay: *const DelayLayout,
    // The flattened wavetable and shaper tables.
    pub(crate) waves: *const [f32; 4],
    pub(crate) rows: *const [Level; BANDS],
    pub(crate) shapes: *const f64,
    // The sample zones, each with a pointer to its file's frames.
    pub(crate) zones: *const Zone,
    pub(crate) note: [f32; 4],
    pub(crate) pitch: f32,
    pub(crate) target: f32,
    pub(crate) age: f32,
    pub(crate) beats: f32,
    pub(crate) seconds: f32,
    pub(crate) tempo: f32,
    pub(crate) input: [f32; 2],
    pub(crate) voice_age: f32,
    pub(crate) voice: u32,
    pub(crate) scratch: [f32; 2],
}

// Element counts of the arenas a compiled program addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Arenas {
    pub(crate) regs: usize,
    pub(crate) state: usize,
    pub(crate) cursors: usize,
    pub(crate) nodes: usize,
    pub(crate) bands: usize,
    pub(crate) params: usize,
    pub(crate) expression: usize,
    // Delay lines whose placement lies inside the state arena.
    pub(crate) delays: usize,
    // Lengths of the flattened tables.
    pub(crate) waves: usize,
    pub(crate) rows: usize,
    pub(crate) shapes: usize,
    pub(crate) zones: usize,
}

type Step = unsafe extern "C" fn(*mut f32, *mut Frame);

/// A kernel's compiled program. Kernels running identical programs share one
/// compilation (see the `cache` module).
pub struct Native {
    code: Arc<Code>,
}

// Native code for one program.
struct Code {
    // Only touched when the last kernel running this code drops it.
    module: Mutex<Option<JITModule>>,
    step: Step,
    arenas: Arenas,
    report: JitReport,
}
impl Drop for Code {
    fn drop(&mut self) {
        let module = self.module.get_mut().unwrap_or_else(|e| e.into_inner());
        if let Some(module) = module.take() {
            // The last owner of the private entry point is gone.
            unsafe { module.free_memory() }
        }
    }
}

static CODE: cache::Cache<Code> = cache::Cache::new();

// The interpreter reaches the platform maths library through these `f32`
// methods. Native code calls the same entry points, which keeps transcendental
// results bit-identical between the backends.
#[derive(Clone, Copy)]
enum Math {
    Tanh,
    Sin,
    Tan,
    Exp,
    ExpM1,
    Exp2,
    Log2,
}
extern "C" fn math_tanh(x: f32) -> f32 {
    x.tanh()
}
extern "C" fn math_sin(x: f32) -> f32 {
    x.sin()
}
extern "C" fn math_tan(x: f32) -> f32 {
    x.tan()
}
extern "C" fn math_exp(x: f32) -> f32 {
    x.exp()
}
extern "C" fn math_exp_m1(x: f32) -> f32 {
    x.exp_m1()
}
extern "C" fn math_exp2(x: f32) -> f32 {
    x.exp2()
}
extern "C" fn math_log2(x: f32) -> f32 {
    x.log2()
}
// The sample reader's `f64` operations, through the same entry points as the
// interpreter.
extern "C" fn math_exp2_f64(x: f64) -> f64 {
    x.exp2()
}
extern "C" fn math_rem_euclid_f64(x: f64, y: f64) -> f64 {
    x.rem_euclid(y)
}
unsafe extern "C" fn math_sin_cos(x: f32, out: *mut f32) {
    let (sin, cos) = x.sin_cos();
    // `out` addresses the two scratch slots of the caller's frame.
    unsafe {
        out.write(sin);
        out.add(1).write(cos);
    }
}
const MATH: [&str; 7] = [
    "mz_tanh", "mz_sin", "mz_tan", "mz_exp", "mz_expm1", "mz_exp2", "mz_log2",
];

#[cfg(test)]
thread_local! {
    // Forces the named stage to fail so tests can observe the reported outcome.
    pub(crate) static FAIL_AT: std::cell::Cell<Option<JitStage>> =
        const { std::cell::Cell::new(None) };
    // Emits code the verifier refuses for the named instruction.
    pub(crate) static BREAK_OP: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

fn stage<T, E>(stage: JitStage, result: Result<T, E>) -> Result<T, PatchError> {
    #[cfg(test)]
    if FAIL_AT.get() == Some(stage) {
        return Err(PatchError::Jit { stage, op: None });
    }
    result.map_err(|_| PatchError::Jit { stage, op: None })
}

// The instruction whose code the verifier refused: each instruction's code
// carries the instruction index as its source location.
fn refused_op(func: &Function, error: &ModuleError) -> Option<u16> {
    let ModuleError::Compilation(CodegenError::Verifier(errors)) = error else {
        return None;
    };
    errors.0.iter().find_map(|e| {
        let inst = match e.location {
            AnyEntity::Inst(inst) => inst,
            AnyEntity::Value(v) => func.dfg.value_def(v).inst()?,
            _ => return None,
        };
        let loc = func.srcloc(inst);
        (!loc.is_default()).then(|| loc.bits() as u16)
    })
}

impl Native {
    // `slots` and `nodes` are the per-instruction node indices and node count
    // of the plan the program runs under, and `writes` its delay-line writes.
    // A program another live kernel already runs reuses that kernel's code.
    pub(crate) fn compile(
        p: &PatchProgram,
        slots: &[usize],
        nodes: usize,
        writes: &[DelayWritePlan],
        assets: &Assets,
    ) -> Result<Self, PatchError> {
        check(p, slots, nodes, writes, assets)?;
        let generate = || Code::generate(p, slots, nodes, writes, assets);
        #[cfg(test)]
        if FAIL_AT.get().is_some() || BREAK_OP.get().is_some() {
            // Injected failures belong to this compilation alone.
            return Ok(Self {
                code: Arc::new(generate()?),
            });
        }
        let code = CODE.get_or_compile(cache::key(p), generate)?;
        Ok(Self { code })
    }

    pub(crate) fn report(&self) -> JitReport {
        self.code.report
    }

    #[cfg(test)]
    pub(crate) fn arenas(&self) -> Arenas {
        self.code.arenas
    }

    /// Whether `other` runs this kernel's compiled code.
    #[cfg(test)]
    pub(crate) fn shares_code_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.code, &other.code)
    }
}

// The plan and assets a program is compiled against must be the program's own.
fn check(
    p: &PatchProgram,
    slots: &[usize],
    nodes: usize,
    writes: &[DelayWritePlan],
    assets: &Assets,
) -> Result<(), PatchError> {
    validate(p)?;
    if slots.len() != p.ops.len()
        || assets.waves.tables.len() != p.wavetables.len()
        || assets.shapes.tables.len() != p.shape_tables.len()
        || assets.zones.len() != p.sample_zones.len()
    {
        return Err(PatchError::InvalidProgram { op: None });
    }
    if let Some(i) = p
        .ops
        .iter()
        .zip(slots)
        .position(|(op, &slot)| footprint(op, p).node && slot >= nodes)
    {
        return Err(PatchError::InvalidProgram { op: Some(i as u16) });
    }
    if let Some(w) = writes.iter().find(|w| {
        w.slot >= usize::from(p.delay_line_slots)
            || [w.input, w.feedback, w.damping]
                .into_iter()
                .chain(w.tap)
                .any(|r| r >= p.ops.len())
    }) {
        return Err(PatchError::InvalidProgram {
            op: u16::try_from(w.op).ok(),
        });
    }
    Ok(())
}

impl Code {
    fn generate(
        p: &PatchProgram,
        slots: &[usize],
        nodes: usize,
        writes: &[DelayWritePlan],
        assets: &Assets,
    ) -> Result<Self, PatchError> {
        let mut flags = settings::builder();
        for (name, value) in [
            ("use_colocated_libcalls", "false"),
            ("opt_level", "speed"),
            ("is_pic", "false"),
        ] {
            stage(JitStage::Settings, flags.set(name, value))?;
        }
        let isa = stage(
            JitStage::Settings,
            cranelift_native::builder()
                .map_err(|_| PatchError::UnsupportedTarget)?
                .finish(settings::Flags::new(flags)),
        )?;
        let mut builder = JITBuilder::with_isa(isa, default_libcall_names());
        builder.symbol("mz_pow", patch_pow as *const u8);
        builder.symbol("mz_sin_cos", math_sin_cos as *const u8);
        builder.symbol("mz_exp2_f64", math_exp2_f64 as *const u8);
        builder.symbol("mz_rem_euclid_f64", math_rem_euclid_f64 as *const u8);
        let entries: [extern "C" fn(f32) -> f32; 7] = [
            math_tanh,
            math_sin,
            math_tan,
            math_exp,
            math_exp_m1,
            math_exp2,
            math_log2,
        ];
        for (name, entry) in MATH.into_iter().zip(entries) {
            builder.symbol(name, entry as *const u8);
        }
        let mut module = JITModule::new(builder);
        let ptr = module.target_config().pointer_type();
        let mut sig = module.make_signature();
        sig.params.extend([ptr, ptr].map(AbiParam::new));
        let mut unary = module.make_signature();
        unary.params.push(AbiParam::new(F32));
        unary.returns.push(AbiParam::new(F32));
        let mut pair = module.make_signature();
        pair.params.extend([F32, ptr].map(AbiParam::new));
        let mut unary64 = module.make_signature();
        unary64.params.push(AbiParam::new(F64));
        unary64.returns.push(AbiParam::new(F64));
        let mut binary = module.make_signature();
        binary.params.extend([F32, F32].map(AbiParam::new));
        binary.returns.push(AbiParam::new(F32));
        let mut binary64 = module.make_signature();
        binary64.params.extend([F64, F64].map(AbiParam::new));
        binary64.returns.push(AbiParam::new(F64));
        let mut import = |name: &str, signature| {
            stage(
                JitStage::Declare,
                module.declare_function(name, Linkage::Import, signature),
            )
        };
        let pow = import("mz_pow", &binary)?;
        let sin_cos = import("mz_sin_cos", &pair)?;
        let exp2_64 = import("mz_exp2_f64", &unary64)?;
        let rem_euclid_64 = import("mz_rem_euclid_f64", &binary64)?;
        let mut math = Vec::with_capacity(MATH.len());
        for name in MATH {
            math.push(import(name, &unary)?);
        }
        let entry = stage(
            JitStage::Declare,
            module.declare_function("step", Linkage::Local, &sig),
        )?;
        let mut ctx = module.make_context();
        ctx.func.signature = sig;
        let pow = module.declare_func_in_func(pow, &mut ctx.func);
        let sin_cos = module.declare_func_in_func(sin_cos, &mut ctx.func);
        let exp2_64 = module.declare_func_in_func(exp2_64, &mut ctx.func);
        let rem_euclid_64 = module.declare_func_in_func(rem_euclid_64, &mut ctx.func);
        let math: Vec<_> = math
            .into_iter()
            .map(|id| module.declare_func_in_func(id, &mut ctx.func))
            .collect();
        let mut fc = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fc);
        let block = b.create_block();
        b.switch_to_block(block);
        b.append_block_params_for_function_params(block);
        let args = b.block_params(block).to_vec();
        let mem = MemFlagsData::trusted();
        let field = |b: &mut FunctionBuilder<'_>, ty, offset: usize| {
            b.ins().load(ty, mem, args[1], offset as i32)
        };
        let scalar = |b: &mut FunctionBuilder<'_>, offset: usize| field(b, F32, offset);
        let note = offset_of!(Frame, note);
        let input = offset_of!(Frame, input);
        let mut g = Gen {
            mem,
            ptr,
            slots,
            math,
            pow,
            sin_cos,
            exp2_64,
            rem_euclid_64,
            regs: args[0],
            frame: args[1],
            state: field(&mut b, ptr, offset_of!(Frame, state)),
            cursors: field(&mut b, ptr, offset_of!(Frame, cursors)),
            nodes: field(&mut b, ptr, offset_of!(Frame, nodes)),
            bands: field(&mut b, ptr, offset_of!(Frame, bands)),
            waves: field(&mut b, ptr, offset_of!(Frame, waves)),
            rows: field(&mut b, ptr, offset_of!(Frame, rows)),
            shapes: field(&mut b, ptr, offset_of!(Frame, shapes)),
            zones: field(&mut b, ptr, offset_of!(Frame, zones)),
            sharing: shared_positions(p),
            shared: vec![None; p.ops.len()],
            assets,
            params: field(&mut b, ptr, offset_of!(Frame, params)),
            expression: field(&mut b, ptr, offset_of!(Frame, expression)),
            delay: field(&mut b, ptr, offset_of!(Frame, delay)),
            strings: usize::from(p.state_f32_slots),
            freq: scalar(&mut b, note),
            velocity: scalar(&mut b, note + 4),
            gate: scalar(&mut b, note + 8),
            rate: scalar(&mut b, note + 12),
            pitch: scalar(&mut b, offset_of!(Frame, pitch)),
            target: scalar(&mut b, offset_of!(Frame, target)),
            age: scalar(&mut b, offset_of!(Frame, age)),
            beats: scalar(&mut b, offset_of!(Frame, beats)),
            seconds: scalar(&mut b, offset_of!(Frame, seconds)),
            tempo: scalar(&mut b, offset_of!(Frame, tempo)),
            input: [scalar(&mut b, input), scalar(&mut b, input + 4)],
            voice_age: scalar(&mut b, offset_of!(Frame, voice_age)),
            voice: field(&mut b, I32, offset_of!(Frame, voice)),
            b,
        };
        let mut regs = Vec::with_capacity(p.ops.len());
        let mut report = JitReport {
            native_ops: 0,
            interpreted_ops: 0,
        };
        for (i, op) in p.ops.iter().enumerate() {
            g.b.set_srcloc(SourceLoc::new(i as u32));
            let value = g.lower(i, op, &regs);
            report.native_ops += 1;
            #[cfg(test)]
            let value = if BREAK_OP.get() == Some(i) && !matches!(op, PatchOp::DelayWrite { .. }) {
                // An integer add of floats, which the verifier refuses.
                g.b.ins().iadd(value, value)
            } else {
                value
            };
            g.b.ins().store(mem, value, g.regs, (i * 4) as i32);
            regs.push(value);
        }
        for write in writes {
            g.b.set_srcloc(SourceLoc::new(write.op as u32));
            g.delay_write(write, &regs);
            #[cfg(test)]
            if BREAK_OP.get() == Some(write.op) {
                let x = g.k(0.);
                g.b.ins().iadd(x, x);
            }
        }
        g.b.set_srcloc(SourceLoc::default());
        g.b.ins().return_(&[]);
        g.b.seal_all_blocks();
        g.b.finalize(module.target_config());
        stage(JitStage::Define, Ok::<(), ()>(()))?;
        if let Err(error) = module.define_function(entry, &mut ctx) {
            return Err(PatchError::Jit {
                stage: JitStage::Define,
                op: refused_op(&ctx.func, &error),
            });
        }
        stage(JitStage::Finalize, module.finalize_definitions())?;
        // The entry signature above uses the native C calling convention.
        let step =
            unsafe { std::mem::transmute::<*const u8, Step>(module.get_finalized_function(entry)) };
        let needs = needs(p);
        Ok(Self {
            module: Mutex::new(Some(module)),
            step,
            arenas: Arenas {
                regs: p.ops.len(),
                // Waveguide strings keep their lines after the state slots.
                state: usize::from(p.state_f32_slots)
                    + if needs.strings {
                        STRING_STRIDE * usize::from(p.delay_line_slots)
                    } else {
                        0
                    },
                cursors: usize::from(p.delay_line_slots),
                nodes,
                bands: p
                    .ops
                    .iter()
                    .zip(slots)
                    .filter(|(op, _)| footprint(op, p).band)
                    .map(|(_, &slot)| slot + 1)
                    .max()
                    .unwrap_or(0),
                params: needs.params,
                expression: needs.expression,
                // Every line the code reads or writes.
                delays: needs
                    .lines
                    .max(writes.iter().map(|w| w.slot + 1).max().unwrap_or(0)),
                waves: assets.waves.data.len(),
                rows: assets.waves.rows.len(),
                shapes: assets.shapes.data.len(),
                zones: assets.zones.len(),
            },
            report,
        })
    }
}
impl Backend for Native {
    fn step(&self, r: &mut [f32], frame: &mut StepContext<'_>) {
        let need = self.code.arenas;
        let have = frame.arenas(r.len());
        // The code addresses these arenas by offsets fixed at compile time.
        assert!(
            have.regs == need.regs
                && have.state >= need.state
                && have.cursors >= need.cursors
                && have.nodes >= need.nodes
                && have.bands >= need.bands
                && have.waves == need.waves
                && have.rows == need.rows
                && have.shapes == need.shapes
                && have.zones == need.zones
                && have.params >= need.params
                && have.expression >= need.expression
                && have.delays >= need.delays,
            "patch arenas do not match the compiled program"
        );
        let mut native = frame.native_frame();
        // The code and these checked arenas belong to the same validated program.
        unsafe { (self.code.step)(r.as_mut_ptr(), &mut native) }
    }
}

/// For the first sample reader of each zone list at each speed, the later readers of that
/// list at that speed, each with its channel. A reader picks its zone from its list by the
/// note, so the zone and position of these readers agree on every sample.
pub(crate) fn shared_positions(p: &PatchProgram) -> Vec<Vec<(usize, u8)>> {
    let same = |a: u16, b: u16| {
        let op = |r: u16| &p.ops[usize::from(r)];
        a == b || matches!((op(a), op(b)), (PatchOp::Const(x), PatchOp::Const(y)) if x == y)
    };
    let mut sharing = vec![Vec::new(); p.ops.len()];
    let mut leaders: Vec<(usize, [u32; 2], u16)> = Vec::new();
    for (i, op) in p.ops.iter().enumerate() {
        let PatchOp::ZoneReader {
            first_zone,
            zone_count,
            channel,
            speed,
            ..
        } = *op
        else {
            continue;
        };
        let list = [first_zone, zone_count];
        match leaders.iter().find(|l| l.1 == list && same(l.2, speed)) {
            Some(&(leader, ..)) => sharing[leader].push((i, channel)),
            None => leaders.push((i, list, speed)),
        }
    }
    sharing
}

struct Gen<'a> {
    b: FunctionBuilder<'a>,
    mem: MemFlagsData,
    ptr: Type,
    slots: &'a [usize],
    math: Vec<FuncRef>,
    pow: FuncRef,
    sin_cos: FuncRef,
    exp2_64: FuncRef,
    rem_euclid_64: FuncRef,
    regs: Value,
    frame: Value,
    state: Value,
    cursors: Value,
    nodes: Value,
    bands: Value,
    waves: Value,
    rows: Value,
    shapes: Value,
    zones: Value,
    // The readers that follow each reader's position (`shared_positions`), and their values.
    sharing: Vec<Vec<(usize, u8)>>,
    shared: Vec<Option<Value>>,
    assets: &'a Assets,
    params: Value,
    expression: Value,
    delay: Value,
    // The state slot where waveguide string lines begin.
    strings: usize,
    freq: Value,
    velocity: Value,
    gate: Value,
    rate: Value,
    pitch: Value,
    target: Value,
    age: Value,
    beats: Value,
    seconds: Value,
    tempo: Value,
    input: [Value; 2],
    voice_age: Value,
    voice: Value,
}

impl Gen<'_> {
    fn k(&mut self, x: f32) -> Value {
        self.b.ins().f32const(x)
    }
    fn add(&mut self, a: Value, b: Value) -> Value {
        self.b.ins().fadd(a, b)
    }
    fn sub(&mut self, a: Value, b: Value) -> Value {
        self.b.ins().fsub(a, b)
    }
    fn mul(&mut self, a: Value, b: Value) -> Value {
        self.b.ins().fmul(a, b)
    }
    fn div(&mut self, a: Value, b: Value) -> Value {
        self.b.ins().fdiv(a, b)
    }
    fn neg(&mut self, a: Value) -> Value {
        self.b.ins().fneg(a)
    }
    fn scale(&mut self, k: f32, a: Value) -> Value {
        let k = self.k(k);
        self.mul(k, a)
    }
    fn lt(&mut self, a: Value, b: Value) -> Value {
        self.b.ins().fcmp(FloatCC::LessThan, a, b)
    }
    fn gt(&mut self, a: Value, b: Value) -> Value {
        self.b.ins().fcmp(FloatCC::GreaterThan, a, b)
    }
    fn ge(&mut self, a: Value, b: Value) -> Value {
        self.b.ins().fcmp(FloatCC::GreaterThanOrEqual, a, b)
    }
    fn eq(&mut self, a: Value, b: Value) -> Value {
        self.b.ins().fcmp(FloatCC::Equal, a, b)
    }
    fn is_zero(&mut self, a: Value) -> Value {
        let zero = self.k(0.);
        self.eq(a, zero)
    }
    fn sel(&mut self, c: Value, a: Value, b: Value) -> Value {
        self.b.ins().select(c, a, b)
    }
    fn call(&mut self, f: Math, x: Value) -> Value {
        let call = self.b.ins().call(self.math[f as usize], &[x]);
        self.b.inst_results(call)[0]
    }

    // `if x.is_finite() { x } else { 0. }`
    fn finite(&mut self, x: Value) -> Value {
        let magnitude = self.b.ins().fabs(x);
        let inf = self.k(f32::INFINITY);
        let ok = self.lt(magnitude, inf);
        let zero = self.k(0.);
        self.sel(ok, x, zero)
    }
    // `f32::clamp`: a NaN input passes through.
    fn clamp(&mut self, x: Value, lo: Value, hi: Value) -> Value {
        let below = self.lt(x, lo);
        let x = self.sel(below, lo, x);
        let above = self.gt(x, hi);
        self.sel(above, hi, x)
    }
    fn clamp_k(&mut self, x: Value, lo: f32, hi: f32) -> Value {
        let (lo, hi) = (self.k(lo), self.k(hi));
        self.clamp(x, lo, hi)
    }
    // `if x > lo { x } else { lo }`
    fn at_least(&mut self, x: Value, lo: f32) -> Value {
        let lo = self.k(lo);
        let above = self.gt(x, lo);
        self.sel(above, x, lo)
    }
    // `f32::fract`
    fn fract(&mut self, x: Value) -> Value {
        let whole = self.b.ins().trunc(x);
        self.sub(x, whole)
    }
    // `x.rem_euclid(1.)`. The remainder by one is exact and keeps the sign of `x`.
    fn rem_euclid_one(&mut self, x: Value) -> Value {
        let fract = self.fract(x);
        let rem = self.b.ins().fcopysign(fract, x);
        let zero = self.k(0.);
        let negative = self.lt(rem, zero);
        let one = self.k(1.);
        let wrapped = self.add(rem, one);
        self.sel(negative, wrapped, rem)
    }

    fn state_offset(slot: u16, k: usize) -> i32 {
        ((usize::from(slot) + k) * 4) as i32
    }
    fn load_state(&mut self, slot: u16, k: usize) -> Value {
        let offset = Self::state_offset(slot, k);
        self.b.ins().load(F32, self.mem, self.state, offset)
    }
    fn store_state(&mut self, slot: u16, k: usize, value: Value) {
        let offset = Self::state_offset(slot, k);
        self.b.ins().store(self.mem, value, self.state, offset);
    }
    fn node_offset(&self, i: usize, k: usize) -> i32 {
        (self.slots[i] * size_of::<NodeState>() + offset_of!(NodeState, data) + k * 4) as i32
    }
    fn load_node(&mut self, i: usize, k: usize) -> Value {
        let offset = self.node_offset(i, k);
        self.b.ins().load(F32, self.mem, self.nodes, offset)
    }
    fn store_node(&mut self, i: usize, k: usize, value: Value) {
        let offset = self.node_offset(i, k);
        self.b.ins().store(self.mem, value, self.nodes, offset);
    }

    // `(finite(hz) / rate).clamp(0., max)`
    fn phase_step(&mut self, hz: Value, max: f32) -> Value {
        let hz = self.finite(hz);
        let step = self.div(hz, self.rate);
        self.clamp_k(step, 0., max)
    }
    fn advance_phase(&mut self, phase: Value, step: Value) -> Value {
        let next = self.add(phase, step);
        let zero = self.k(0.);
        let one = self.k(1.);
        let two = self.k(2.);
        let low = self.ge(next, zero);
        let high = self.lt(next, two);
        let inside = self.b.ins().band(low, high);
        let wrap = self.ge(next, one);
        let wrapped = self.sub(next, one);
        let near = self.sel(wrap, wrapped, next);
        let far = self.fract(next);
        self.sel(inside, near, far)
    }
    fn blep(&mut self, phase: Value, step: Value) -> Value {
        let one = self.k(1.);
        let zero = self.k(0.);
        // Rising edge: `2x - x^2 - 1` with `x = phase / step`.
        let x = self.div(phase, step);
        let twice = self.scale(2., x);
        let square = self.mul(x, x);
        let rise = self.sub(twice, square);
        let rise = self.sub(rise, one);
        // Falling edge: `x^2 + 2x + 1` with `x = (phase - 1) / step`.
        let x = self.sub(phase, one);
        let x = self.div(x, step);
        let square = self.mul(x, x);
        let twice = self.scale(2., x);
        let fall = self.add(square, twice);
        let fall = self.add(fall, one);
        let limit = self.sub(one, step);
        let late = self.gt(phase, limit);
        let y = self.sel(late, fall, zero);
        let early = self.lt(phase, step);
        let y = self.sel(early, rise, y);
        let still = self.eq(step, zero);
        self.sel(still, zero, y)
    }
    // `if phase < width { 1. } else { -1. }`
    fn pulse(&mut self, phase: Value, width: Value) -> Value {
        let high = self.lt(phase, width);
        let (up, down) = (self.k(1.), self.k(-1.));
        self.sel(high, up, down)
    }
    fn triangle(&mut self, i: usize, phase: Value, step: Value) -> Value {
        let half = self.k(0.5);
        let square = self.pulse(phase, half);
        let rise = self.blep(phase, step);
        let square = self.add(square, rise);
        let shifted = self.add(phase, half);
        let shifted = self.fract(shifted);
        let fall = self.blep(shifted, step);
        let square = self.sub(square, fall);
        let leak = self.scale(4., step);
        let low = self.load_node(i, 0);
        let driven = self.mul(leak, square);
        let one = self.k(1.);
        let keep = self.sub(one, leak);
        let kept = self.mul(keep, low);
        let low = self.add(driven, kept);
        self.store_node(i, 0, low);
        low
    }
    // `-(-TAU * ratio.clamp(0., 0.5)).exp_m1()`
    fn pole(&mut self, hz: Value) -> Value {
        let ratio = self.div(hz, self.rate);
        let ratio = self.clamp_k(ratio, 0., 0.5);
        let x = self.scale(-TAU, ratio);
        let y = self.call(Math::ExpM1, x);
        self.neg(y)
    }
    // `FilterState::filter`; returns the output and the updated state pair.
    fn svf(
        &mut self,
        [ic1, ic2]: [Value; 2],
        input: Value,
        cutoff: Value,
        q: Value,
        mode: u32,
    ) -> (Value, [Value; 2]) {
        let ratio = self.div(cutoff, self.rate);
        let ratio = self.clamp_k(ratio, 0.00001, 0.48);
        let x = self.scale(PI, ratio);
        let g = self.call(Math::Tan, x);
        let q = self.clamp_k(q, 0.1, 30.);
        let one = self.k(1.);
        let k = self.div(one, q);
        let x = self.sub(input, ic2);
        let x = self.mul(g, x);
        let top = self.add(ic1, x);
        let x = self.add(g, k);
        let x = self.mul(g, x);
        let bottom = self.add(one, x);
        let band = self.div(top, bottom);
        let x = self.mul(g, band);
        let low = self.add(ic2, x);
        let x = self.scale(2., band);
        let next1 = self.sub(x, ic1);
        let x = self.scale(2., low);
        let next2 = self.sub(x, ic2);
        let y = match mode {
            1 => {
                let x = self.mul(k, band);
                let x = self.sub(input, x);
                self.sub(x, low)
            }
            2 => band,
            _ => low,
        };
        (y, [next1, next2])
    }

    fn adsr(
        &mut self,
        slot: u16,
        [attack, decay, sustain, release]: [f32; 4],
        one_shot: bool,
    ) -> Value {
        let attack = attack.clamp(0., 30.);
        let decay = decay.clamp(0.0001, 60.);
        let sustain = sustain.clamp(0., 1.);
        let release = release.clamp(0.0001, 30.);
        let (level, elapsed) = (Self::state_offset(slot, 0), Self::state_offset(slot, 1));
        let held = self.b.create_block();
        let done = self.b.create_block();
        let out = self.b.declare_var(F32);
        if one_shot {
            self.b.ins().jump(held, NO_ARGS);
        } else {
            let released = self.b.create_block();
            let zero = self.k(0.);
            let open = self.gt(self.gate, zero);
            self.b.ins().brif(open, held, NO_ARGS, released, NO_ARGS);
            self.b.switch_to_block(released);
            // The release clock is an integer frame count kept in the second slot.
            let frames = self.b.ins().load(I32, self.mem, self.state, elapsed);
            let next = self.b.ins().iadd_imm_u(frames, 1);
            let wrapped = self.b.ins().icmp_imm_u(IntCC::Equal, next, 0);
            let frames = self.b.ins().select(wrapped, frames, next);
            self.b.ins().store(self.mem, frames, self.state, elapsed);
            let t = self.b.ins().fcvt_from_uint(F32, frames);
            let t = self.div(t, self.rate);
            let x = self.scale(-5., t);
            let release = self.k(release);
            let x = self.div(x, release);
            let fade = self.call(Math::Exp, x);
            let from = self.b.ins().load(F32, self.mem, self.state, level);
            let y = self.mul(from, fade);
            self.b.def_var(out, y);
            self.b.ins().jump(done, NO_ARGS);
        }
        self.b.switch_to_block(held);
        let t = self.div(self.voice_age, self.rate);
        let attack = self.k(attack);
        let ramp = self.div(t, attack);
        let x = self.sub(t, attack);
        let x = self.scale(-5., x);
        let decay = self.k(decay);
        let x = self.div(x, decay);
        let fall = self.call(Math::Exp, x);
        let x = self.scale(1. - sustain, fall);
        let sustain = self.k(sustain);
        let body = self.add(sustain, x);
        let rising = self.lt(t, attack);
        let y = self.sel(rising, ramp, body);
        self.b.ins().store(self.mem, y, self.state, level);
        let zero = self.b.ins().iconst(I32, 0);
        self.b.ins().store(self.mem, zero, self.state, elapsed);
        self.b.def_var(out, y);
        self.b.ins().jump(done, NO_ARGS);
        self.b.switch_to_block(done);
        self.b.use_var(out)
    }

    // `f64::round`: halves round away from zero.
    fn round(&mut self, x: Value) -> Value {
        let whole = self.b.ins().trunc(x);
        let part = self.b.ins().fsub(x, whole);
        let part = self.b.ins().fabs(part);
        let half = self.b.ins().f64const(0.5);
        let up = self.b.ins().fcmp(FloatCC::GreaterThanOrEqual, part, half);
        let one = self.b.ins().f64const(1.);
        let one = self.b.ins().fcopysign(one, x);
        let next = self.b.ins().fadd(whole, one);
        self.sel(up, next, whole)
    }
    fn var(&mut self, ty: Type, value: Value) -> Variable {
        let var = self.b.declare_var(ty);
        self.b.def_var(var, value);
        var
    }
    fn mseg(
        &mut self,
        i: usize,
        attack: &[(f32, f32, f32)],
        release: &[(f32, f32, f32)],
        sustain: f32,
        one_shot: bool,
    ) -> Value {
        let position_offset =
            (self.slots[i] * size_of::<NodeState>() + offset_of!(NodeState, position)) as i32;
        let [index, start, value, releasing] = [0, 1, 2, 3].map(|k| {
            let x = self.load_node(i, k);
            self.var(F32, x)
        });
        let x = self
            .b
            .ins()
            .load(F64, self.mem, self.nodes, position_offset);
        let position = self.var(F64, x);
        let zero = self.k(0.);
        let one = self.k(1.);
        let still = self.b.ins().f64const(0.);
        if !one_shot {
            // The first sample after the gate closes restarts on the release list.
            let closed = self.eq(self.gate, zero);
            let phase = self.b.use_var(releasing);
            let fresh = self.eq(phase, zero);
            let begin = self.b.ins().band(closed, fresh);
            let x = self.sel(begin, one, phase);
            self.b.def_var(releasing, x);
            let x = self.b.use_var(index);
            let x = self.sel(begin, zero, x);
            self.b.def_var(index, x);
            let (from, to) = (self.b.use_var(start), self.b.use_var(value));
            let x = self.sel(begin, to, from);
            self.b.def_var(start, x);
            let x = self.b.use_var(position);
            let x = self.sel(begin, still, x);
            self.b.def_var(position, x);
        }
        let exit = self.b.create_block();
        let heads = [self.b.create_block(), self.b.create_block()];
        let phase = self.b.use_var(releasing);
        let rising = self.eq(phase, zero);
        let rate = self.b.ins().fpromote(F64, self.rate);
        self.b
            .ins()
            .brif(rising, heads[0], NO_ARGS, heads[1], NO_ARGS);
        for (head, segments, settle) in [(heads[0], attack, !one_shot), (heads[1], release, false)]
        {
            // Dispatch on the segment index; empty segments return here.
            self.b.switch_to_block(head);
            let end = self.b.create_block();
            let blocks: Vec<_> = segments.iter().map(|_| self.b.create_block()).collect();
            let at = self.b.use_var(index);
            let at = self.b.ins().fcvt_to_uint_sat(I32, at);
            let mut switch = Switch::new();
            for (k, &block) in blocks.iter().enumerate() {
                switch.set_entry(k as u128, block);
            }
            switch.emit(&mut self.b, at, end);
            for (&(seconds, target, curve), block) in segments.iter().zip(blocks) {
                self.b.switch_to_block(block);
                let frames = self.b.ins().f64const(segment_seconds(seconds));
                let frames = self.b.ins().fmul(frames, rate);
                let frames = self.round(frames);
                let empty = self.b.ins().fcmp(FloatCC::Equal, frames, still);
                let (skip, run) = (self.b.create_block(), self.b.create_block());
                let target = self.k(target);
                self.b.ins().brif(empty, skip, NO_ARGS, run, NO_ARGS);

                self.b.switch_to_block(skip);
                self.b.def_var(value, target);
                self.b.def_var(start, target);
                let x = self.b.use_var(index);
                let x = self.add(x, one);
                self.b.def_var(index, x);
                self.b.ins().jump(head, NO_ARGS);

                self.b.switch_to_block(run);
                let step = self.b.ins().f64const(1.);
                let x = self.b.use_var(position);
                let moved = self.b.ins().fadd(x, step);
                let x = self.b.ins().fdiv(moved, frames);
                let partial = self.b.ins().fcmp(FloatCC::LessThan, x, step);
                let x = self.sel(partial, x, step);
                let t = self.b.ins().fdemote(F32, x);
                let t = match curve.round() as u32 {
                    1 => {
                        let square = self.mul(t, t);
                        let x = self.scale(2., t);
                        let three = self.k(3.);
                        let x = self.sub(three, x);
                        self.mul(square, x)
                    }
                    2 => {
                        let x = self.scale(-5., t);
                        let x = self.call(Math::ExpM1, x);
                        let x = self.neg(x);
                        let full = self.k(exponential_curve_scale());
                        self.div(x, full)
                    }
                    _ => t,
                };
                let from = self.b.use_var(start);
                let x = self.sub(target, from);
                let x = self.mul(x, t);
                let y = self.add(from, x);
                self.b.def_var(value, y);
                let done = self
                    .b
                    .ins()
                    .fcmp(FloatCC::GreaterThanOrEqual, moved, frames);
                let x = self.sel(done, y, from);
                self.b.def_var(start, x);
                let at = self.b.use_var(index);
                let x = self.add(at, one);
                let x = self.sel(done, x, at);
                self.b.def_var(index, x);
                let x = self.sel(done, still, moved);
                self.b.def_var(position, x);
                self.b.ins().jump(exit, NO_ARGS);
            }
            self.b.switch_to_block(end);
            if settle {
                let sustain = self.k(sustain);
                self.b.def_var(value, sustain);
            }
            self.b.ins().jump(exit, NO_ARGS);
        }
        self.b.switch_to_block(exit);
        for (k, var) in [index, start, value, releasing].into_iter().enumerate() {
            let x = self.b.use_var(var);
            self.store_node(i, k, x);
        }
        let x = self.b.use_var(position);
        self.b.ins().store(self.mem, x, self.nodes, position_offset);
        self.b.use_var(value)
    }

    // `usize as f32` and back, as the interpreter converts indices.
    fn index_of(&mut self, x: Value) -> Value {
        self.b.ins().fcvt_to_uint_sat(self.ptr, x)
    }
    fn float_of(&mut self, x: Value) -> Value {
        self.b.ins().fcvt_from_uint(F32, x)
    }
    // The address of element `index` of `base`, an array of `f32`.
    fn element(&mut self, base: Value, index: Value) -> Value {
        let bytes = self.b.ins().ishl_imm_u(index, 2);
        self.b.ins().iadd(base, bytes)
    }

    // The state offset and length of a delay line, read from the plan on every
    // sample because they change with the sample rate.
    fn delay_layout(&mut self, slot: u16) -> (Value, Value) {
        let entry = (usize::from(slot) * size_of::<DelayLayout>()) as i32;
        let [offset, len] = [
            offset_of!(DelayLayout, offset),
            offset_of!(DelayLayout, len),
        ]
        .map(|field| {
            self.b
                .ins()
                .load(self.ptr, self.mem, self.delay, entry + field as i32)
        });
        (offset, len)
    }

    // `DelayRead` in the interpreter. The line's offset and length are read
    // from the plan on every sample, because they change with the sample rate.
    fn delay_read(&mut self, i: usize, slot: u16, delay_s: Value, max_s: f32, interp: u8) -> Value {
        let (offset, len) = self.delay_layout(slot);
        let line = self.b.ins().iadd_imm_u(offset, DELAY_HEADER as i64);
        let line = self.element(self.state, line);
        let x = self.k(max_s);
        let x = self.mul(x, self.rate);
        let one = self.k(1.);
        let room = self.b.ins().iadd_imm_s(len, -3);
        let room = self.float_of(room);
        let max = self.clamp(x, one, room);
        let x = self.finite(delay_s);
        let x = self.mul(x, self.rate);
        let delay = self.clamp(x, one, max);
        let cursor = self.load_cursor(slot);
        let cursor = self.b.ins().uextend(self.ptr, cursor);
        let cursor = self.b.ins().urem(cursor, len);
        let end = self.b.ins().iadd(cursor, len);
        let tap = |g: &mut Self, back: Value| {
            let x = g.b.ins().isub(end, back);
            let x = g.b.ins().urem(x, len);
            let at = g.element(line, x);
            g.b.ins().load(F32, g.mem, at, 0)
        };
        let whole = self.index_of(delay);
        let a = tap(self, whole);
        let next = self.b.ins().iadd_imm_u(whole, 1);
        let b = tap(self, next);
        let frac = self.fract(delay);
        let x = self.sub(b, a);
        let x = self.mul(frac, x);
        let linear = self.add(a, x);
        if interp != 1 && interp != 2 {
            return linear;
        }
        let prev = self.load_node(i, 0);
        let half = self.k(0.5);
        let x = self.sub(delay, half);
        let x = self.b.ins().floor(x);
        let whole = self.index_of(x);
        let x = self.float_of(whole);
        let delta = self.sub(delay, x);
        let near = tap(self, whole);
        let next = self.b.ins().iadd_imm_u(whole, 1);
        let far = tap(self, next);
        let top = self.sub(one, delta);
        let bottom = self.add(one, delta);
        let coeff = self.div(top, bottom);
        let x = self.sub(near, prev);
        let x = self.mul(coeff, x);
        let fractional = self.add(far, x);
        let long = self.k(1.5);
        let long = self.ge(delay, long);
        let y = self.sel(long, fractional, linear);
        self.store_node(i, 0, y);
        y
    }

    // `StepContext::finish` in the interpreter for one write.
    fn delay_write(&mut self, w: &DelayWritePlan, r: &[Value]) {
        let slot = w.slot as u16;
        let (offset, len) = self.delay_layout(slot);
        let memory = self.element(self.state, offset);
        let line = self.b.ins().iadd_imm_u(memory, (DELAY_HEADER * 4) as i64);
        let cursor = self.load_cursor(slot);
        let cursor = self.b.ins().uextend(self.ptr, cursor);
        let cursor = self.b.ins().urem(cursor, len);
        let returned = match w.tap {
            Some(tap) => r[tap],
            None => self.k(0.),
        };
        let retain = self.finite(r[w.damping]);
        let retain = self.clamp_k(retain, 0., 0.9999);
        let kept = self.b.ins().load(F32, self.mem, memory, 0);
        let one = self.k(1.);
        let x = self.sub(one, retain);
        let y = self.sub(returned, kept);
        let x = self.mul(x, y);
        let kept = self.add(kept, x);
        self.b.ins().store(self.mem, kept, memory, 0);
        let input = self.finite(r[w.input]);
        let feedback = self.finite(r[w.feedback]);
        let feedback = self.clamp_k(feedback, -0.99999, 0.99999);
        let x = self.mul(feedback, kept);
        let x = self.add(input, x);
        let x = self.finite(x);
        let at = self.element(line, cursor);
        self.b.ins().store(self.mem, x, at, 0);
        let next = self.b.ins().iadd_imm_u(cursor, 1);
        let next = self.b.ins().urem(next, len);
        let next = self.b.ins().ireduce(I32, next);
        self.store_cursor(slot, next);
    }

    // `string_step` in the interpreter, on the fixed line after the state slots.
    fn string(&mut self, slot: u16, [excite, freq, feedback, damping]: [Value; 4]) -> Value {
        // The line holds the previous allpass input and output and the damping
        // memory, then the samples.
        const HEADER: i32 = (STRING_STRIDE - LINE) as i32;
        const SAMPLES: i32 = HEADER * 4;
        let base = ((self.strings + usize::from(slot) * STRING_STRIDE) * 4) as i32;
        let line = self.b.ins().iadd_imm_s(self.state, i64::from(base));
        let load = |g: &mut Self, k: i32| g.b.ins().load(F32, g.mem, line, k * 4);
        let store = |g: &mut Self, k: i32, x: Value| {
            g.b.ins().store(g.mem, x, line, k * 4);
        };
        let x = self.load_cursor(slot);
        let x = self.b.ins().band_imm_u(x, (LINE - 1) as i64);
        let cursor = self.b.ins().uextend(self.ptr, x);
        // `freq.max(1.)`: a NaN frequency resolves to one.
        let one = self.k(1.);
        let above = self.gt(freq, one);
        let freq = self.sel(above, freq, one);
        let x = self.div(self.rate, freq);
        let delay = self.clamp_k(x, 2., (LINE - 1) as f32);
        let whole = self.index_of(delay);
        let x = self.b.ins().iadd_imm_u(cursor, LINE as i64);
        let x = self.b.ins().isub(x, whole);
        let x = self.b.ins().band_imm_u(x, (LINE - 1) as i64);
        let at = self.element(line, x);
        let tap = self.b.ins().load(F32, self.mem, at, SAMPLES);
        let frac = self.fract(delay);
        let top = self.sub(one, frac);
        let bottom = self.add(one, frac);
        let coeff = self.div(top, bottom);
        let (previous_in, previous_out) = (load(self, 0), load(self, 1));
        let x = self.sub(tap, previous_out);
        let x = self.mul(coeff, x);
        let blended = self.add(x, previous_in);
        let tiny = self.k(1e-5);
        let whole_delay = self.lt(frac, tiny);
        let y = self.sel(whole_delay, tap, blended);
        store(self, 0, tap);
        store(self, 1, y);
        let low = load(self, 2);
        let damping = self.clamp_k(damping, 0., 0.999);
        let keep = self.sub(one, damping);
        let x = self.sub(y, low);
        let x = self.mul(keep, x);
        let low = self.add(low, x);
        store(self, 2, low);
        let feedback = self.clamp_k(feedback, -0.99999, 0.99999);
        let x = self.mul(feedback, low);
        let x = self.add(excite, x);
        let at = self.element(line, cursor);
        self.b.ins().store(self.mem, x, at, SAMPLES);
        let next = self.b.ins().iadd_imm_u(cursor, 1);
        let next = self.b.ins().band_imm_u(next, (LINE - 1) as i64);
        let next = self.b.ins().ireduce(I32, next);
        self.store_cursor(slot, next);
        y
    }

    fn cursor_offset(slot: u16) -> i32 {
        i32::from(slot) * 4
    }
    fn load_cursor(&mut self, slot: u16) -> Value {
        let offset = Self::cursor_offset(slot);
        self.b.ins().load(I32, self.mem, self.cursors, offset)
    }
    fn store_cursor(&mut self, slot: u16, value: Value) {
        let offset = Self::cursor_offset(slot);
        self.b.ins().store(self.mem, value, self.cursors, offset);
    }

    // `f32::min` and `f32::max` for operands that are never NaN.
    fn min(&mut self, a: Value, b: Value) -> Value {
        let less = self.lt(a, b);
        self.sel(less, a, b)
    }
    fn max(&mut self, a: Value, b: Value) -> Value {
        let more = self.gt(a, b);
        self.sel(more, a, b)
    }

    // `warp_phase` in the interpreter for a fixed mode; `warp` is finite.
    fn warp_phase(&mut self, p: Value, step: Value, mode: u8, warp: Value) -> (Value, Value) {
        let one = self.k(1.);
        let half = self.k(0.5);
        let w = self.clamp_k(warp, -1., 1.);
        let (phase, stretch) = match mode {
            1 => {
                let k = self.scale(0.85, w);
                let top = self.add(one, k);
                let bottom = self.sub(one, k);
                let b = self.div(top, bottom);
                let x = self.scale(2., p);
                let u = self.sub(x, one);
                let x = self.sub(b, one);
                let magnitude = self.b.ins().fabs(u);
                let x = self.mul(x, magnitude);
                let den = self.add(one, x);
                let x = self.mul(b, u);
                let x = self.div(x, den);
                let x = self.add(one, x);
                let phase = self.mul(half, x);
                let inverse = self.div(one, b);
                let wider = self.max(b, inverse);
                let four = self.k(4.);
                (phase, self.min(wider, four))
            }
            2 => {
                let ratio = self.clamp_k(warp, 1., 16.);
                let x = self.mul(p, ratio);
                (self.fract(x), ratio)
            }
            3 => {
                let zero = self.k(0.);
                let forward = self.ge(w, zero);
                let x = self.add(one, w);
                let ahead = self.mul(p, x);
                let x = self.sub(one, p);
                let y = self.sub(one, w);
                let behind = self.mul(x, y);
                let x = self.sel(forward, ahead, behind);
                let x = self.sub(one, x);
                let x = self.b.ins().fabs(x);
                let folded = self.sub(one, x);
                let mirrored = self.sub(one, folded);
                let phase = self.sel(forward, folded, mirrored);
                let magnitude = self.b.ins().fabs(w);
                (phase, self.add(one, magnitude))
            }
            4 => {
                let x = self.scale(0.45, w);
                let split = self.add(half, x);
                let x = self.mul(half, p);
                let low = self.div(x, split);
                let x = self.sub(p, split);
                let x = self.mul(half, x);
                let rest = self.sub(one, split);
                let x = self.div(x, rest);
                let high = self.add(half, x);
                let early = self.lt(p, split);
                let phase = self.sel(early, low, high);
                let a = self.div(half, split);
                let b = self.div(half, rest);
                (phase, self.max(a, b))
            }
            // A phase inside the cycle is read as is; any other is wrapped,
            // and the step is unchanged either way.
            _ => {
                let zero = self.k(0.);
                let low = self.ge(p, zero);
                let high = self.lt(p, one);
                let inside = self.b.ins().band(low, high);
                let wrapped = self.rem_euclid_one(p);
                return (self.sel(inside, p, wrapped), step);
            }
        };
        let phase = self.rem_euclid_one(phase);
        let x = self.mul(step, stretch);
        let limit = self.k(0.45);
        (phase, self.min(x, limit))
    }

    // `Waves::read`: one cubic segment of the cycle `[offset, len]`.
    fn cycle(&mut self, offset: Value, len: Value, phase: Value) -> Value {
        let n = self.b.ins().fcvt_from_uint(F64, len);
        let x = self.b.ins().fpromote(F64, phase);
        let position = self.mul(x, n);
        let whole = self.b.ins().fcvt_to_uint_sat(self.ptr, position);
        let inside = self.b.ins().icmp(IntCC::UnsignedLessThan, whole, len);
        let zero = self.b.ins().iconst(self.ptr, 0);
        let at = self.b.ins().select(inside, whole, zero);
        let x = self.b.ins().fcvt_from_uint(F64, whole);
        let x = self.sub(position, x);
        let t = self.b.ins().fdemote(F32, x);
        let x = self.b.ins().iadd(offset, at);
        let x = self.b.ins().ishl_imm_u(x, 4);
        let segment = self.b.ins().iadd(self.waves, x);
        let [b, c1, c2, c3] = [0, 4, 8, 12].map(|k| self.b.ins().load(F32, self.mem, segment, k));
        let x = self.mul(t, c3);
        let x = self.add(c2, x);
        let x = self.mul(t, x);
        let x = self.add(c1, x);
        let y = self.scale(0.5, t);
        let x = self.mul(y, x);
        self.add(b, x)
    }

    // `Waves::sample_frame`: frame `row` in the selected band.
    fn wave_frame(&mut self, row: Value, phase: Value, index: Value, blend: Value) -> Value {
        const LEVEL: i64 = size_of::<Level>() as i64;
        let x = self
            .b
            .ins()
            .imul_imm_u(row, (BANDS * size_of::<Level>()) as i64);
        let x = self.b.ins().iadd(self.rows, x);
        let y = self.b.ins().imul_imm_u(index, LEVEL);
        let entry = self.b.ins().iadd(x, y);
        let level = |this: &mut Self, at: i32| {
            [offset_of!(Level, offset), offset_of!(Level, len)].map(|field| {
                this.b
                    .ins()
                    .load(this.ptr, this.mem, entry, at + field as i32)
            })
        };
        let [offset, len] = level(self, 0);
        let a = self.cycle(offset, len, phase);
        let out = self.var(F32, a);
        let (second, mixed, done) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let flat = self.is_zero(blend);
        self.b.ins().brif(flat, done, NO_ARGS, second, NO_ARGS);
        self.b.switch_to_block(second);
        let [next_offset, next_len] = level(self, LEVEL as i32);
        let x = self.b.ins().icmp(IntCC::Equal, offset, next_offset);
        let y = self.b.ins().icmp(IntCC::Equal, len, next_len);
        let same = self.b.ins().band(x, y);
        self.b.ins().brif(same, done, NO_ARGS, mixed, NO_ARGS);
        self.b.switch_to_block(mixed);
        let b = self.cycle(next_offset, next_len, phase);
        let x = self.sub(b, a);
        let x = self.mul(x, blend);
        let y = self.add(a, x);
        self.b.def_var(out, y);
        self.b.ins().jump(done, NO_ARGS);
        self.b.switch_to_block(done);
        self.b.use_var(out)
    }

    // `Waves::sample` for table `table`, with the band kept in this
    // instruction's selection.
    fn wavetable(
        &mut self,
        i: usize,
        table: usize,
        phase: Value,
        step: Value,
        position: Value,
    ) -> Value {
        let (first, frames) = self.assets.waves.tables[table];
        if frames == 0 {
            return self.k(0.);
        }
        let memo = (self.slots[i] * size_of::<BandSelection>()) as i32;
        let field = |name: usize| memo + name as i32;
        let (at_step, at_blend, at_index) = (
            field(offset_of!(BandSelection, step)),
            field(offset_of!(BandSelection, blend)),
            field(offset_of!(BandSelection, index)),
        );
        let (choose, chosen) = (self.b.create_block(), self.b.create_block());
        let kept = self.b.ins().load(F32, self.mem, self.bands, at_step);
        let stale = self.b.ins().fcmp(FloatCC::NotEqual, kept, step);
        self.b.ins().brif(stale, choose, NO_ARGS, chosen, NO_ARGS);
        self.b.switch_to_block(choose);
        let x = self.scale(BAND_SCALE, step);
        let x = self.call(Math::Log2, x);
        let x = self.scale(2., x);
        let one = self.k(1.);
        let x = self.add(x, one);
        let level = self.clamp_k(x, 0., (BANDS - 1) as f32);
        let index = self.index_of(level);
        let x = self.float_of(index);
        let blend = self.sub(level, x);
        self.b.ins().store(self.mem, step, self.bands, at_step);
        self.b.ins().store(self.mem, blend, self.bands, at_blend);
        self.b.ins().store(self.mem, index, self.bands, at_index);
        self.b.ins().jump(chosen, NO_ARGS);
        self.b.switch_to_block(chosen);
        let index = self.b.ins().load(self.ptr, self.mem, self.bands, at_index);
        let blend = self.b.ins().load(F32, self.mem, self.bands, at_blend);
        let x = self.finite(position);
        let x = self.clamp_k(x, 0., 1.);
        let pos = self.scale((frames - 1) as f32, x);
        let j = self.index_of(pos);
        let x = self.float_of(j);
        let frac = self.sub(pos, x);
        let row = self.b.ins().iadd_imm_u(j, first as i64);
        let a = self.wave_frame(row, phase, index, blend);
        let out = self.var(F32, a);
        let (between, done) = (self.b.create_block(), self.b.create_block());
        let exact = self.is_zero(frac);
        self.b.ins().brif(exact, done, NO_ARGS, between, NO_ARGS);
        self.b.switch_to_block(between);
        let next = self.b.ins().iadd_imm_u(j, 1);
        let last = self.b.ins().iconst(self.ptr, (frames - 1) as i64);
        let next = self.b.ins().umin(next, last);
        let row = self.b.ins().iadd_imm_u(next, first as i64);
        let b = self.wave_frame(row, phase, index, blend);
        let x = self.sub(b, a);
        let x = self.mul(x, frac);
        let y = self.add(a, x);
        self.b.def_var(out, y);
        self.b.ins().jump(done, NO_ARGS);
        self.b.switch_to_block(done);
        self.b.use_var(out)
    }

    // `Shapes::evaluate` for table `table` at the `f64` value `x`: the value
    // and the area under the shaper from its first point.
    fn shape_at(&mut self, table: usize, x: Value) -> (Value, Value) {
        let (offset, n) = self.assets.shapes.tables[table];
        let base = self
            .b
            .ins()
            .iadd_imm_u(self.shapes, (offset * size_of::<f64>()) as i64);
        let point = |this: &mut Self, k: Value| {
            let x = this.b.ins().ishl_imm_u(k, 4);
            let at = this.b.ins().iadd(base, x);
            [0, 8].map(|field| this.b.ins().load(F64, this.mem, at, field))
        };
        // The number of points at or left of `x`, by bisection.
        let zero = self.b.ins().iconst(self.ptr, 0);
        let count = self.b.ins().iconst(self.ptr, n as i64);
        let lo = self.var(self.ptr, zero);
        let hi = self.var(self.ptr, count);
        let (head, body, exit) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.ins().jump(head, NO_ARGS);
        self.b.switch_to_block(head);
        let (low, high) = (self.b.use_var(lo), self.b.use_var(hi));
        let open = self.b.ins().icmp(IntCC::UnsignedLessThan, low, high);
        self.b.ins().brif(open, body, NO_ARGS, exit, NO_ARGS);
        self.b.switch_to_block(body);
        let sum = self.b.ins().iadd(low, high);
        let mid = self.b.ins().ushr_imm_u(sum, 1);
        let [px, _] = point(self, mid);
        let left = self.b.ins().fcmp(FloatCC::LessThanOrEqual, px, x);
        let after = self.b.ins().iadd_imm_u(mid, 1);
        let low = self.b.ins().select(left, after, low);
        let high = self.b.ins().select(left, high, mid);
        self.b.def_var(lo, low);
        self.b.def_var(hi, high);
        self.b.ins().jump(head, NO_ARGS);
        self.b.switch_to_block(exit);
        let found = self.b.use_var(lo);
        let none = self.b.ins().icmp_imm_u(IntCC::Equal, found, 0);
        let before = self.b.ins().iadd_imm_s(found, -1);
        let i = self.b.ins().select(none, zero, before);
        let [start, a] = point(self, i);
        let dx = self.sub(x, start);
        let next = self.b.ins().iadd_imm_u(i, 1);
        let more = self.b.ins().icmp(IntCC::UnsignedLessThan, next, count);
        let j = self.b.ins().select(more, next, i);
        let [end, b] = point(self, j);
        let rise = self.sub(b, a);
        let rise = self.mul(rise, dx);
        let run = self.sub(end, start);
        let rise = self.div(rise, run);
        let between = self.add(a, rise);
        let nil = self.k64(0.);
        let right = self.gt(dx, nil);
        let inner = self.b.ins().band(more, right);
        let y = self.sel(inner, between, a);
        let k = self.b.ins().ishl_imm_u(i, 3);
        let at = self.b.ins().iadd(base, k);
        let area = self.b.ins().load(F64, self.mem, at, (2 * n * 8) as i32);
        let half = self.k64(0.5);
        let sum = self.add(a, y);
        let x = self.mul(half, sum);
        let x = self.mul(x, dx);
        (y, self.add(area, x))
    }

    // `Shape` in the interpreter, with or without antiderivative antialiasing.
    fn shape(&mut self, i: usize, table: usize, src: Value, adaa: bool) -> Value {
        let x = self.finite(src);
        let x = self.b.ins().fpromote(F64, x);
        if !adaa {
            let (y, _) = self.shape_at(table, x);
            return self.b.ins().fdemote(F32, y);
        }
        let position =
            (self.slots[i] * size_of::<NodeState>() + offset_of!(NodeState, position)) as i32;
        let last = self.b.ins().load(F64, self.mem, self.nodes, position);
        self.b.ins().store(self.mem, x, self.nodes, position);
        let dx = self.sub(x, last);
        let out = self.b.declare_var(F32);
        let [first, rest, near, apart, done] = [(); 5].map(|_| self.b.create_block());
        let started = self.load_node(i, 0);
        let fresh = self.is_zero(started);
        self.b.ins().brif(fresh, first, NO_ARGS, rest, NO_ARGS);

        self.b.switch_to_block(first);
        let one = self.k(1.);
        self.store_node(i, 0, one);
        let (y, _) = self.shape_at(table, x);
        let y = self.b.ins().fdemote(F32, y);
        self.b.def_var(out, y);
        self.b.ins().jump(done, NO_ARGS);

        self.b.switch_to_block(rest);
        let magnitude = self.b.ins().fabs(dx);
        let tiny = self.k64(1e-5);
        let close = self.lt(magnitude, tiny);
        self.b.ins().brif(close, near, NO_ARGS, apart, NO_ARGS);

        self.b.switch_to_block(near);
        let mid = self.add(x, last);
        let half = self.k64(0.5);
        let mid = self.mul(mid, half);
        let (y, _) = self.shape_at(table, mid);
        let y = self.b.ins().fdemote(F32, y);
        self.b.def_var(out, y);
        self.b.ins().jump(done, NO_ARGS);

        self.b.switch_to_block(apart);
        let (_, now) = self.shape_at(table, x);
        let (_, then) = self.shape_at(table, last);
        let y = self.sub(now, then);
        let y = self.div(y, dx);
        let y = self.b.ins().fdemote(F32, y);
        self.b.def_var(out, y);
        self.b.ins().jump(done, NO_ARGS);

        self.b.switch_to_block(done);
        self.b.use_var(out)
    }

    fn k64(&mut self, x: f64) -> Value {
        self.b.ins().f64const(x)
    }

    // `bow` in the interpreter. The friction constants are resolved here exactly
    // as the interpreter resolves them on every sample.
    fn bow(
        &mut self,
        i: usize,
        relative: Value,
        force: Value,
        impedance: Value,
        [mu_s, mu_d, v0, noise]: [f32; 4],
    ) -> Value {
        let mu_d = f64::from(mu_d).clamp(1e-4, 10.);
        let mu_s = f64::from(mu_s).clamp(mu_d + 1e-4, 20.);
        let v0 = f64::from(v0).clamp(1e-4, 100.);
        let depth = noise.clamp(0., 0.5);
        let out = self.b.declare_var(F32);
        let (idle, bowed, done) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        let relative = self.b.ins().fpromote(F64, relative);
        let force = self.b.ins().fpromote(F64, force);
        let impedance = self.b.ins().fpromote(F64, impedance);
        let floor = self.k64(1e-7);
        let resting = self.b.ins().fcmp(FloatCC::LessThanOrEqual, force, floor);
        self.b.ins().brif(resting, idle, NO_ARGS, bowed, NO_ARGS);

        self.b.switch_to_block(idle);
        let zero = self.k(0.);
        self.store_node(i, 0, zero);
        let slip = self.b.ins().fdemote(F32, relative);
        self.store_node(i, 1, slip);
        self.b.def_var(out, zero);
        self.b.ins().jump(done, NO_ARGS);

        self.b.switch_to_block(bowed);
        let z = {
            let (lo, hi) = (self.k64(1e-4), self.k64(1e4));
            self.clamp(impedance, lo, hi)
        };
        let two = self.k64(2.);
        let two_z = self.mul(two, z);
        // A linear congruential generator in the bits of the third slot.
        let offset = self.node_offset(i, 2);
        let bits = self.b.ins().load(I32, self.mem, self.nodes, offset);
        let bits = self.b.ins().imul_imm_u(bits, 1_664_525_i64);
        let bits = self.b.ins().iadd_imm_u(bits, 1_013_904_223_i64);
        self.b.ins().store(self.mem, bits, self.nodes, offset);
        let white = self.b.ins().fcvt_from_sint(F32, bits);
        let scale = self.k(2_147_483_648.);
        let white = self.div(white, scale);
        let smooth = |g: &mut Self, k: usize, x: Value, hz: f32| {
            let y = g.load_node(i, k);
            let d = g.sub(x, y);
            let c = g.k(-TAU * hz);
            let c = g.div(c, g.rate);
            let c = g.call(Math::ExpM1, c);
            let c = g.neg(c);
            let d = g.mul(d, c);
            let y = g.add(y, d);
            g.store_node(i, k, y);
            y
        };
        let low = smooth(self, 3, white, 6000.);
        let high = smooth(self, 4, low, 1000.);
        let x = self.neg(two_z);
        let required = self.mul(x, relative);
        let k = self.k64(mu_s);
        let limit = self.mul(k, force);
        let speed = self.b.ins().fabs(relative);
        let k = self.k64(mu_d);
        let x = self.mul(force, k);
        let x = self.div(x, two_z);
        let a = self.sub(speed, x);
        let k = self.k64(mu_s - mu_d);
        let x = self.mul(force, k);
        let b = self.div(x, two_z);
        let k = self.k64(v0);
        let p = self.sub(k, a);
        let x = self.sub(b, a);
        let q = self.mul(k, x);
        let x = self.mul(p, p);
        let four = self.k64(4.);
        let y = self.mul(four, q);
        let disc = self.sub(x, y);
        let magnitude = self.b.ins().fabs(required);
        let within = self
            .b
            .ins()
            .fcmp(FloatCC::LessThanOrEqual, magnitude, limit);
        let stuck = self.load_node(i, 0);
        let zero = self.k(0.);
        let held = self.b.ins().fcmp(FloatCC::NotEqual, stuck, zero);
        let slip = self.load_node(i, 1);
        let slip = self.b.ins().fpromote(F64, slip);
        let x = self.mul(slip, relative);
        let zero = self.k64(0.);
        let reversed = self.lt(x, zero);
        let x = self.b.ins().bor(held, reversed);
        let mut sticks = self.b.ins().band(within, x);
        let x = self.lt(disc, zero);
        sticks = self.b.ins().bor(sticks, x);
        let x = self.ge(q, zero);
        let y = self.ge(p, zero);
        let x = self.b.ins().band(x, y);
        sticks = self.b.ins().bor(sticks, x);
        let (stick, slide) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(sticks, stick, NO_ARGS, slide, NO_ARGS);

        self.b.switch_to_block(stick);
        let one = self.k(1.);
        self.store_node(i, 0, one);
        let zero = self.k(0.);
        self.store_node(i, 1, zero);
        let lo = self.neg(limit);
        let y = self.clamp(required, lo, limit);
        let y = self.b.ins().fdemote(F32, y);
        self.b.def_var(out, y);
        self.b.ins().jump(done, NO_ARGS);

        self.b.switch_to_block(slide);
        let root = self.b.ins().sqrt(disc);
        let k = self.k64(-2.);
        let x = self.mul(k, q);
        let y = self.add(p, root);
        let near = self.div(x, y);
        let x = self.neg(p);
        let x = self.add(x, root);
        let k = self.k64(0.5);
        let far = self.mul(k, x);
        let zero = self.k64(0.);
        let rising = self.gt(p, zero);
        let root = self.sel(rising, near, far);
        // `f64::max` with zero: a NaN root resolves to zero.
        let positive = self.gt(root, zero);
        let root = self.sel(positive, root, zero);
        let k = self.k64(v0);
        let x = self.add(k, root);
        let k = self.k64((mu_s - mu_d) * v0);
        let x = self.div(k, x);
        let k = self.k64(mu_d);
        let mu = self.add(k, x);
        let x = self.sub(low, high);
        let x = self.scale(depth * 2., x);
        let x = self.clamp_k(x, -0.9, 0.9);
        let jitter = self.b.ins().fpromote(F64, x);
        let one = self.k64(1.);
        let x = self.mul(force, mu);
        let y = self.add(one, jitter);
        let push = self.mul(x, y);
        // `f64::min` against a finite bound.
        let less = self.lt(push, magnitude);
        let push = self.sel(less, push, magnitude);
        let sign = self.b.ins().fcopysign(one, relative);
        let sign = self.neg(sign);
        let f = self.mul(sign, push);
        let x = self.div(f, two_z);
        let x = self.add(relative, x);
        let slip = self.b.ins().fdemote(F32, x);
        self.store_node(i, 1, slip);
        let zero = self.k(0.);
        self.store_node(i, 0, zero);
        let y = self.b.ins().fdemote(F32, f);
        self.b.def_var(out, y);
        self.b.ins().jump(done, NO_ARGS);

        self.b.switch_to_block(done);
        self.b.use_var(out)
    }

    fn noise(&mut self, slot: u16) -> Value {
        let offset = Self::state_offset(slot, 0);
        let mix = |g: &mut Self, x: Value| {
            let s = g.b.ins().ushr_imm_u(x, 16);
            let x = g.b.ins().bxor(x, s);
            let x = g.b.ins().imul_imm_u(x, 0x7feb_352d_i64);
            let s = g.b.ins().ushr_imm_u(x, 15);
            let x = g.b.ins().bxor(x, s);
            let x = g.b.ins().imul_imm_u(x, 0x846c_a68b_i64);
            let s = g.b.ins().ushr_imm_u(x, 16);
            g.b.ins().bxor(x, s)
        };
        let stored = self.b.ins().load(I32, self.mem, self.state, offset);
        // An unseeded slot derives its seed from the voice and the slot.
        let voice = self.b.ins().iadd_imm_u(self.voice, 1);
        let voice = self.b.ins().ishl_imm_u(voice, 16);
        let salt = (u32::from(slot).wrapping_add(1)).wrapping_mul(0x9e37_79b9);
        let salt = self.b.ins().iconst(I32, i64::from(salt));
        let seed = self.b.ins().bxor(voice, salt);
        let seed = mix(self, seed);
        let empty = self.b.ins().icmp_imm_u(IntCC::Equal, seed, 0);
        let fallback = self.b.ins().iconst(I32, 0x6d2b_79f5);
        let seed = self.b.ins().select(empty, fallback, seed);
        let unseeded = self.b.ins().icmp_imm_u(IntCC::Equal, stored, 0);
        let x = self.b.ins().select(unseeded, seed, stored);
        let s = self.b.ins().ishl_imm_u(x, 13);
        let x = self.b.ins().bxor(x, s);
        let s = self.b.ins().ushr_imm_u(x, 17);
        let x = self.b.ins().bxor(x, s);
        let s = self.b.ins().ishl_imm_u(x, 5);
        let x = self.b.ins().bxor(x, s);
        self.b.ins().store(self.mem, x, self.state, offset);
        let x = mix(self, x);
        let x = self.b.ins().fcvt_from_sint(F32, x);
        self.scale(1.0 / 2_147_483_648.0, x)
    }

    // `f32::round(x) as u8`: halves round away from zero, and the conversion
    // saturates (a NaN becomes zero).
    fn round_to_u8(&mut self, x: Value) -> Value {
        let whole = self.b.ins().trunc(x);
        let part = self.sub(x, whole);
        let part = self.b.ins().fabs(part);
        let half = self.k(0.5);
        let up = self.ge(part, half);
        let one = self.k(1.);
        let one = self.b.ins().fcopysign(one, x);
        let next = self.add(whole, one);
        let x = self.sel(up, next, whole);
        let x = self.b.ins().fcvt_to_uint_sat(I32, x);
        let max = self.b.ins().iconst(I32, 255);
        self.b.ins().umin(x, max)
    }
    // `lo <= x && x <= hi` for unsigned integers.
    fn within(&mut self, x: Value, lo: u8, hi: u8) -> Value {
        let above = self
            .b
            .ins()
            .icmp_imm_u(IntCC::UnsignedGreaterThanOrEqual, x, i64::from(lo));
        let below = self
            .b
            .ins()
            .icmp_imm_u(IntCC::UnsignedLessThanOrEqual, x, i64::from(hi));
        self.b.ins().band(above, below)
    }
    fn zone_field(&mut self, zone: Value, ty: Type, offset: usize) -> Value {
        self.b.ins().load(ty, self.mem, zone, offset as i32)
    }

    // `ZoneReader` in the interpreter: the zone is chosen on the voice's first
    // sample, then read with linear interpolation by `Zone::read`. Readers that share
    // this one's position get their values and state here.
    fn zone_reader(&mut self, i: usize, list: Range<usize>, channel: u8, speed: Value) -> Value {
        if let Some(value) = self.shared[i] {
            return value;
        }
        let followers = std::mem::take(&mut self.sharing[i]);
        let channels: Vec<u8> = std::iter::once(channel)
            .chain(followers.iter().map(|f| f.1))
            .collect();
        let speed = self.finite(speed);
        let zero = self.k(0.);
        let outs: Vec<_> = channels.iter().map(|_| self.var(F32, zero)).collect();
        let done = self.b.create_block();

        // The zone index plus one, or -1 when no zone matches.
        let chosen = self.load_node(i, 1);
        let unset = self.is_zero(chosen);
        let select = self.b.create_block();
        let selected = self.b.create_block();
        let pick = self.var(F32, chosen);
        self.b.ins().brif(unset, select, NO_ARGS, selected, NO_ARGS);
        self.b.switch_to_block(select);
        let key = self.round_to_u8(self.pitch);
        let vel = self.scale(127., self.velocity);
        let vel = self.round_to_u8(vel);
        let assets = self.assets;
        let mut x = self.k(-1.);
        for j in list.rev() {
            let [lokey, hikey, lovel, hivel] = assets.zones[j].ranges;
            let keys = self.within(key, lokey, hikey);
            let vels = self.within(vel, lovel, hivel);
            let hit = self.b.ins().band(keys, vels);
            let index = self.k((j + 1) as f32);
            x = self.sel(hit, index, x);
        }
        self.store_node(i, 1, x);
        self.b.def_var(pick, x);
        self.b.ins().jump(selected, NO_ARGS);
        self.b.switch_to_block(selected);
        let chosen = self.b.use_var(pick);
        let index = self.b.ins().fcvt_to_uint_sat(I64, chosen);
        let index = self.b.ins().iadd_imm_s(index, -1);
        let count = self.assets.zones.len() as i64;
        let known = self
            .b
            .ins()
            .icmp_imm_u(IntCC::UnsignedLessThan, index, count);
        let read = self.b.create_block();
        self.b.ins().brif(known, read, NO_ARGS, done, NO_ARGS);

        self.b.switch_to_block(read);
        let bytes = self.b.ins().imul_imm_u(index, size_of::<Zone>() as i64);
        let bytes = if self.ptr == I64 {
            bytes
        } else {
            self.b.ins().ireduce(self.ptr, bytes)
        };
        let zone = self.b.ins().iadd(self.zones, bytes);
        let f64_at = |g: &mut Self, offset| g.zone_field(zone, F64, offset);
        let first = f64_at(self, offset_of!(Zone, first));
        let lo = f64_at(self, offset_of!(Zone, lo));
        let hi = f64_at(self, offset_of!(Zone, hi));
        let start = f64_at(self, offset_of!(Zone, start));
        let end = f64_at(self, offset_of!(Zone, end));
        let looped = self.zone_field(zone, I32, offset_of!(Zone, looped));
        let reverse = self.zone_field(zone, I32, offset_of!(Zone, reverse));
        let one_shot = self.zone_field(zone, I32, offset_of!(Zone, one_shot));
        let position_offset =
            (self.slots[i] * size_of::<NodeState>() + offset_of!(NodeState, position)) as i32;

        // The first sample of the voice starts playback.
        let started = self.load_node(i, 0);
        let fresh = self.is_zero(started);
        let begin = self.b.create_block();
        let begun = self.b.create_block();
        self.b.ins().brif(fresh, begin, NO_ARGS, begun, NO_ARGS);
        self.b.switch_to_block(begin);
        self.b
            .ins()
            .store(self.mem, first, self.nodes, position_offset);
        let one = self.k(1.);
        self.store_node(i, 0, one);
        self.b.ins().jump(begun, NO_ARGS);
        self.b.switch_to_block(begun);

        // `looped != 0 && (held || one_shot != 0)`
        let held = self.gt(self.gate, zero);
        let shot = self.b.ins().icmp_imm_u(IntCC::NotEqual, one_shot, 0);
        let either = self.b.ins().bor(held, shot);
        let has_loop = self.b.ins().icmp_imm_u(IntCC::NotEqual, looped, 0);
        let looping = self.b.ins().band(has_loop, either);
        let backwards = self.b.ins().icmp_imm_u(IntCC::NotEqual, reverse, 0);
        let pos = self
            .b
            .ins()
            .load(F64, self.mem, self.nodes, position_offset);
        let position = self.var(F64, pos);
        let past_hi = self.ge(pos, hi);
        let before_lo = self.lt(pos, lo);
        let wrap_forward = self.sel(backwards, before_lo, past_hi);
        let wrap = self.b.ins().band(looping, wrap_forward);
        let wrapping = self.b.create_block();
        let placed = self.b.create_block();
        self.b.ins().brif(wrap, wrapping, NO_ARGS, placed, NO_ARGS);
        self.b.switch_to_block(wrapping);
        let offset = self.sub(pos, lo);
        let span = self.sub(hi, lo);
        let call = self.b.ins().call(self.rem_euclid_64, &[offset, span]);
        let rem = self.b.inst_results(call)[0];
        let wrapped = self.add(lo, rem);
        self.b
            .ins()
            .store(self.mem, wrapped, self.nodes, position_offset);
        self.b.def_var(position, wrapped);
        self.b.ins().jump(placed, NO_ARGS);
        self.b.switch_to_block(placed);
        let pos = self.b.use_var(position);

        // Outside the playable range the zone is silent.
        let early = self.lt(pos, start);
        let late = self.ge(pos, end);
        let outside = self.b.ins().bor(early, late);
        let play = self.b.create_block();
        self.b.ins().brif(outside, done, NO_ARGS, play, NO_ARGS);
        self.b.switch_to_block(play);
        let frame = self.b.ins().fcvt_to_uint_sat(I64, pos);
        let after = self.b.ins().iadd_imm_u(frame, 1);
        let after_f = self.b.ins().fcvt_from_uint(F64, after);
        let at_hi = self.ge(after_f, hi);
        let to_lo = self.b.ins().band(looping, at_hi);
        let last = self.zone_field(zone, I64, offset_of!(Zone, last));
        let lo_index = self.zone_field(zone, I64, offset_of!(Zone, lo_index));
        let ahead = self.b.ins().umin(after, last);
        let next = self.b.ins().select(to_lo, lo_index, ahead);
        let whole = self.b.ins().trunc(pos);
        let fract = self.sub(pos, whole);
        let fract = self.b.ins().fdemote(F32, fract);
        let frames = self.zone_field(zone, self.ptr, offset_of!(Zone, frames));
        let address = |g: &mut Self, index: Value| {
            let offset = g.b.ins().ishl_imm_u(index, 3);
            let offset = if g.ptr == I64 {
                offset
            } else {
                g.b.ins().ireduce(g.ptr, offset)
            };
            g.b.ins().iadd(frames, offset)
        };
        let (at, ahead) = (address(self, frame), address(self, next));
        let mut sides = [None; 2];
        for side in [0, 1] {
            if channels
                .iter()
                .any(|&c| c == 0 || usize::from(c) == side + 1)
            {
                let a = self.b.ins().load(F32, self.mem, at, side as i32 * 4);
                let b = self.b.ins().load(F32, self.mem, ahead, side as i32 * 4);
                let x = self.sub(b, a);
                let x = self.mul(x, fract);
                sides[side] = Some(self.add(a, x));
            }
        }
        let gain = self.zone_field(zone, F32, offset_of!(Zone, gain));
        for (&channel, &out) in channels.iter().zip(&outs) {
            let value = match (channel, sides) {
                (1, [Some(l), _]) => l,
                (2, [_, Some(r)]) => r,
                (_, [Some(l), Some(r)]) => {
                    let x = self.add(l, r);
                    self.scale(0.5, x)
                }
                _ => unreachable!("every channel asked for was read"),
            };
            let y = self.mul(gain, value);
            self.b.def_var(out, y);
        }

        // The playback step, in the interpreter's operation order.
        let zone_rate = f64_at(self, offset_of!(Zone, rate));
        let root = f64_at(self, offset_of!(Zone, root));
        let stretch = f64_at(self, offset_of!(Zone, stretch));
        let rate = self.b.ins().fpromote(F64, self.rate);
        let step = self.div(zone_rate, rate);
        let speed = self.clamp_k(speed, 0., 64.);
        let speed = self.b.ins().fpromote(F64, speed);
        let step = self.mul(step, speed);
        let pitch = self.b.ins().fpromote(F64, self.pitch);
        let x = self.sub(pitch, root);
        let twelve = self.b.ins().f64const(12.);
        let x = self.div(x, twelve);
        let (min, max) = (self.b.ins().f64const(-12.), self.b.ins().f64const(12.));
        let x = self.clamp(x, min, max);
        let call = self.b.ins().call(self.exp2_64, &[x]);
        let ratio = self.b.inst_results(call)[0];
        let step = self.mul(step, ratio);
        let step = self.div(step, stretch);
        let back = self.neg(step);
        let step = self.sel(backwards, back, step);
        let moved = self.add(pos, step);
        self.b
            .ins()
            .store(self.mem, moved, self.nodes, position_offset);
        self.b.ins().jump(done, NO_ARGS);

        self.b.switch_to_block(done);
        if !followers.is_empty() {
            // The interpreter moves every reader itself, so each keeps its own state.
            let position = self
                .b
                .ins()
                .load(F64, self.mem, self.nodes, position_offset);
            let state = [0, 1].map(|k| self.load_node(i, k));
            for (&(j, _), &out) in followers.iter().zip(&outs[1..]) {
                let offset = self.slots[j] * size_of::<NodeState>();
                let offset = (offset + offset_of!(NodeState, position)) as i32;
                self.b.ins().store(self.mem, position, self.nodes, offset);
                self.store_node(j, 0, state[0]);
                self.store_node(j, 1, state[1]);
                self.shared[j] = Some(self.b.use_var(out));
            }
        }
        self.b.use_var(outs[0])
    }

    // Lowers one instruction to native code. `r` holds the values of the
    // preceding instructions.
    fn lower(&mut self, i: usize, op: &PatchOp, r: &[Value]) -> Value {
        use PatchOp::*;
        let at = |j: u16| r[usize::from(j)];
        match *op {
            Const(x) => self.k(x),
            Param(idx) => self
                .b
                .ins()
                .load(F32, self.mem, self.params, i32::from(idx.0) * 4),
            NoteFreq => self.freq,
            NoteVelocity => self.velocity,
            NoteGate => self.gate,
            DetuneRatio { cents } => self.k(detune_ratio(cents)),
            AudioInL => self.input[0],
            AudioInR => self.input[1],
            TargetFreq => self.target,
            NoteAge => self.age,
            SongBeats => self.beats,
            SongSeconds => self.seconds,
            Tempo => self.tempo,
            SampleRate => self.rate,
            KeysHeld { .. } => self.load_node(i, 0),
            NoteExpr { slot } => {
                let x = self
                    .b
                    .ins()
                    .load(F32, self.mem, self.expression, i32::from(slot) * 4);
                let magnitude = self.b.ins().fabs(x);
                let inf = self.k(f32::INFINITY);
                let set = self.lt(magnitude, inf);
                let unset = match slot {
                    0 | 6 => self.velocity,
                    5 => self.k(0.5),
                    2 | 4 => self.k(1.),
                    _ => self.k(0.),
                };
                self.sel(set, x, unset)
            }
            Add(a, b) => self.add(at(a), at(b)),
            Sub(a, b) => self.sub(at(a), at(b)),
            Mul(a, b) => self.mul(at(a), at(b)),
            Pow(a, b) => {
                let call = self.b.ins().call(self.pow, &[at(a), at(b)]);
                self.b.inst_results(call)[0]
            }
            Div(a, b) => self.div(at(a), at(b)),
            Abs(a) => self.b.ins().fabs(at(a)),
            Tanh(a) => self.call(Math::Tanh, at(a)),
            Clip { src, min, max } => self.clamp_k(at(src), min, max),
            Clamp { src, min, max } => {
                let lo = self.finite(at(min));
                let hi = self.finite(at(max));
                let swap = self.lt(hi, lo);
                let low = self.sel(swap, hi, lo);
                let keep = self.gt(hi, lo);
                let high = self.sel(keep, hi, lo);
                self.clamp(at(src), low, high)
            }
            Recip(a) => {
                let magnitude = self.b.ins().fabs(at(a));
                let tiny = self.k(1e-20);
                let small = self.lt(magnitude, tiny);
                let one = self.k(1.);
                let y = self.div(one, at(a));
                let zero = self.k(0.);
                self.sel(small, zero, y)
            }
            Exp2(a) => {
                let x = self.clamp_k(at(a), -100., 100.);
                self.call(Math::Exp2, x)
            }
            Log2(a) => {
                let x = self.at_least(at(a), 1e-20);
                self.call(Math::Log2, x)
            }
            Sqrt(a) => {
                let x = self.at_least(at(a), 0.);
                self.b.ins().sqrt(x)
            }
            OscSine { state_slot, freq } | OscSaw { state_slot, freq } => {
                let x = self.load_state(state_slot, 0);
                let step = self.phase_step(at(freq), 0.5);
                let next = self.advance_phase(x, step);
                self.store_state(state_slot, 0, next);
                if matches!(op, OscSine { .. }) {
                    let x = self.scale(TAU, x);
                    self.call(Math::Sin, x)
                } else {
                    let ramp = self.scale(2., x);
                    let one = self.k(1.);
                    let ramp = self.sub(ramp, one);
                    let edge = self.blep(x, step);
                    self.sub(ramp, edge)
                }
            }
            OscSquare {
                state_slot,
                freq,
                duty,
            } => {
                let x = self.load_state(state_slot, 0);
                let step = self.phase_step(at(freq), 0.5);
                let next = self.advance_phase(x, step);
                self.store_state(state_slot, 0, next);
                let width = self.finite(at(duty));
                let width = self.clamp_k(width, 0.02, 0.98);
                let y = self.pulse(x, width);
                let rise = self.blep(x, step);
                let y = self.add(y, rise);
                let shifted = self.sub(x, width);
                let shifted = self.rem_euclid_one(shifted);
                let fall = self.blep(shifted, step);
                self.sub(y, fall)
            }
            OscTriangle { state_slot, freq } => {
                let step = self.phase_step(at(freq), 0.45);
                let u = self.load_state(state_slot, 0);
                let next = self.advance_phase(u, step);
                self.store_state(state_slot, 0, next);
                self.triangle(i, u, step)
            }
            Osc {
                state_slot,
                waveform,
                freq,
                duty,
                fm,
                phase,
            } => {
                let hz = self.add(at(freq), at(fm));
                let step = self.phase_step(hz, 0.45);
                let stored = self.load_state(state_slot, 0);
                let offset = self.finite(at(phase));
                let u = self.add(stored, offset);
                let u = self.rem_euclid_one(u);
                let next = self.advance_phase(stored, step);
                self.store_state(state_slot, 0, next);
                match waveform {
                    0 => {
                        let x = self.scale(TAU, u);
                        self.call(Math::Sin, x)
                    }
                    1 => {
                        let ramp = self.scale(2., u);
                        let one = self.k(1.);
                        let ramp = self.sub(ramp, one);
                        let edge = self.blep(u, step);
                        self.sub(ramp, edge)
                    }
                    2 => {
                        let width = self.finite(at(duty));
                        let width = self.clamp_k(width, 0.02, 0.98);
                        let y = self.pulse(u, width);
                        let rise = self.blep(u, step);
                        let y = self.add(y, rise);
                        let one = self.k(1.);
                        let shifted = self.add(u, one);
                        let shifted = self.sub(shifted, width);
                        let shifted = self.fract(shifted);
                        let fall = self.blep(shifted, step);
                        self.sub(y, fall)
                    }
                    _ => self.triangle(i, u, step),
                }
            }
            NoiseWhite { state_slot } => self.noise(state_slot),
            FilterSvfLp {
                state_slot,
                input,
                cutoff_hz,
                q,
            }
            | FilterSvfHp {
                state_slot,
                input,
                cutoff_hz,
                q,
            }
            | FilterSvfBp {
                state_slot,
                input,
                cutoff_hz,
                q,
            } => {
                let mode = match op {
                    FilterSvfHp { .. } => 1,
                    FilterSvfBp { .. } => 2,
                    _ => 0,
                };
                let ic = [
                    self.load_state(state_slot, 0),
                    self.load_state(state_slot, 1),
                ];
                let (y, [ic1, ic2]) = self.svf(ic, at(input), at(cutoff_hz), at(q), mode);
                self.store_state(state_slot, 0, ic1);
                self.store_state(state_slot, 1, ic2);
                y
            }
            FilterNotch {
                input,
                cutoff_hz,
                q,
                ..
            } => {
                let ic = [self.load_node(i, 0), self.load_node(i, 1)];
                let x = self.finite(at(input));
                let q = self.finite(at(q));
                let q = self.clamp_k(q, 0.1, 30.);
                let cutoff = self.finite(at(cutoff_hz));
                let (band, [ic1, ic2]) = self.svf(ic, x, cutoff, q, 2);
                self.store_node(i, 0, ic1);
                self.store_node(i, 1, ic2);
                let band = self.div(band, q);
                self.sub(x, band)
            }
            OnePoleLp {
                state_slot,
                input,
                cutoff_hz,
            } => {
                let y = self.load_state(state_slot, 0);
                let x = self.sub(at(input), y);
                let pole = self.pole(at(cutoff_hz));
                let x = self.mul(x, pole);
                let y = self.add(y, x);
                self.store_state(state_slot, 0, y);
                y
            }
            OnePoleHp {
                state_slot,
                input,
                cutoff_hz,
            } => {
                let low = self.load_state(state_slot, 0);
                let x = self.finite(at(input));
                let d = self.sub(x, low);
                let cutoff = self.finite(at(cutoff_hz));
                let pole = self.pole(cutoff);
                let d = self.mul(d, pole);
                let low = self.add(low, d);
                self.store_state(state_slot, 0, low);
                self.sub(x, low)
            }
            Allpass1 {
                state_slot,
                input,
                freq_hz,
            } => {
                let stored = self.load_state(state_slot, 0);
                let x = self.finite(at(input));
                let hz = self.finite(at(freq_hz));
                let ratio = self.div(hz, self.rate);
                let ratio = self.clamp_k(ratio, 0.00001, 0.49);
                let t = self.scale(PI, ratio);
                let t = self.call(Math::Tan, t);
                let one = self.k(1.);
                let top = self.sub(t, one);
                let bottom = self.add(t, one);
                let a = self.div(top, bottom);
                let y = self.mul(a, x);
                let y = self.add(y, stored);
                let fed = self.mul(a, y);
                let next = self.sub(x, fed);
                self.store_state(state_slot, 0, next);
                y
            }
            EnvAdsr {
                state_slot,
                attack_s,
                decay_s,
                sustain,
                release_s,
                one_shot,
            } => self.adsr(
                state_slot,
                [attack_s, decay_s, sustain, release_s],
                one_shot,
            ),
            Mseg {
                ref attack,
                ref release,
                sustain,
                one_shot,
                ..
            } => self.mseg(i, attack, release, sustain, one_shot),
            Slew {
                state_slot,
                input,
                rise_s,
                fall_s,
            } => {
                let y = self.load_state(state_slot, 0);
                let started = self.load_node(i, 0);
                let x = self.finite(at(input));
                let rising = self.gt(x, y);
                let time = self.sel(rising, at(rise_s), at(fall_s));
                let time = self.finite(time);
                let time = self.clamp_k(time, 0., 60.);
                let span = self.mul(time, self.rate);
                let minus_one = self.k(-1.);
                let k = self.div(minus_one, span);
                let k = self.call(Math::ExpM1, k);
                let k = self.neg(k);
                let fresh = self.is_zero(started);
                let instant = self.is_zero(time);
                let jump = self.b.ins().bor(fresh, instant);
                let one = self.k(1.);
                let k = self.sel(jump, one, k);
                self.store_node(i, 0, one);
                let d = self.sub(x, y);
                let d = self.mul(d, k);
                let y = self.add(y, d);
                self.store_state(state_slot, 0, y);
                y
            }
            Hold {
                state_slot,
                input,
                rate_hz,
            } => {
                let phase = self.load_state(state_slot, 0);
                let started = self.load_node(i, 0);
                let held = self.load_node(i, 1);
                let one = self.k(1.);
                let due = self.ge(phase, one);
                let fresh = self.is_zero(started);
                let sample = self.b.ins().bor(due, fresh);
                let wrapped = self.fract(phase);
                let phase = self.sel(sample, wrapped, phase);
                let started = self.sel(sample, one, started);
                let held = self.sel(sample, at(input), held);
                self.store_node(i, 0, started);
                self.store_node(i, 1, held);
                let hz = self.finite(at(rate_hz));
                let step = self.div(hz, self.rate);
                let step = self.clamp_k(step, 0., 1.);
                let phase = self.add(phase, step);
                self.store_state(state_slot, 0, phase);
                held
            }
            Resonator {
                input,
                freq_hz,
                decay_s,
                ..
            } => {
                let hz = self.finite(at(freq_hz));
                let ratio = self.div(hz, self.rate);
                let ratio = self.clamp_k(ratio, 0., 0.49);
                let w = self.scale(TAU, ratio);
                let decay = self.finite(at(decay_s));
                let decay = self.at_least(decay, 1e-5);
                let span = self.mul(decay, self.rate);
                let x = self.k(-6.907755);
                let x = self.div(x, span);
                let radius = self.call(Math::Exp, x);
                let scratch = offset_of!(Frame, scratch) as i32;
                let out = self.b.ins().iadd_imm_s(self.frame, i64::from(scratch));
                self.b.ins().call(self.sin_cos, &[w, out]);
                let sin = self.b.ins().load(F32, self.mem, self.frame, scratch);
                let cos = self.b.ins().load(F32, self.mem, self.frame, scratch + 4);
                let (re, im) = (self.load_node(i, 0), self.load_node(i, 1));
                let a = self.mul(cos, re);
                let b = self.mul(sin, im);
                let x = self.sub(a, b);
                let x = self.mul(radius, x);
                let driven = self.finite(at(input));
                let y = self.add(x, driven);
                let a = self.mul(sin, re);
                let b = self.mul(cos, im);
                let x = self.add(a, b);
                let x = self.mul(radius, x);
                self.store_node(i, 1, x);
                self.store_node(i, 0, y);
                y
            }
            // The delay line itself is written after every instruction has run.
            DelayWrite { input, .. } => {
                if usize::from(input) < i {
                    at(input)
                } else {
                    self.k(0.)
                }
            }
            BowJunction {
                v_h,
                v_bow,
                force,
                v_hr,
                z_eff,
                mu_s,
                mu_d,
                v0,
                noise,
                ..
            } => {
                let x = self.add(at(v_h), at(v_hr));
                let x = self.sub(x, at(v_bow));
                let relative = self.finite(x);
                let force = self.finite(at(force));
                let impedance = self.finite(at(z_eff));
                self.bow(i, relative, force, impedance, [mu_s, mu_d, v0, noise])
            }
            DelayRead {
                delay_slot,
                delay_s,
                max_s,
                interp,
            } => self.delay_read(i, delay_slot, at(delay_s), max_s, interp),
            WaveguideString {
                delay_slot,
                excite,
                freq_hz,
                feedback,
                damping,
            } => self.string(
                delay_slot,
                [at(excite), at(freq_hz), at(feedback), at(damping)],
            ),
            Shape {
                table_idx,
                src,
                adaa,
                ..
            } => self.shape(i, usize::from(table_idx), at(src), adaa),
            Wavetable {
                state_slot,
                table_idx,
                freq,
                position,
                warp_mode,
                warp,
            } => {
                let step = self.phase_step(at(freq), 0.45);
                let phase = self.load_state(state_slot, 0);
                let warp = self.finite(at(warp));
                let (u, dt) = self.warp_phase(phase, step, warp_mode, warp);
                let next = self.advance_phase(phase, step);
                self.store_state(state_slot, 0, next);
                self.wavetable(i, usize::from(table_idx), u, dt, at(position))
            }
            ZoneReader {
                first_zone,
                zone_count,
                channel,
                speed,
                ..
            } => {
                let first = first_zone as usize;
                self.zone_reader(i, first..first + zone_count as usize, channel, at(speed))
            }
        }
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
mod E_jit_failure;
#[cfg(test)]
#[allow(non_snake_case)]
mod W_patch_cache;
#[cfg(test)]
#[allow(non_snake_case)]
mod W_patch_errors;
