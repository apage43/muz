//! Lexical `node` enforcement and SSA/DAG lowering of `.mz` `patch` declarations
//! into `muz_types::PatchProgram` + `muz_types::DeviceSpec`.

use crate::types::{
    DimType, check_add_sub, check_div, check_mul, normalize_unit_value,
};
use muz_syntax::*;
use muz_types::{
    ByteSpan, DeviceCategory, DeviceSpec, Diagnostic, DiagnosticSeverity, ParamIdx, ParamScale,
    ParamSpec, PatchOp, PatchProgram,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug)]
pub struct CompiledPatch {
    pub program: PatchProgram,
    pub device_spec: DeviceSpec,
}

/// Checks lexical `node` state identity, dimensional units, and lowers `PatchDecl` to `PatchProgram`.
pub fn compile_patch(
    file: &str,
    patch: &PatchDecl,
    asset_names: &BTreeSet<String>,
    global_consts: &BTreeMap<String, (f64, DimType)>,
    diagnostics: &mut Vec<Diagnostic>,
) -> CompiledPatch {
    let mut lowerer = PatchLowerer {
        file,
        asset_names,
        global_consts,
        diagnostics,
        ops: Vec::new(),
        state_f32_slots: 0,
        delay_line_slots: 0,
        env: BTreeMap::new(),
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
                let (idx, dim) = lowerer.lower_expr(&ns.value, StateContext::NodeRhs);
                lowerer.env.insert(ns.name.name.clone(), (idx, dim));
            }
            Stmt::Let(ld) => {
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
        ..PatchProgram::default()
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum StateContext {
    /// Direct RHS of `node <id> = ...`: all stateful ops permitted at top of RHS.
    NodeRhs,
    /// Inside `out ...`: `env.adsr(...)` permitted inline; other stateful ops require `node`.
    OutExpr,
    /// Anywhere else (`let`, nested call arguments): stateful ops forbidden.
    PureOnly,
}

struct PatchLowerer<'a> {
    file: &'a str,
    asset_names: &'a BTreeSet<String>,
    global_consts: &'a BTreeMap<String, (f64, DimType)>,
    diagnostics: &'a mut Vec<Diagnostic>,
    ops: Vec<PatchOp>,
    state_f32_slots: u16,
    delay_line_slots: u16,
    env: BTreeMap<String, (u16, DimType)>,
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
            ExprKind::Ident(id) => self
                .global_consts
                .get(id)
                .copied()
                .unwrap_or((0.0, DimType::Any)),
            _ => (0.0, DimType::Any),
        }
    }

    fn lower_out_expr(&mut self, expr: &Expr) -> (u16, u16) {
        if let ExprKind::Call { callee, args } = &expr.kind {
            if let Some(path) = expr_dotted_name(callee) {
                if path == "stereo" {
                    if args.len() == 1 {
                        let (m, _) = self.lower_expr(&args[0].value, StateContext::OutExpr);
                        return (m, m);
                    } else if args.len() >= 2 {
                        let (l, _) = self.lower_expr(&args[0].value, StateContext::OutExpr);
                        let (r, _) = self.lower_expr(&args[1].value, StateContext::OutExpr);
                        return (l, r);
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
                    if root == "note" {
                        return match field.name.as_str() {
                            "freq" => (self.push_op(PatchOp::NoteFreq), DimType::Hz),
                            "vel" | "velocity" => {
                                (self.push_op(PatchOp::NoteVelocity), DimType::Ratio)
                            }
                            "gate" => (self.push_op(PatchOp::NoteGate), DimType::Signal),
                            other => {
                                self.error(
                                    "E0203",
                                    field.span,
                                    format!("unknown `note` field `{other}`; expected freq, vel, or gate"),
                                );
                                (self.push_op(PatchOp::Const(0.0)), DimType::Any)
                            }
                        };
                    }
                }
                self.lower_expr(base, StateContext::PureOnly)
            }
            ExprKind::Unary { op, expr: inner } => match op {
                UnaryOp::Pos => self.lower_expr(inner, ctx),
                UnaryOp::Neg => {
                    let (v, dim) = self.lower_expr(inner, StateContext::PureOnly);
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
                // Inside `out ...`, allow `env.adsr(...)` on either branch of `*`/`+`/`-`
                let sub_ctx = if ctx == StateContext::OutExpr {
                    StateContext::OutExpr
                } else {
                    StateContext::PureOnly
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
                        if !dim.is_compatible_with(DimType::Semitones) {
                            self.error(
                                "E0201",
                                a.value.span,
                                format!("`detune(...)` expects Semitones/cents (`c` or `st`), found `{dim}`"),
                            );
                        }
                        // `eval_const_param` normalizes cents to semitones, so multiply by 100 for cents.
                        (val * 100.0) as f32
                    })
                    .unwrap_or(0.0);
                (self.push_op(PatchOp::DetuneRatio { cents }), DimType::Scalar)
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
            "stereo" => {
                let src = args
                    .first()
                    .map(|a| self.lower_expr(&a.value, ctx).0)
                    .unwrap_or_else(|| self.push_op(PatchOp::Const(0.0)));
                (src, DimType::Stereo)
            }
            "osc.sine" | "osc.saw" | "osc.triangle" | "osc.tri" => {
                let (freq, fdim) = self.lower_arg_by_pos_or_name(args, 0, "freq", 440.0, DimType::Hz);
                if !fdim.is_compatible_with(DimType::Hz) {
                    self.error(
                        "E0201",
                        span,
                        format!("`{path}` frequency expects `Hz`, found `{fdim}`"),
                    );
                }
                let state_slot = self.alloc_state(1);
                let op = match path {
                    "osc.sine" => PatchOp::OscSine { state_slot, freq },
                    "osc.saw" => PatchOp::OscSaw { state_slot, freq },
                    _ => PatchOp::OscTriangle { state_slot, freq },
                };
                (self.push_op(op), DimType::Signal)
            }
            "osc.square" => {
                let (freq, fdim) = self.lower_arg_by_pos_or_name(args, 0, "freq", 440.0, DimType::Hz);
                if !fdim.is_compatible_with(DimType::Hz) {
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
            "noise.white" => {
                let state_slot = self.alloc_state(1);
                (
                    self.push_op(PatchOp::NoiseWhite { state_slot }),
                    DimType::Signal,
                )
            }
            "filter.svf_lp" | "filter.svf_hp" | "filter.svf_bp" => {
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
                    _ => PatchOp::FilterSvfBp {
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
            "env.adsr" => {
                let (attack_s, adim) = self.const_arg_by_pos_or_name(args, 0, "attack", 0.01, DimType::Seconds);
                let (decay_s, ddim) = self.const_arg_by_pos_or_name(args, 1, "decay", 0.15, DimType::Seconds);
                let (sustain, sdim) = self.const_arg_by_pos_or_name(args, 2, "sustain", 0.7, DimType::Ratio);
                let (release_s, rdim) = self.const_arg_by_pos_or_name(args, 3, "release", 0.2, DimType::Seconds);
                for (lbl, actual, expected) in [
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

    fn lower_arg_by_pos_or_name(
        &mut self,
        args: &[CallArg],
        pos: usize,
        name: &str,
        default_val: f32,
        default_dim: DimType,
    ) -> (u16, DimType) {
        if let Some(named) = args.iter().find(|a| {
            a.name.as_ref().is_some_and(|n| n.name == name)
        }) {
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
        if let Some(named) = args.iter().find(|a| {
            a.name.as_ref().is_some_and(|n| n.name == name)
        }) {
            return self.eval_const_param(&named.value);
        }
        let positional: Vec<&CallArg> = args.iter().filter(|a| a.name.is_none()).collect();
        if let Some(a) = positional.get(pos) {
            return self.eval_const_param(&a.value);
        }
        (default_val, default_dim)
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
    path.starts_with("osc.")
        || path.starts_with("noise.")
        || path.starts_with("filter.")
        || path.starts_with("waveguide.")
        || path.starts_with("delay.")
}

fn is_env_op(path: &str) -> bool {
    path.starts_with("env.")
}
