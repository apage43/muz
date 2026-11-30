//! Lexical `node` enforcement and SSA/DAG lowering of `.mz` `patch` declarations
//! into `muz_types::PatchProgram` + `muz_types::DeviceSpec`.

use crate::types::{DimType, check_add_sub, check_div, check_mul, normalize_unit_value};
use muz_syntax::*;
use muz_types::{
    ByteSpan, DeviceCategory, DeviceSpec, Diagnostic, DiagnosticSeverity, ParamIdx, ParamScale,
    ParamSpec, PatchOp, PatchProgram, SampleZoneSpec, WarpMode,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub struct CompiledPatch {
    pub program: PatchProgram,
    pub device_spec: DeviceSpec,
}

/// Optional pre-evaluated tables/zones/constants supplied by `muz-score` when compiling
/// patches that reference module-level `let`/`fn`-computed shape tables, wavetables, or zones.
#[derive(Clone, Debug, Default)]
pub struct PatchExternData {
    pub shape_tables: BTreeMap<String, Vec<[f32; 2]>>,
    pub wavetables: BTreeMap<String, Vec<Vec<f32>>>,
    pub sample_zones: BTreeMap<String, Vec<SampleZoneSpec>>,
}

/// Checks lexical `node` state identity, dimensional units, and lowers `PatchDecl` to `PatchProgram`.
pub fn compile_patch(
    file: &str,
    patch: &PatchDecl,
    asset_names: &BTreeSet<String>,
    global_consts: &BTreeMap<String, (f64, DimType)>,
    diagnostics: &mut Vec<Diagnostic>,
) -> CompiledPatch {
    compile_patch_with_extern(
        file,
        patch,
        asset_names,
        global_consts,
        &PatchExternData::default(),
        diagnostics,
    )
}

/// Same as [`compile_patch`], with additional pre-evaluated shape tables, wavetables, and sample zones.
pub fn compile_patch_with_extern(
    file: &str,
    patch: &PatchDecl,
    asset_names: &BTreeSet<String>,
    global_consts: &BTreeMap<String, (f64, DimType)>,
    extern_data: &PatchExternData,
    diagnostics: &mut Vec<Diagnostic>,
) -> CompiledPatch {
    let mut lowerer = PatchLowerer {
        file,
        asset_names,
        global_consts,
        extern_data,
        diagnostics,
        ops: Vec::new(),
        state_f32_slots: 0,
        delay_line_slots: 0,
        oversample: 1,
        feedback_edges: Vec::new(),
        shape_tables: Vec::new(),
        wavetables: Vec::new(),
        sample_zones: Vec::new(),
        env: BTreeMap::new(),
        param_defaults: BTreeMap::new(),
        node_delay_refs: BTreeMap::new(),
    };

    // Register typed patch parameters as `Param(ParamIdx(i))`
    let mut param_specs = Vec::with_capacity(patch.params.len());
    for (idx, p) in patch.params.iter().enumerate() {
        let dim = p.ty.as_ref().map_or(DimType::Scalar, DimType::from_type_ref);
        let default_val = if let Some(def) = &p.default {
            let (val, def_dim) = lowerer.eval_const_param(def);
            if !def_dim.is_compatible_with(dim) {
                lowerer.error(
                    "E0202",
                    def.span,
                    format!(
                        "patch parameter `{}` expects dimension `{dim}`, found `{def_dim}`",
                        p.name.name
                    ),
                );
            }
            val as f32
        } else {
            match dim {
                DimType::Hz => 1000.0,
                DimType::Seconds => 0.1,
                DimType::Ratio => 0.5,
                DimType::Db => 0.0,
                _ => 0.0,
            }
        };
        let scale = match dim {
            DimType::Hz => ParamScale::LogHz {
                min_hz: 20.0,
                max_hz: 20_000.0,
            },
            DimType::Db => ParamScale::Decibel {
                min_db: -60.0,
                max_db: 24.0,
            },
            DimType::Ratio => ParamScale::Linear { min: 0.0, max: 1.0 },
            DimType::Seconds => ParamScale::Linear {
                min: 0.0005,
                max: 10.0,
            },
            DimType::Bool => ParamScale::Boolean,
            _ => ParamScale::Linear {
                min: -100.0,
                max: 100.0,
            },
        };
        let op_idx = lowerer.push_op(PatchOp::Param(ParamIdx(idx as u16)));
        lowerer.env.insert(p.name.name.clone(), (op_idx, dim));
        lowerer
            .param_defaults
            .insert(p.name.name.clone(), (default_val as f64, dim));
        param_specs.push(ParamSpec {
            index: ParamIdx(idx as u16),
            id: p.name.name.clone(),
            label: p.name.name.clone(),
            scale,
            default_value: default_val,
            automatable: true,
            per_voice: patch.kind == PatchKind::Instrument,
        });
    }

    let mut out_pair: Option<(u16, u16)> = None;
    for stmt in &patch.stmts {
        match stmt {
            Stmt::Node(ns) => {
                let before_delays = lowerer.delay_line_slots;
                let (idx, dim) = lowerer.lower_expr(&ns.value, StateContext::NodeRhs);
                lowerer.env.insert(ns.name.name.clone(), (idx, dim));
                if lowerer.delay_line_slots > before_delays {
                    if let Some(PatchOp::DelayRead { delay_slot, .. }) =
                        lowerer.ops.get(idx as usize).cloned()
                    {
                        lowerer
                            .node_delay_refs
                            .insert(ns.name.name.clone(), (delay_slot, idx));
                    }
                }
            }
            Stmt::Let(ld) => {
                if ld.name.name == "oversample" {
                    let (v, _) = lowerer.eval_const_param(&ld.value);
                    lowerer.oversample = normalize_oversample(v);
                }
                let (idx, dim) = lowerer.lower_expr(&ld.value, StateContext::PureOnly);
                if let Some(ty) = &ld.ty {
                    let expected = DimType::from_type_ref(ty);
                    if !dim.is_compatible_with(expected) {
                        lowerer.error(
                            "E0202",
                            ld.value.span,
                            format!(
                                "binding `{}` declared as `{expected}`, found `{dim}`",
                                ld.name.name
                            ),
                        );
                    }
                }
                lowerer.env.insert(ld.name.name.clone(), (idx, dim));
            }
            Stmt::Out(expr, _) => {
                out_pair = Some(lowerer.lower_out_expr(expr));
            }
            Stmt::Expr(e) => {
                // Allow bare `oversample(2)` and `delay.write(...)` statements inside `patch`.
                if let ExprKind::Call { callee, args } = &e.kind {
                    if let Some(path) = expr_dotted_name(callee) {
                        if path == "oversample" {
                            if let Some(a) = args.first() {
                                let (v, _) = lowerer.eval_const_param(&a.value);
                                lowerer.oversample = normalize_oversample(v);
                            }
                            continue;
                        }
                        if path == "delay.write" {
                            lowerer.lower_expr(e, StateContext::NodeRhs);
                            continue;
                        }
                    }
                }
                lowerer.lower_expr(e, StateContext::PureOnly);
            }
            Stmt::Return(Some(e), _) => {
                out_pair = Some(lowerer.lower_out_expr(e));
            }
            Stmt::Return(None, _) => {}
        }
    }

    let (out_left, out_right) = match out_pair {
        Some(pair) => pair,
        None => {
            if let Some(expr) = &patch.out_expr {
                lowerer.lower_out_expr(expr)
            } else {
                lowerer.error(
                    "E0211",
                    patch.span,
                    format!("patch `{}` is missing an `out` expression", patch.name.name),
                );
                let z = lowerer.push_op(PatchOp::Const(0.0));
                (z, z)
            }
        }
    };

    let program = PatchProgram {
        name: patch.name.name.clone(),
        state_f32_slots: lowerer.state_f32_slots,
        delay_line_slots: lowerer.delay_line_slots,
        ops: lowerer.ops,
        out_left,
        out_right,
        is_fx: matches!(patch.kind, PatchKind::Fx),
        oversample: lowerer.oversample,
        feedback_edges: lowerer.feedback_edges,
        shape_tables: lowerer.shape_tables,
        wavetables: lowerer.wavetables,
        sample_zones: lowerer.sample_zones,
    };

    let (audio_in, category) = match patch.kind {
        PatchKind::Instrument => (0, DeviceCategory::Instrument),
        PatchKind::Fx => (2, DeviceCategory::InsertFx),
    };

    let device_spec = DeviceSpec {
        type_id: format!("patch.{}", patch.name.name),
        category,
        audio_in_channels: audio_in,
        audio_out_channels: 2,
        sidechain_in_channels: 0,
        params: param_specs,
        supports_exact_checkpoint: true,
    };

    CompiledPatch {
        program,
        device_spec,
    }
}

fn normalize_oversample(v: f64) -> u8 {
    match v.round() as i32 {
        4 => 4,
        2 => 2,
        _ => 1,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StateContext {
    /// Direct RHS of `node <id> = ...`: all stateful ops permitted at top of RHS.
    NodeRhs,
    /// Inside `out ...`: `env.adsr(...)`/`env.mseg(...)` permitted inline; other stateful ops require `node`.
    OutExpr,
    /// Anywhere else (`let`, nested call arguments): stateful ops forbidden.
    PureOnly,
}

struct PatchLowerer<'a> {
    file: &'a str,
    asset_names: &'a BTreeSet<String>,
    global_consts: &'a BTreeMap<String, (f64, DimType)>,
    extern_data: &'a PatchExternData,
    diagnostics: &'a mut Vec<Diagnostic>,
    ops: Vec<PatchOp>,
    state_f32_slots: u16,
    delay_line_slots: u16,
    oversample: u8,
    feedback_edges: Vec<(u16, u16)>,
    shape_tables: Vec<Vec<[f32; 2]>>,
    wavetables: Vec<Vec<Vec<f32>>>,
    sample_zones: Vec<SampleZoneSpec>,
    env: BTreeMap<String, (u16, DimType)>,
    param_defaults: BTreeMap<String, (f64, DimType)>,
    node_delay_refs: BTreeMap<String, (u16, u16)>,
}

impl<'a> PatchLowerer<'a> {
    fn error(&mut self, code: &str, span: ByteSpan, msg: impl Into<String>) {
        self.diagnostics.push(Diagnostic {
            code: code.to_owned(),
            severity: DiagnosticSeverity::Error,
            file: self.file.to_owned(),
            span,
            message: msg.into(),
        });
    }

    fn push_op(&mut self, op: PatchOp) -> u16 {
        let idx = self.ops.len() as u16;
        self.ops.push(op);
        idx
    }

    fn alloc_state(&mut self, count: u16) -> u16 {
        let slot = self.state_f32_slots;
        self.state_f32_slots = self.state_f32_slots.saturating_add(count);
        slot
    }

    fn alloc_delay(&mut self) -> u16 {
        let slot = self.delay_line_slots;
        self.delay_line_slots = self.delay_line_slots.saturating_add(1);
        slot
    }

    fn eval_const_param(&mut self, expr: &Expr) -> (f64, DimType) {
        match &expr.kind {
            ExprKind::Number { value, unit, .. } => {
                (normalize_unit_value(*value, *unit), DimType::from_unit(*unit))
            }
            ExprKind::Bool(b) => (if *b { 1.0 } else { 0.0 }, DimType::Bool),
            ExprKind::PitchLit { midi, .. } => (*midi, DimType::Pitch),
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr,
            } => {
                let (v, d) = self.eval_const_param(expr);
                (-v, d)
            }
            ExprKind::Unary {
                op: UnaryOp::Pos,
                expr,
            } => self.eval_const_param(expr),
            ExprKind::Binary { op, lhs, rhs } => {
                let (lv, ld) = self.eval_const_param(lhs);
                let (rv, rd) = self.eval_const_param(rhs);
                match op {
                    BinaryOp::Add => (lv + rv, check_add_sub(ld, rd).unwrap_or(DimType::Any)),
                    BinaryOp::Sub => (lv - rv, check_add_sub(ld, rd).unwrap_or(DimType::Any)),
                    BinaryOp::Mul => (lv * rv, check_mul(ld, rd).unwrap_or(DimType::Any)),
                    BinaryOp::Div => (
                        if rv.abs() > 1e-12 { lv / rv } else { 0.0 },
                        check_div(ld, rd).unwrap_or(DimType::Any),
                    ),
                    _ => (0.0, DimType::Any),
                }
            }
            ExprKind::Ident(id) => self
                .param_defaults
                .get(id)
                .or_else(|| self.global_consts.get(id))
                .copied()
                .unwrap_or((0.0, DimType::Any)),
            _ => (0.0, DimType::Any),
        }
    }

    fn eval_string_arg(&self, expr: &Expr) -> Option<String> {
        match &expr.kind {
            ExprKind::StringLit(s) => Some(s.clone()),
            ExprKind::Ident(s) => Some(s.clone()),
            _ => None,
        }
    }

    fn lower_out_expr(&mut self, expr: &Expr) -> (u16, u16) {
        if let ExprKind::Call { callee, args } = &expr.kind {
            if let Some(path) = expr_dotted_name(callee) {
                if path == "stereo" {
                    if args.len() == 1 {
                        let (m, _) = self.lower_expr(&args[0].value, StateContext::OutExpr);
                        return (m, m);
                    } else if args.len() == 2 {
                        let (l, _) = self.lower_expr(&args[0].value, StateContext::OutExpr);
                        let (r, _) = self.lower_expr(&args[1].value, StateContext::OutExpr);
                        return (l, r);
                    } else {
                        self.error(
                            "E0212",
                            expr.span,
                            format!(
                                "`stereo(...)` expects 1 (mono-to-stereo) or 2 (left, right) arguments, found {}",
                                args.len()
                            ),
                        );
                        let z = self.push_op(PatchOp::Const(0.0));
                        return (z, z);
                    }
                }
            }
        }
        let (m, _) = self.lower_expr(expr, StateContext::OutExpr);
        (m, m)
    }

    fn lower_expr(&mut self, expr: &Expr, ctx: StateContext) -> (u16, DimType) {
        match &expr.kind {
            ExprKind::Number { value, unit, .. } => {
                let norm = normalize_unit_value(*value, *unit);
                let dim = DimType::from_unit(*unit);
                let idx = self.push_op(PatchOp::Const(norm as f32));
                (idx, dim)
            }
            ExprKind::Bool(b) => {
                let idx = self.push_op(PatchOp::Const(if *b { 1.0 } else { 0.0 }));
                (idx, DimType::Bool)
            }
            ExprKind::Ident(name) => {
                if self.asset_names.contains(name) {
                    self.error(
                        "E0221",
                        expr.span,
                        format!("cannot reference module asset `{name}` directly inside a real-time `patch`"),
                    );
                    let idx = self.push_op(PatchOp::Const(0.0));
                    return (idx, DimType::Any);
                }
                if let Some(&(idx, dim)) = self.env.get(name) {
                    return (idx, dim);
                }
                if let Some(&(val, dim)) = self.global_consts.get(name) {
                    let idx = self.push_op(PatchOp::Const(val as f32));
                    return (idx, dim);
                }
                match name.as_str() {
                    "tempo" => return (self.push_op(PatchOp::Tempo), DimType::Bpm),
                    "sample_rate" => return (self.push_op(PatchOp::SampleRate), DimType::Hz),
                    "pi" | "PI" => {
                        return (
                            self.push_op(PatchOp::Const(std::f32::consts::PI)),
                            DimType::Scalar,
                        );
                    }
                    "tau" | "TAU" => {
                        return (
                            self.push_op(PatchOp::Const(std::f32::consts::TAU)),
                            DimType::Scalar,
                        );
                    }
                    _ => {}
                }
                self.error(
                    "E0203",
                    expr.span,
                    format!("undefined identifier `{name}` in `patch`"),
                );
                let idx = self.push_op(PatchOp::Const(0.0));
                (idx, DimType::Any)
            }
            ExprKind::Field { base, field } => {
                if let ExprKind::Ident(root) = &base.kind {
                    match root.as_str() {
                        "note" => {
                            return match field.name.as_str() {
                                "freq" => (self.push_op(PatchOp::NoteFreq), DimType::Hz),
                                "target_freq" => (self.push_op(PatchOp::TargetFreq), DimType::Hz),
                                "vel" | "velocity" => {
                                    (self.push_op(PatchOp::NoteVelocity), DimType::Ratio)
                                }
                                "gate" => (self.push_op(PatchOp::NoteGate), DimType::Signal),
                                "age" => (self.push_op(PatchOp::NoteAge), DimType::Seconds),
                                "brightness" => {
                                    (self.push_op(PatchOp::NoteExpr { slot: 6 }), DimType::Signal)
                                }
                                "pressure" => {
                                    (self.push_op(PatchOp::NoteExpr { slot: 7 }), DimType::Signal)
                                }
                                "expression" => {
                                    (self.push_op(PatchOp::NoteExpr { slot: 2 }), DimType::Signal)
                                }
                                "tuning" => {
                                    (self.push_op(PatchOp::NoteExpr { slot: 3 }), DimType::Signal)
                                }
                                other => {
                                    self.error(
                                        "E0203",
                                        field.span,
                                        format!("unknown `note` field `{other}`; expected freq, target_freq, vel, gate, age, brightness, pressure, expression, or tuning"),
                                    );
                                    (self.push_op(PatchOp::Const(0.0)), DimType::Any)
                                }
                            };
                        }
                        "audio" => {
                            return match field.name.as_str() {
                                "in_l" | "left" => (self.push_op(PatchOp::AudioInL), DimType::Signal),
                                "in_r" | "right" => {
                                    (self.push_op(PatchOp::AudioInR), DimType::Signal)
                                }
                                "sample_rate" => {
                                    (self.push_op(PatchOp::SampleRate), DimType::Hz)
                                }
                                other => {
                                    self.error(
                                        "E0203",
                                        field.span,
                                        format!("unknown `audio` field `{other}`; expected in_l, in_r, or sample_rate"),
                                    );
                                    (self.push_op(PatchOp::Const(0.0)), DimType::Any)
                                }
                            };
                        }
                        "song" => {
                            return match field.name.as_str() {
                                "beats" => (self.push_op(PatchOp::SongBeats), DimType::Scalar),
                                "seconds" => (self.push_op(PatchOp::SongSeconds), DimType::Seconds),
                                "tempo" => (self.push_op(PatchOp::Tempo), DimType::Bpm),
                                other => {
                                    self.error(
                                        "E0203",
                                        field.span,
                                        format!("unknown `song` field `{other}`; expected beats, seconds, or tempo"),
                                    );
                                    (self.push_op(PatchOp::Const(0.0)), DimType::Any)
                                }
                            };
                        }
                        _ => {}
                    }
                }
                // Check qualified constant lookup `alias.name`
                if let Some(full) = expr_dotted_name(expr) {
                    if let Some(&(val, dim)) = self.global_consts.get(&full) {
                        return (self.push_op(PatchOp::Const(val as f32)), dim);
                    }
                }
                self.lower_expr(base, StateContext::PureOnly)
            }
            ExprKind::Unary { op, expr: inner } => match op {
                UnaryOp::Pos => self.lower_expr(inner, ctx),
                UnaryOp::Neg => {
                    let sub_ctx = if ctx == StateContext::NodeRhs {
                        StateContext::NodeRhs
                    } else {
                        StateContext::PureOnly
                    };
                    let (v, dim) = self.lower_expr(inner, sub_ctx);
                    let zero = self.push_op(PatchOp::Const(0.0));
                    let sub = self.push_op(PatchOp::Sub(zero, v));
                    (sub, dim)
                }
                UnaryOp::Not => {
                    let (v, _) = self.lower_expr(inner, StateContext::PureOnly);
                    let one = self.push_op(PatchOp::Const(1.0));
                    let sub = self.push_op(PatchOp::Sub(one, v));
                    (sub, DimType::Bool)
                }
            },
            ExprKind::Binary { op, lhs, rhs } => {
                let sub_ctx = match ctx {
                    StateContext::NodeRhs => StateContext::NodeRhs,
                    StateContext::OutExpr => StateContext::OutExpr,
                    StateContext::PureOnly => StateContext::PureOnly,
                };
                let (l_idx, l_dim) = self.lower_expr(lhs, sub_ctx);
                let (r_idx, r_dim) = self.lower_expr(rhs, sub_ctx);
                match op {
                    BinaryOp::Add => {
                        let dim = match check_add_sub(l_dim, r_dim) {
                            Ok(d) => d,
                            Err(msg) => {
                                self.error("E0201", expr.span, msg);
                                DimType::Any
                            }
                        };
                        (self.push_op(PatchOp::Add(l_idx, r_idx)), dim)
                    }
                    BinaryOp::Sub => {
                        let dim = match check_add_sub(l_dim, r_dim) {
                            Ok(d) => d,
                            Err(msg) => {
                                self.error("E0201", expr.span, msg);
                                DimType::Any
                            }
                        };
                        (self.push_op(PatchOp::Sub(l_idx, r_idx)), dim)
                    }
                    BinaryOp::Mul => {
                        let dim = match check_mul(l_dim, r_dim) {
                            Ok(d) => d,
                            Err(msg) => {
                                self.error("E0201", expr.span, msg);
                                DimType::Any
                            }
                        };
                        (self.push_op(PatchOp::Mul(l_idx, r_idx)), dim)
                    }
                    BinaryOp::Div => {
                        let dim = match check_div(l_dim, r_dim) {
                            Ok(d) => d,
                            Err(msg) => {
                                self.error("E0201", expr.span, msg);
                                DimType::Any
                            }
                        };
                        (self.push_op(PatchOp::Div(l_idx, r_idx)), dim)
                    }
                    _ => (self.push_op(PatchOp::Const(0.0)), DimType::Any),
                }
            }
            ExprKind::Call { callee, args } => {
                let path = expr_dotted_name(callee).unwrap_or_default();
                self.lower_patch_call(&path, args, expr.span, ctx)
            }
            _ => (self.push_op(PatchOp::Const(0.0)), DimType::Any),
        }
    }

    fn lower_patch_call(
        &mut self,
        path: &str,
        args: &[CallArg],
        span: ByteSpan,
        ctx: StateContext,
    ) -> (u16, DimType) {
        // Enforce lexical `node` state identity!
        if is_strict_stateful_op(path) && ctx != StateContext::NodeRhs {
            self.error(
                "E0210",
                span,
                format!(
                    "stateful operator `{path}` inside `patch` must be bound via lexical `node <id> = {path}(...)`"
                ),
            );
        }
        if is_env_op(path) && ctx == StateContext::PureOnly {
            self.error(
                "E0210",
                span,
                format!(
                    "stateful envelope `{path}` must be bound via `node <id> = {path}(...)` (or placed directly in `out`)"
                ),
            );
        }

        match path {
            "detune" => {
                let cents = args
                    .first()
                    .map(|a| {
                        let (val, dim) = self.eval_const_param(&a.value);
                        if dim == DimType::Semitones {
                            (val * 100.0) as f32
                        } else if dim.is_compatible_with(DimType::Scalar) {
                            val as f32
                        } else {
                            self.error(
                                "E0201",
                                a.value.span,
                                format!("`detune(...)` expects Semitones/cents (`c` or `st`) or scalar cents, found `{dim}`"),
                            );
                            0.0
                        }
                    })
                    .unwrap_or(0.0);
                (self.push_op(PatchOp::DetuneRatio { cents }), DimType::Scalar)
            }
            "keys_held" => {
                let (gap_s, _) = self.const_arg_by_pos_or_name(args, 0, "gap", 0.05, DimType::Seconds);
                (
                    self.push_op(PatchOp::KeysHeld { gap_s: gap_s as f32 }),
                    DimType::Scalar,
                )
            }
            "note.expr" => {
                let (slot, _) = self.const_arg_by_pos_or_name(args, 0, "slot", 0.0, DimType::Scalar);
                (
                    self.push_op(PatchOp::NoteExpr {
                        slot: (slot.round().clamp(0.0, 255.0)) as u8,
                    }),
                    DimType::Signal,
                )
            }
            "tanh" => {
                let src = args
                    .first()
                    .map(|a| self.lower_expr(&a.value, StateContext::PureOnly).0)
                    .unwrap_or_else(|| self.push_op(PatchOp::Const(0.0)));
                (self.push_op(PatchOp::Tanh(src)), DimType::Signal)
            }
            "clip" => {
                let src = args
                    .first()
                    .map(|a| self.lower_expr(&a.value, StateContext::PureOnly).0)
                    .unwrap_or_else(|| self.push_op(PatchOp::Const(0.0)));
                let min = args
                    .get(1)
                    .map(|a| self.eval_const_param(&a.value).0 as f32)
                    .unwrap_or(-1.0);
                let max = args
                    .get(2)
                    .map(|a| self.eval_const_param(&a.value).0 as f32)
                    .unwrap_or(1.0);
                (
                    self.push_op(PatchOp::Clip { src, min, max }),
                    DimType::Signal,
                )
            }
            "clamp" => {
                let (src, sdim) = self.lower_arg_by_pos_or_name(args, 0, "src", 0.0, DimType::Signal);
                let (min, _) = self.lower_arg_by_pos_or_name(args, 1, "min", -1.0, sdim);
                let (max, _) = self.lower_arg_by_pos_or_name(args, 2, "max", 1.0, sdim);
                (self.push_op(PatchOp::Clamp { src, min, max }), sdim)
            }
            "abs" => {
                let (src, dim) = self.lower_arg_by_pos_or_name(args, 0, "x", 0.0, DimType::Signal);
                (self.push_op(PatchOp::Abs(src)), dim)
            }
            "recip" => {
                let (src, dim) = self.lower_arg_by_pos_or_name(args, 0, "x", 1.0, DimType::Scalar);
                let out_dim = match dim {
                    DimType::Hz => DimType::Seconds,
                    DimType::Seconds => DimType::Hz,
                    other => other,
                };
                (self.push_op(PatchOp::Recip(src)), out_dim)
            }
            "exp2" => {
                let (src, _) = self.lower_arg_by_pos_or_name(args, 0, "x", 0.0, DimType::Scalar);
                (self.push_op(PatchOp::Exp2(src)), DimType::Signal)
            }
            "log2" => {
                let (src, _) = self.lower_arg_by_pos_or_name(args, 0, "x", 1.0, DimType::Scalar);
                (self.push_op(PatchOp::Log2(src)), DimType::Signal)
            }
            "sqrt" => {
                let (src, _) = self.lower_arg_by_pos_or_name(args, 0, "x", 1.0, DimType::Scalar);
                (self.push_op(PatchOp::Sqrt(src)), DimType::Signal)
            }
            "sin" => {
                let (x, _) = self.lower_arg_by_pos_or_name(args, 0, "x", 0.0, DimType::Signal);
                let inv_tau = self.push_op(PatchOp::Const(1.0 / std::f32::consts::TAU));
                let phase = self.push_op(PatchOp::Mul(x, inv_tau));
                let zero = self.push_op(PatchOp::Const(0.0));
                let duty = self.push_op(PatchOp::Const(0.5));
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::Osc {
                        state_slot,
                        waveform: 0,
                        freq: zero,
                        duty,
                        fm: zero,
                        phase,
                    }),
                    DimType::Signal,
                )
            }
            "cos" => {
                let (x, _) = self.lower_arg_by_pos_or_name(args, 0, "x", 0.0, DimType::Signal);
                let inv_tau = self.push_op(PatchOp::Const(1.0 / std::f32::consts::TAU));
                let scaled = self.push_op(PatchOp::Mul(x, inv_tau));
                let quarter = self.push_op(PatchOp::Const(0.25));
                let phase = self.push_op(PatchOp::Add(scaled, quarter));
                let zero = self.push_op(PatchOp::Const(0.0));
                let duty = self.push_op(PatchOp::Const(0.5));
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::Osc {
                        state_slot,
                        waveform: 0,
                        freq: zero,
                        duty,
                        fm: zero,
                        phase,
                    }),
                    DimType::Signal,
                )
            }
            "lfo.sync" => {
                let (rate_beats, _) = if self.find_arg_by_pos_or_name(args, 0, "rate_beats").is_some()
                {
                    self.lower_arg_by_pos_or_name(args, 0, "rate_beats", 1.0, DimType::Scalar)
                } else {
                    self.lower_arg_by_pos_or_name(args, 0, "rate", 1.0, DimType::Scalar)
                };
                let wf_expr = self
                    .find_arg_by_pos_or_name(args, 1, "wave")
                    .or_else(|| self.find_arg_by_pos_or_name(args, 1, "waveform"));
                let waveform = wf_expr
                    .map(|e| self.parse_waveform_code(e))
                    .unwrap_or(0);
                let (phase_off, _) =
                    self.lower_arg_by_pos_or_name(args, 2, "phase", 0.0, DimType::Scalar);
                let beats = self.push_op(PatchOp::SongBeats);
                let prod = self.push_op(PatchOp::Mul(beats, rate_beats));
                let total_phase = self.push_op(PatchOp::Add(prod, phase_off));
                let zero = self.push_op(PatchOp::Const(0.0));
                let duty = self.push_op(PatchOp::Const(0.5));
                if waveform == 3 {
                    // Exact stateless bipolar triangle (`0 -> +1 -> 0 -> -1 -> 0`) from phase-shifted saw
                    // so `freq = 0Hz` does not zero out the leaky-integrator bandlimited triangle.
                    let quarter = self.push_op(PatchOp::Const(0.25));
                    let tri_phase = self.push_op(PatchOp::Add(total_phase, quarter));
                    let state_slot = self.alloc_state(1);
                    let saw = self.push_op(PatchOp::Osc {
                        state_slot,
                        waveform: 1,
                        freq: zero,
                        duty,
                        fm: zero,
                        phase: tri_phase,
                    });
                    let abs_saw = self.push_op(PatchOp::Abs(saw));
                    let two = self.push_op(PatchOp::Const(2.0));
                    let two_abs = self.push_op(PatchOp::Mul(two, abs_saw));
                    let one = self.push_op(PatchOp::Const(1.0));
                    (self.push_op(PatchOp::Sub(one, two_abs)), DimType::Signal)
                } else {
                    let state_slot = self.alloc_state(1);
                    (
                        self.push_op(PatchOp::Osc {
                            state_slot,
                            waveform,
                            freq: zero,
                            duty,
                            fm: zero,
                            phase: total_phase,
                        }),
                        DimType::Signal,
                    )
                }
            }
            "stereo" => {
                self.error(
                    "E0212",
                    span,
                    "`stereo(...)` is only valid as the top-level expression of `out stereo(left, right)` (using `stereo(...)` inside a subexpression or `node`/`let` binding would silently drop the right channel; apply scaling or processing to each channel separately inside `out stereo(l_expr, r_expr)`)",
                );
                let src = args
                    .first()
                    .map(|a| self.lower_expr(&a.value, ctx).0)
                    .unwrap_or_else(|| self.push_op(PatchOp::Const(0.0)));
                (src, DimType::Stereo)
            }
            "osc" => {
                let wf_expr = self.find_arg_by_pos_or_name(args, 0, "waveform");
                let waveform = wf_expr
                    .map(|e| self.parse_waveform_code(e))
                    .unwrap_or(0);
                let (freq, fdim) = self.lower_arg_by_pos_or_name(args, 1, "freq", 440.0, DimType::Hz);
                if !fdim.is_compatible_with(DimType::Hz) && fdim != DimType::Bpm {
                    self.error(
                        "E0201",
                        span,
                        format!("`osc` frequency expects `Hz`, found `{fdim}`"),
                    );
                }
                let (duty, _) = self.lower_arg_by_pos_or_name(args, 2, "duty", 0.5, DimType::Ratio);
                let (fm, _) = self.lower_arg_by_pos_or_name(args, 3, "fm", 0.0, DimType::Signal);
                let (phase, _) = self.lower_arg_by_pos_or_name(args, 4, "phase", 0.0, DimType::Signal);
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::Osc {
                        state_slot,
                        waveform,
                        freq,
                        duty,
                        fm,
                        phase,
                    }),
                    DimType::Signal,
                )
            }
            "osc.sine" | "osc.saw" => {
                let (freq, fdim) = self.lower_arg_by_pos_or_name(args, 0, "freq", 440.0, DimType::Hz);
                if !fdim.is_compatible_with(DimType::Hz) && fdim != DimType::Bpm {
                    self.error(
                        "E0201",
                        span,
                        format!("`{path}` frequency expects `Hz`, found `{fdim}`"),
                    );
                }
                let state_slot = self.alloc_state(1);
                let op = match path {
                    "osc.sine" => PatchOp::OscSine { state_slot, freq },
                    _ => PatchOp::OscSaw { state_slot, freq },
                };
                (self.push_op(op), DimType::Signal)
            }
            "osc.triangle" | "osc.tri" => {
                let (freq, fdim) = self.lower_arg_by_pos_or_name(args, 0, "freq", 440.0, DimType::Hz);
                if !fdim.is_compatible_with(DimType::Hz) && fdim != DimType::Bpm {
                    self.error(
                        "E0201",
                        span,
                        format!("`{path}` frequency expects `Hz`, found `{fdim}`"),
                    );
                }
                let duty = self.push_op(PatchOp::Const(0.5));
                let fm = self.push_op(PatchOp::Const(0.0));
                let phase = self.push_op(PatchOp::Const(0.0));
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::Osc {
                        state_slot,
                        waveform: 3,
                        freq,
                        duty,
                        fm,
                        phase,
                    }),
                    DimType::Signal,
                )
            }
            "osc.square" => {
                let (freq, fdim) = self.lower_arg_by_pos_or_name(args, 0, "freq", 440.0, DimType::Hz);
                if !fdim.is_compatible_with(DimType::Hz) && fdim != DimType::Bpm {
                    self.error(
                        "E0201",
                        span,
                        format!("`osc.square` frequency expects `Hz`, found `{fdim}`"),
                    );
                }
                let (duty, _) = self.lower_arg_by_pos_or_name(args, 1, "duty", 0.5, DimType::Ratio);
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::OscSquare {
                        state_slot,
                        freq,
                        duty,
                    }),
                    DimType::Signal,
                )
            }
            "wavetable" => {
                let frames = self
                    .find_arg_by_pos_or_name(args, 0, "frames")
                    .map(|e| self.extract_wavetable_frames(e))
                    .unwrap_or_else(|| vec![vec![0.0, 1.0, 0.0, -1.0]]);
                let table_idx = self.wavetables.len() as u16;
                self.wavetables.push(frames);
                let (freq, _) = if let Some(fe) = self.find_arg_by_pos_or_name(args, 1, "freq") {
                    self.lower_expr(fe, StateContext::PureOnly)
                } else {
                    (self.push_op(PatchOp::NoteFreq), DimType::Hz)
                };
                let (position, _) =
                    self.lower_arg_by_pos_or_name(args, 2, "position", 0.0, DimType::Ratio);
                let warp_mode = self
                    .find_arg_by_pos_or_name(args, 3, "warp_mode")
                    .map(|e| self.parse_warp_mode_code(e))
                    .unwrap_or(0);
                let (warp, _) = self.lower_arg_by_pos_or_name(args, 4, "warp", 0.0, DimType::Ratio);
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::Wavetable {
                        state_slot,
                        table_idx,
                        freq,
                        position,
                        warp_mode,
                        warp,
                    }),
                    DimType::Signal,
                )
            }
            "shape" => {
                let (src, _) = self.lower_arg_by_pos_or_name(args, 0, "src", 0.0, DimType::Signal);
                let points = self
                    .find_arg_by_pos_or_name(args, 1, "points")
                    .map(|e| self.extract_shape_points(e))
                    .unwrap_or_else(|| vec![[-1.0, -1.0], [1.0, 1.0]]);
                let table_idx = self.shape_tables.len() as u16;
                self.shape_tables.push(points);
                let adaa = if let Some(q) = self.find_named_arg(args, "quality") {
                    !self
                        .eval_string_arg(q)
                        .is_some_and(|s| s.eq_ignore_ascii_case("raw"))
                } else if let Some(a) = self.find_arg_by_pos_or_name(args, 2, "adaa") {
                    self.eval_const_param(a).0 != 0.0
                } else {
                    true
                };
                let state_slot = self.alloc_state(2);
                (
                    self.push_op(PatchOp::Shape {
                        state_slot,
                        table_idx,
                        src,
                        adaa,
                    }),
                    DimType::Signal,
                )
            }
            "bow_junction" => {
                let (v_h, _) = self.lower_arg_by_pos_or_name(args, 0, "v_h", 0.0, DimType::Signal);
                let (v_bow, _) = self.lower_arg_by_pos_or_name(args, 1, "v_bow", 0.2, DimType::Signal);
                let (force, _) = self.lower_arg_by_pos_or_name(args, 2, "force", 0.5, DimType::Signal);
                let (v_hr, _) = self.lower_arg_by_pos_or_name(args, 3, "v_hr", 0.0, DimType::Signal);
                let (z_eff, _) = self.lower_arg_by_pos_or_name(args, 4, "z_eff", 1.0, DimType::Scalar);
                let (mu_s, _) = self.const_arg_by_pos_or_name(args, 5, "mu_s", 0.8, DimType::Scalar);
                let (mu_d, _) = self.const_arg_by_pos_or_name(args, 6, "mu_d", 0.35, DimType::Scalar);
                let (v0, _) = self.const_arg_by_pos_or_name(args, 7, "v0", 0.02, DimType::Scalar);
                let (noise, _) = self.const_arg_by_pos_or_name(args, 8, "noise", 0.02, DimType::Scalar);
                let state_slot = self.alloc_state(4);
                (
                    self.push_op(PatchOp::BowJunction {
                        state_slot,
                        v_h,
                        v_bow,
                        force,
                        v_hr,
                        z_eff,
                        mu_s: mu_s as f32,
                        mu_d: mu_d as f32,
                        v0: v0 as f32,
                        noise: noise as f32,
                    }),
                    DimType::Signal,
                )
            }
            "resonator" => {
                let (input, _) = self.lower_arg_by_pos_or_name(args, 0, "input", 0.0, DimType::Signal);
                let (freq_hz, _) = self.lower_arg_by_pos_or_name(args, 1, "freq", 440.0, DimType::Hz);
                let (decay_s, _) =
                    self.lower_arg_by_pos_or_name(args, 2, "decay", 0.5, DimType::Seconds);
                let state_slot = self.alloc_state(2);
                (
                    self.push_op(PatchOp::Resonator {
                        state_slot,
                        input,
                        freq_hz,
                        decay_s,
                    }),
                    DimType::Signal,
                )
            }
            "delay.read" => {
                let (delay_s, _) =
                    self.lower_arg_by_pos_or_name(args, 0, "delay_s", 0.01, DimType::Seconds);
                let (max_s, _) =
                    self.const_arg_by_pos_or_name(args, 1, "max_s", 0.1, DimType::Seconds);
                let interp = self
                    .find_arg_by_pos_or_name(args, 2, "interp")
                    .map(|e| self.parse_delay_interp_code(e))
                    .unwrap_or(0);
                let delay_slot = self.alloc_delay();
                (
                    self.push_op(PatchOp::DelayRead {
                        delay_slot,
                        delay_s,
                        max_s: max_s as f32,
                        interp,
                    }),
                    DimType::Signal,
                )
            }
            "delay.write" => {
                let (delay_slot, read_op_idx) = self
                    .find_arg_by_pos_or_name(args, 0, "delay")
                    .and_then(|e| {
                        if let ExprKind::Ident(name) = &e.kind {
                            self.node_delay_refs.get(name).copied()
                        } else {
                            None
                        }
                    })
                    .unwrap_or((0, 0));
                let (input, _) = self.lower_arg_by_pos_or_name(args, 1, "input", 0.0, DimType::Signal);
                let (feedback, _) =
                    self.lower_arg_by_pos_or_name(args, 2, "feedback", 1.0, DimType::Ratio);
                let (damping, _) =
                    self.lower_arg_by_pos_or_name(args, 3, "damping", 0.0, DimType::Ratio);
                let write_idx = self.push_op(PatchOp::DelayWrite {
                    delay_slot,
                    input,
                    feedback,
                    damping,
                });
                self.feedback_edges.push((write_idx, read_op_idx));
                (write_idx, DimType::Signal)
            }
            "noise.white" => {
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::NoiseWhite { state_slot }),
                    DimType::Signal,
                )
            }
            "filter.svf_lp" | "filter.svf_hp" | "filter.svf_bp" | "filter.notch" => {
                let (input, _) = self.lower_arg_by_pos_or_name(args, 0, "input", 0.0, DimType::Signal);
                let (cutoff_hz, cdim) =
                    self.lower_arg_by_pos_or_name(args, 1, "cutoff", 1000.0, DimType::Hz);
                if !cdim.is_compatible_with(DimType::Hz) {
                    self.error(
                        "E0201",
                        span,
                        format!("`{path}` cutoff expects `Hz`, found `{cdim}`"),
                    );
                }
                let (q, _) = self.lower_arg_by_pos_or_name(args, 2, "q", 0.707, DimType::Scalar);
                let state_slot = self.alloc_state(2);
                let op = match path {
                    "filter.svf_lp" => PatchOp::FilterSvfLp {
                        state_slot,
                        input,
                        cutoff_hz,
                        q,
                    },
                    "filter.svf_hp" => PatchOp::FilterSvfHp {
                        state_slot,
                        input,
                        cutoff_hz,
                        q,
                    },
                    "filter.svf_bp" => PatchOp::FilterSvfBp {
                        state_slot,
                        input,
                        cutoff_hz,
                        q,
                    },
                    _ => PatchOp::FilterNotch {
                        state_slot,
                        input,
                        cutoff_hz,
                        q,
                    },
                };
                (self.push_op(op), DimType::Signal)
            }
            "filter.one_pole_lp" => {
                let (input, _) = self.lower_arg_by_pos_or_name(args, 0, "input", 0.0, DimType::Signal);
                let (cutoff_hz, cdim) =
                    self.lower_arg_by_pos_or_name(args, 1, "cutoff", 1000.0, DimType::Hz);
                if !cdim.is_compatible_with(DimType::Hz) {
                    self.error(
                        "E0201",
                        span,
                        format!("`filter.one_pole_lp` cutoff expects `Hz`, found `{cdim}`"),
                    );
                }
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::OnePoleLp {
                        state_slot,
                        input,
                        cutoff_hz,
                    }),
                    DimType::Signal,
                )
            }
            "filter.one_pole_hp" => {
                let (input, _) = self.lower_arg_by_pos_or_name(args, 0, "input", 0.0, DimType::Signal);
                let (cutoff_hz, cdim) =
                    self.lower_arg_by_pos_or_name(args, 1, "cutoff", 30.0, DimType::Hz);
                if !cdim.is_compatible_with(DimType::Hz) {
                    self.error(
                        "E0201",
                        span,
                        format!("`filter.one_pole_hp` cutoff expects `Hz`, found `{cdim}`"),
                    );
                }
                let state_slot = self.alloc_state(2);
                (
                    self.push_op(PatchOp::OnePoleHp {
                        state_slot,
                        input,
                        cutoff_hz,
                    }),
                    DimType::Signal,
                )
            }
            "filter.allpass1" => {
                let (input, _) = self.lower_arg_by_pos_or_name(args, 0, "input", 0.0, DimType::Signal);
                let (freq_hz, cdim) =
                    self.lower_arg_by_pos_or_name(args, 1, "freq", 1000.0, DimType::Hz);
                if !cdim.is_compatible_with(DimType::Hz) {
                    self.error(
                        "E0201",
                        span,
                        format!("`filter.allpass1` freq expects `Hz`, found `{cdim}`"),
                    );
                }
                let state_slot = self.alloc_state(2);
                (
                    self.push_op(PatchOp::Allpass1 {
                        state_slot,
                        input,
                        freq_hz,
                    }),
                    DimType::Signal,
                )
            }
            "env.adsr" => {
                let (attack_s, adim) =
                    self.const_arg_by_pos_or_name(args, 0, "attack", 0.01, DimType::Seconds);
                let (decay_s, ddim) =
                    self.const_arg_by_pos_or_name(args, 1, "decay", 0.15, DimType::Seconds);
                let (sustain, sdim) =
                    self.const_arg_by_pos_or_name(args, 2, "sustain", 0.7, DimType::Ratio);
                let (release_s, rdim) =
                    self.const_arg_by_pos_or_name(args, 3, "release", 0.2, DimType::Seconds);
                let (one_shot, shot_dim) =
                    self.const_arg_by_pos_or_name(args, 4, "one_shot", 0.0, DimType::Bool);
                for (lbl, actual, expected) in [
                    ("one_shot", shot_dim, DimType::Bool),
                    ("attack", adim, DimType::Seconds),
                    ("decay", ddim, DimType::Seconds),
                    ("sustain", sdim, DimType::Ratio),
                    ("release", rdim, DimType::Seconds),
                ] {
                    if !actual.is_compatible_with(expected) {
                        self.error(
                            "E0201",
                            span,
                            format!("`env.adsr` {lbl} expects `{expected}`, found `{actual}`"),
                        );
                    }
                }
                let state_slot = self.alloc_state(4);
                (
                    self.push_op(PatchOp::EnvAdsr {
                        state_slot,
                        attack_s: attack_s as f32,
                        decay_s: decay_s as f32,
                        sustain: sustain as f32,
                        release_s: release_s as f32,
                        one_shot: one_shot != 0.0,
                    }),
                    DimType::Signal,
                )
            }
            "env.mseg" => {
                let attack = self
                    .find_arg_by_pos_or_name(args, 0, "attack")
                    .map(|e| self.extract_mseg_segments(e))
                    .unwrap_or_default();
                let release = self
                    .find_arg_by_pos_or_name(args, 1, "release")
                    .map(|e| self.extract_mseg_segments(e))
                    .unwrap_or_default();
                let (sustain, _) =
                    self.const_arg_by_pos_or_name(args, 2, "sustain", 0.7, DimType::Ratio);
                let (one_shot, _) =
                    self.const_arg_by_pos_or_name(args, 3, "one_shot", 0.0, DimType::Bool);
                let state_slot = self.alloc_state(4);
                (
                    self.push_op(PatchOp::Mseg {
                        state_slot,
                        attack,
                        release,
                        sustain: sustain as f32,
                        one_shot: one_shot != 0.0,
                    }),
                    DimType::Signal,
                )
            }
            "slew" => {
                let (input, _) = self.lower_arg_by_pos_or_name(args, 0, "input", 0.0, DimType::Signal);
                let (rise_s, _) =
                    self.lower_arg_by_pos_or_name(args, 1, "rise", 0.01, DimType::Seconds);
                let (fall_s, _) =
                    self.lower_arg_by_pos_or_name(args, 2, "fall", 0.01, DimType::Seconds);
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::Slew {
                        state_slot,
                        input,
                        rise_s,
                        fall_s,
                    }),
                    DimType::Signal,
                )
            }
            "hold" => {
                let (input, _) = self.lower_arg_by_pos_or_name(args, 0, "input", 0.0, DimType::Signal);
                let (rate_hz, _) =
                    self.lower_arg_by_pos_or_name(args, 1, "rate_hz", 10.0, DimType::Hz);
                let state_slot = self.alloc_state(2);
                (
                    self.push_op(PatchOp::Hold {
                        state_slot,
                        input,
                        rate_hz,
                    }),
                    DimType::Signal,
                )
            }
            "zone_reader" => {
                if let Some(ze) = self.find_arg_by_pos_or_name(args, 0, "zones") {
                    let zones = self.extract_sample_zones(ze);
                    self.sample_zones.extend(zones);
                }
                let (ch, _) =
                    self.const_arg_by_pos_or_name(args, 1, "channel", 0.0, DimType::Scalar);
                let (speed, _) =
                    self.lower_arg_by_pos_or_name(args, 2, "speed", 1.0, DimType::Scalar);
                let state_slot = self.alloc_state(4);
                (
                    self.push_op(PatchOp::ZoneReader {
                        state_slot,
                        channel: ch.round().clamp(0.0, 255.0) as u8,
                        speed,
                    }),
                    DimType::Signal,
                )
            }
            "waveguide.string" => {
                let (excite, _) =
                    self.lower_arg_by_pos_or_name(args, 0, "excite", 0.0, DimType::Signal);
                let (freq_hz, fdim) =
                    self.lower_arg_by_pos_or_name(args, 1, "freq", 220.0, DimType::Hz);
                if !fdim.is_compatible_with(DimType::Hz) {
                    self.error(
                        "E0201",
                        span,
                        format!("`waveguide.string` frequency expects `Hz`, found `{fdim}`"),
                    );
                }
                let (feedback, _) =
                    self.lower_arg_by_pos_or_name(args, 2, "feedback", 0.992, DimType::Ratio);
                let (damping, _) =
                    self.lower_arg_by_pos_or_name(args, 3, "damping", 0.3, DimType::Ratio);
                let delay_slot = self.alloc_delay();
                (
                    self.push_op(PatchOp::WaveguideString {
                        delay_slot,
                        excite,
                        freq_hz,
                        feedback,
                        damping,
                    }),
                    DimType::Signal,
                )
            }
            _ => {
                for a in args {
                    self.lower_expr(&a.value, StateContext::PureOnly);
                }
                (self.push_op(PatchOp::Const(0.0)), DimType::Signal)
            }
        }
    }

    fn find_named_arg<'b>(&self, args: &'b [CallArg], name: &str) -> Option<&'b Expr> {
        args.iter()
            .find(|a| a.name.as_ref().is_some_and(|n| n.name == name))
            .map(|a| &a.value)
    }

    fn find_arg_by_pos_or_name<'b>(
        &self,
        args: &'b [CallArg],
        pos: usize,
        name: &str,
    ) -> Option<&'b Expr> {
        if let Some(e) = self.find_named_arg(args, name) {
            return Some(e);
        }
        let positional: Vec<&CallArg> = args.iter().filter(|a| a.name.is_none()).collect();
        positional.get(pos).map(|a| &a.value)
    }

    fn lower_arg_by_pos_or_name(
        &mut self,
        args: &[CallArg],
        pos: usize,
        name: &str,
        default_val: f32,
        default_dim: DimType,
    ) -> (u16, DimType) {
        if let Some(named) = args
            .iter()
            .find(|a| a.name.as_ref().is_some_and(|n| n.name == name))
        {
            return self.lower_expr(&named.value, StateContext::PureOnly);
        }
        let positional: Vec<&CallArg> = args.iter().filter(|a| a.name.is_none()).collect();
        if let Some(a) = positional.get(pos) {
            return self.lower_expr(&a.value, StateContext::PureOnly);
        }
        (self.push_op(PatchOp::Const(default_val)), default_dim)
    }

    fn const_arg_by_pos_or_name(
        &mut self,
        args: &[CallArg],
        pos: usize,
        name: &str,
        default_val: f64,
        default_dim: DimType,
    ) -> (f64, DimType) {
        if let Some(named) = args
            .iter()
            .find(|a| a.name.as_ref().is_some_and(|n| n.name == name))
        {
            return self.eval_const_param(&named.value);
        }
        let positional: Vec<&CallArg> = args.iter().filter(|a| a.name.is_none()).collect();
        if let Some(a) = positional.get(pos) {
            return self.eval_const_param(&a.value);
        }
        (default_val, default_dim)
    }

    fn parse_waveform_code(&mut self, expr: &Expr) -> u8 {
        if let Some(s) = self.eval_string_arg(expr) {
            match s.to_ascii_lowercase().as_str() {
                "sine" | "sin" => 0,
                "saw" | "sawtooth" => 1,
                "square" | "sq" | "pulse" => 2,
                "triangle" | "tri" => 3,
                "noise" | "white" => 4,
                _ => 0,
            }
        } else {
            self.eval_const_param(expr).0.round().clamp(0.0, 4.0) as u8
        }
    }

    fn parse_warp_mode_code(&mut self, expr: &Expr) -> u8 {
        if let Some(s) = self.eval_string_arg(expr) {
            match s.to_ascii_lowercase().as_str() {
                "none" => 0,
                "bend" => 1,
                "asym" | "asymmetric" => 2,
                "sync" => 3,
                "mirror" => 4,
                _ => 0,
            }
        } else {
            self.eval_const_param(expr).0.round().clamp(0.0, 4.0) as u8
        }
    }

    fn parse_delay_interp_code(&mut self, expr: &Expr) -> u8 {
        if let Some(s) = self.eval_string_arg(expr) {
            match s.to_ascii_lowercase().as_str() {
                "linear" => 0,
                "cubic" => 1,
                "allpass" | "thiran" => 2,
                _ => 0,
            }
        } else {
            self.eval_const_param(expr).0.round().clamp(0.0, 2.0) as u8
        }
    }

    fn extract_shape_points(&mut self, expr: &Expr) -> Vec<[f32; 2]> {
        if let Some(name) = expr_dotted_name(expr) {
            if let Some(tbl) = self.extern_data.shape_tables.get(&name) {
                return tbl.clone();
            }
        }
        if let ExprKind::List(items) = &expr.kind {
            let mut pts = Vec::with_capacity(items.len());
            for it in items {
                if let ExprKind::List(pair) = &it.kind {
                    if pair.len() >= 2 {
                        let x = self.eval_const_param(&pair[0]).0 as f32;
                        let y = self.eval_const_param(&pair[1]).0 as f32;
                        pts.push([x, y]);
                    }
                }
            }
            if !pts.is_empty() {
                return pts;
            }
        }
        vec![[-1.0, -1.0], [1.0, 1.0]]
    }

    fn extract_wavetable_frames(&mut self, expr: &Expr) -> Vec<Vec<f32>> {
        if let Some(name) = expr_dotted_name(expr) {
            if let Some(tbl) = self.extern_data.wavetables.get(&name) {
                return tbl.clone();
            }
        }
        if let ExprKind::List(frames) = &expr.kind {
            let mut out = Vec::with_capacity(frames.len());
            for fr in frames {
                if let ExprKind::List(samples) = &fr.kind {
                    let s: Vec<f32> = samples
                        .iter()
                        .map(|v| self.eval_const_param(v).0 as f32)
                        .collect();
                    if !s.is_empty() {
                        out.push(s);
                    }
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
        vec![vec![0.0, 1.0, 0.0, -1.0]]
    }

    fn extract_mseg_segments(&mut self, expr: &Expr) -> Vec<(f32, f32, f32)> {
        let mut segs = Vec::new();
        if let ExprKind::List(items) = &expr.kind {
            for it in items {
                if let ExprKind::List(tup) = &it.kind {
                    if tup.len() >= 2 {
                        let time_s = self.eval_const_param(&tup[0]).0 as f32;
                        let level = self.eval_const_param(&tup[1]).0 as f32;
                        let curve = tup
                            .get(2)
                            .map(|c| {
                                if let Some(s) = self.eval_string_arg(c) {
                                    match s.to_ascii_lowercase().as_str() {
                                        "smooth" => 1.0,
                                        "exp" | "exponential" => 2.0,
                                        _ => 0.0,
                                    }
                                } else {
                                    self.eval_const_param(c).0 as f32
                                }
                            })
                            .unwrap_or(0.0);
                        segs.push((time_s, level, curve));
                    }
                }
            }
        }
        segs
    }

    fn extract_sample_zones(&mut self, expr: &Expr) -> Vec<SampleZoneSpec> {
        if let Some(name) = expr_dotted_name(expr) {
            if let Some(zones) = self.extern_data.sample_zones.get(&name) {
                return zones.clone();
            }
        }
        let mut out = Vec::new();
        if let ExprKind::List(items) = &expr.kind {
            for it in items {
                if let ExprKind::Record(entries) = &it.kind {
                    let mut z = SampleZoneSpec::default();
                    for entry in entries {
                        if let RecordEntry::Field { key, value, .. } = entry {
                            match key.as_str() {
                                "path" => {
                                    if let Some(s) = self.eval_string_arg(value) {
                                        z.path = s;
                                    }
                                }
                                "gain_db" | "gain" => {
                                    z.gain_db = self.eval_const_param(value).0 as f32;
                                }
                                "root_midi" | "root" => {
                                    z.root_midi = self.eval_const_param(value).0;
                                }
                                "lokey" => {
                                    z.lokey = self.eval_const_param(value).0.clamp(0.0, 127.0) as u8;
                                }
                                "hikey" => {
                                    z.hikey = self.eval_const_param(value).0.clamp(0.0, 127.0) as u8;
                                }
                                "lovel" => {
                                    z.lovel = self.eval_const_param(value).0.clamp(0.0, 127.0) as u8;
                                }
                                "hivel" => {
                                    z.hivel = self.eval_const_param(value).0.clamp(0.0, 127.0) as u8;
                                }
                                "offset_s" | "offset_seconds" | "offset" => {
                                    z.offset_s = self.eval_const_param(value).0;
                                }
                                "end_s" | "end_seconds" | "end" => {
                                    z.end_s = Some(self.eval_const_param(value).0);
                                }
                                "one_shot" => {
                                    z.one_shot = self.eval_const_param(value).0 != 0.0;
                                }
                                "reverse" => {
                                    z.reverse = self.eval_const_param(value).0 != 0.0;
                                }
                                "choke_group" => {
                                    z.choke_group =
                                        Some(self.eval_const_param(value).0.clamp(0.0, 16.0) as u8);
                                }
                                "stretch" => {
                                    z.stretch = self.eval_const_param(value).0.max(0.01);
                                }
                                "warp" => {
                                    if let Some(s) = self.eval_string_arg(value) {
                                        z.warp = match s.to_ascii_lowercase().as_str() {
                                            "beats" | "wsola" | "beats_wsola" => {
                                                WarpMode::BeatsWsola
                                            }
                                            "spectral" => WarpMode::Spectral,
                                            _ => WarpMode::None,
                                        };
                                    }
                                }
                                "song_seconds" => {
                                    z.song_seconds = Some(self.eval_const_param(value).0);
                                }
                                _ => {}
                            }
                        }
                    }
                    if !z.path.is_empty() {
                        out.push(z);
                    }
                }
            }
        }
        out
    }
}

pub fn expr_dotted_name(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Ident(s) => Some(s.clone()),
        ExprKind::Field { base, field } => {
            let mut prefix = expr_dotted_name(base)?;
            prefix.push('.');
            prefix.push_str(&field.name);
            Some(prefix)
        }
        _ => None,
    }
}

fn is_strict_stateful_op(path: &str) -> bool {
    path == "osc"
        || path.starts_with("osc.")
        || path.starts_with("noise.")
        || path.starts_with("filter.")
        || path.starts_with("waveguide.")
        || path == "delay.read"
        || matches!(
            path,
            "wavetable" | "shape" | "bow_junction" | "resonator" | "slew" | "hold" | "zone_reader"
        )
}

fn is_env_op(path: &str) -> bool {
    path.starts_with("env.")
}
