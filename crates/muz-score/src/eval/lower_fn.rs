//! Lowers a pure `.mz` function written in `with` position to a [`PerformFn`] (see
//! [`crate::perform_fn`]).
//!
//! The function's body is walked once with its note bound to a symbolic value. Any part
//! of it that does not depend on the note is evaluated by the evaluator itself, so it has
//! exactly the evaluator's meaning; what depends on the note becomes nodes. A condition
//! that depends on the note lowers both branches and selects between them, so every
//! fault a branch can raise (a division by zero, a read past the last note) is guarded by
//! the conditions under which that branch is taken.

use super::errors::EvalErrorKind;
use super::{ClosureBody, ClosureVal, DimHint, Evaluator, Scope, Value, annotation_mismatch};
use crate::perform_fn::{
    FnBinary, FnFault, FnNode, FnReason, FnUnary, MAX_PERFORM_NODES, MAX_PERFORM_RADIUS, NoteField,
    PerformFn, PerformFnError,
};
use muz_syntax::{BinaryOp, Expr, ExprKind, RecordEntry, Stmt, UnaryOp};
use muz_types::{ByteSpan, CANONICAL_PPQ};
use std::collections::{BTreeMap, HashMap};

/// How deep a performance function may inline the functions it calls.
const MAX_INLINE_DEPTH: usize = 32;

/// Builtins with an effect: a performance function that calls one is not pure.
const EFFECTFUL: &[&str] = &["audio_info", "audio_onsets", "warn", "fail"];

/// A value while a function is lowered: known now, or one that changes from note to note.
#[derive(Clone, Debug)]
enum Sym {
    Val(Value),
    Num {
        node: u32,
        dim: DimHint,
    },
    Bool(u32),
    /// The note `offset` rows from the function's own.
    Note(i8),
    /// The table of the part's notes.
    Notes,
    /// The function's own row index plus a constant.
    Index(i64),
    Record(BTreeMap<String, Sym>),
    List(Vec<Sym>),
}

impl Sym {
    fn kind(&self) -> &'static str {
        match self {
            Self::Val(v) => v.type_name(),
            Self::Num { .. } | Self::Index(_) => "number",
            Self::Bool(_) => "bool",
            Self::Note(_) | Self::Record(_) => "record",
            Self::Notes | Self::List(_) => "list",
        }
    }
}

type Env = BTreeMap<String, Sym>;

struct Lowering {
    function: String,
    nodes: Vec<FnNode>,
    memo: HashMap<String, u32>,
    faults: Vec<(u32, FnFault)>,
    /// Condition under which the code being lowered runs; `None` is always.
    path: Option<u32>,
    depth: usize,
}

fn mentions_sym(e: &Expr, env: &Env) -> bool {
    let any = |es: &mut dyn Iterator<Item = &Expr>| {
        Iterator::any(&mut &mut *es, |x| mentions_sym(x, env))
    };
    match &e.kind {
        ExprKind::Ident(name) => env.get(name).is_some_and(|s| !matches!(s, Sym::Val(_))),
        ExprKind::Number { .. }
        | ExprKind::Bool(_)
        | ExprKind::StringLit(_)
        | ExprKind::PitchLit { .. } => false,
        ExprKind::Field { base, .. } | ExprKind::Spread(base) => mentions_sym(base, env),
        ExprKind::Index { base, index } => mentions_sym(base, env) || mentions_sym(index, env),
        ExprKind::Unary { expr, .. } | ExprKind::PrefixCmp { rhs: expr, .. } => {
            mentions_sym(expr, env)
        }
        ExprKind::Binary { lhs, rhs, .. } => mentions_sym(lhs, env) || mentions_sym(rhs, env),
        ExprKind::Call { callee, args } => {
            mentions_sym(callee, env) || any(&mut args.iter().map(|a| &a.value))
        }
        ExprKind::List(items) => any(&mut items.iter()),
        ExprKind::Record(entries) => any(&mut entries.iter().map(|en| match en {
            RecordEntry::Field { value, .. } => value,
            RecordEntry::Spread { expr, .. } => expr,
        })),
        ExprKind::Lambda { params, body } => {
            mentions_sym(body, env) || any(&mut params.iter().filter_map(|p| p.default.as_ref()))
        }
        ExprKind::Block { stmts, tail } => {
            stmts.iter().any(|s| match s {
                Stmt::Let(ld) => mentions_sym(&ld.value, env),
                Stmt::Node(ns) => mentions_sym(&ns.value, env),
                Stmt::Out(x, _) | Stmt::Expr(x) | Stmt::Return(Some(x), _) => mentions_sym(x, env),
                Stmt::Return(None, _) => false,
            }) || tail.as_ref().is_some_and(|t| mentions_sym(t, env))
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            mentions_sym(cond, env)
                || mentions_sym(then_branch, env)
                || else_branch.as_ref().is_some_and(|b| mentions_sym(b, env))
        }
        // A score block could splice a per-note value; it is never evaluated per note.
        ExprKind::Score(_) | ExprKind::Drums(_) => env.values().any(|s| !matches!(s, Sym::Val(_))),
    }
}

/// The first call in `body` to a builtin with an effect.
fn effectful_call(body: &ClosureBody) -> Option<String> {
    fn walk(e: &Expr) -> Option<String> {
        let first = |es: &mut dyn Iterator<Item = &Expr>| Iterator::find_map(&mut &mut *es, walk);
        match &e.kind {
            ExprKind::Call { callee, args } => {
                if let ExprKind::Ident(name) = &callee.kind
                    && EFFECTFUL.contains(&name.as_str())
                {
                    return Some(name.clone());
                }
                walk(callee).or_else(|| first(&mut args.iter().map(|a| &a.value)))
            }
            ExprKind::Field { base, .. } | ExprKind::Spread(base) => walk(base),
            ExprKind::Index { base, index } => walk(base).or_else(|| walk(index)),
            ExprKind::Unary { expr, .. } | ExprKind::PrefixCmp { rhs: expr, .. } => walk(expr),
            ExprKind::Binary { lhs, rhs, .. } => walk(lhs).or_else(|| walk(rhs)),
            ExprKind::List(items) => first(&mut items.iter()),
            ExprKind::Record(entries) => first(&mut entries.iter().map(|en| match en {
                RecordEntry::Field { value, .. } => value,
                RecordEntry::Spread { expr, .. } => expr,
            })),
            ExprKind::Lambda { body, .. } => walk(body),
            ExprKind::Block { stmts, tail } => stmts
                .iter()
                .find_map(stmt)
                .or_else(|| tail.as_deref().and_then(walk)),
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => walk(cond)
                .or_else(|| walk(then_branch))
                .or_else(|| else_branch.as_deref().and_then(walk)),
            _ => None,
        }
    }
    fn stmt(s: &Stmt) -> Option<String> {
        match s {
            Stmt::Let(ld) => walk(&ld.value),
            Stmt::Node(ns) => walk(&ns.value),
            Stmt::Out(x, _) | Stmt::Expr(x) | Stmt::Return(Some(x), _) => walk(x),
            Stmt::Return(None, _) => None,
        }
    }
    match body {
        ClosureBody::Expr(e) => walk(e),
        ClosureBody::Block { stmts, tail } => stmts
            .iter()
            .find_map(stmt)
            .or_else(|| tail.as_deref().and_then(walk)),
    }
}

fn concrete(env: &Env) -> Scope {
    let mut scope = Scope::new();
    for (name, sym) in env {
        if let Sym::Val(v) = sym {
            scope.insert(name.clone(), v.clone());
        }
    }
    scope
}

/// What a field of a note record reads.
enum View {
    Column(NoteField, DimHint),
    Dur,
    Flag(NoteField),
}

macro_rules! modifier_fields {
    ($($name:literal => $view:expr,)+) => {
        const FIELDS: &[&str] = &[$($name,)+];
        fn view(field: &str) -> Option<View> {
            use NoteField::*;
            match field {
                $($name => Some($view),)+
                _ => None,
            }
        }
    };
}
modifier_fields! {
    "at" => View::Column(At, DimHint::Ticks),
    "bar" => View::Column(Bar, DimHint::None),
    "bar_len" => View::Column(BarLen, DimHint::Ticks),
    "dur" => View::Dur,
    "in_bar" => View::Column(InBar, DimHint::Ticks),
    "in_section" => View::Column(InSection, DimHint::Ticks),
    "index" => View::Column(Index, DimHint::None),
    "occurrence" => View::Column(Occurrence, DimHint::None),
    "onset" => View::Column(Onset, DimHint::Seconds),
    "pitch" => View::Column(Pitch, DimHint::Pitch),
    "release" => View::Column(Release, DimHint::Seconds),
    "tied" => View::Flag(Tied),
    "velocity" => View::Column(Velocity, DimHint::Ratio),
}

pub(super) fn field_info() -> impl Iterator<Item = (&'static str, &'static str, bool)> {
    FIELDS.iter().map(|&field| {
        let (kind, write) = match view(field).unwrap() {
            View::Column(col, dim) => (dim.label(), col.is_writable()),
            View::Dur => (DimHint::Ticks.label(), false),
            View::Flag(_) => ("boolean", false),
        };
        (field, kind, write)
    })
}

impl Lowering {
    fn node(&mut self, node: FnNode) -> u32 {
        if let FnNode::Select(_, a, b) = node
            && a == b
        {
            return a;
        }
        let key = format!("{node:?}");
        if let Some(&id) = self.memo.get(&key) {
            return id;
        }
        let id = self.nodes.len() as u32;
        self.nodes.push(node);
        self.memo.insert(key, id);
        id
    }

    fn constant(&mut self, v: f64) -> u32 {
        self.node(FnNode::Const(v))
    }

    fn binary(&mut self, op: FnBinary, a: u32, b: u32) -> u32 {
        self.node(FnNode::Binary(op, a, b))
    }

    fn unary(&mut self, op: FnUnary, a: u32) -> u32 {
        self.node(FnNode::Unary(op, a))
    }

    fn and(&mut self, a: u32, b: u32) -> u32 {
        let zero = self.constant(0.0);
        self.node(FnNode::Select(a, b, zero))
    }

    fn or(&mut self, a: u32, b: u32) -> u32 {
        let one = self.constant(1.0);
        self.node(FnNode::Select(a, one, b))
    }

    /// 1 when `v` is not a number.
    fn is_nan(&mut self, v: u32) -> u32 {
        self.binary(FnBinary::Ne, v, v)
    }

    /// 1 when `v` is infinite or not a number.
    fn not_finite(&mut self, v: u32) -> u32 {
        let d = self.binary(FnBinary::Sub, v, v);
        let zero = self.constant(0.0);
        self.binary(FnBinary::Ne, d, zero)
    }

    /// Stops the performance with `fault` when `cond` holds where this code runs.
    fn fault(&mut self, cond: u32, fault: FnFault) {
        let cond = match self.path {
            Some(p) => self.and(p, cond),
            None => cond,
        };
        self.faults.push((cond, fault));
    }

    fn load(&mut self, field: NoteField, offset: i8) -> u32 {
        self.node(FnNode::Load { field, offset })
    }

    fn reason(&self, reason: FnReason) -> EvalErrorKind {
        EvalErrorKind::PerformFn(PerformFnError {
            function: self.function.clone(),
            reason,
        })
    }

    fn err<T>(&self, ev: &mut Evaluator, kind: EvalErrorKind, span: ByteSpan) -> Result<T, String> {
        let message = ev.fail::<()>(kind).unwrap_err();
        ev.locate_error(&message, span);
        Err(message)
    }

    fn fail<T>(&self, ev: &mut Evaluator, reason: FnReason, span: ByteSpan) -> Result<T, String> {
        let kind = self.reason(reason);
        self.err(ev, kind, span)
    }

    /// The field `field` of the note `offset` rows away.
    fn note_field(
        &mut self,
        ev: &mut Evaluator,
        offset: i8,
        field: &str,
        span: ByteSpan,
    ) -> Result<Sym, String> {
        Ok(match view(field) {
            Some(View::Column(col, dim)) => Sym::Num {
                node: self.load(col, offset),
                dim,
            },
            Some(View::Dur) => {
                let end = self.load(NoteField::End, offset);
                let at = self.load(NoteField::At, offset);
                Sym::Num {
                    node: self.binary(FnBinary::Sub, end, at),
                    dim: DimHint::Ticks,
                }
            }
            Some(View::Flag(col)) => Sym::Bool(self.load(col, offset)),
            None => {
                let available = FIELDS.iter().map(|f| (*f).to_owned()).collect();
                return self.err(
                    ev,
                    EvalErrorKind::MissingField {
                        field: field.to_owned(),
                        available,
                    },
                    span,
                );
            }
        })
    }

    fn note_record(&mut self, ev: &mut Evaluator, offset: i8) -> BTreeMap<String, Sym> {
        let mut out = BTreeMap::new();
        for f in FIELDS {
            let v = self
                .note_field(ev, offset, f, ByteSpan::default())
                .expect("every listed field is readable");
            out.insert((*f).to_owned(), v);
        }
        out
    }

    fn num(&mut self, s: &Sym) -> Option<(u32, DimHint)> {
        Some(match s {
            Sym::Num { node, dim } => (*node, *dim),
            Sym::Bool(node) => (*node, DimHint::None),
            Sym::Index(k) => (self.index_node(*k), DimHint::None),
            Sym::Val(Value::Num { value, dim, .. }) => (self.constant(*value), *dim),
            Sym::Val(Value::Bool(b)) => (self.constant(if *b { 1.0 } else { 0.0 }), DimHint::None),
            _ => return None,
        })
    }

    fn index_node(&mut self, k: i64) -> u32 {
        let row = self.load(NoteField::Index, 0);
        if k == 0 {
            return row;
        }
        let k = self.constant(k as f64);
        self.binary(FnBinary::Add, row, k)
    }

    fn truth(&mut self, s: &Sym) -> Option<u32> {
        match s {
            Sym::Bool(node) => Some(*node),
            Sym::Val(Value::Bool(b)) => Some(self.constant(if *b { 1.0 } else { 0.0 })),
            _ => None,
        }
    }

    /// A condition for `what`: a boolean, or the evaluator's error for anything else.
    fn condition(
        &mut self,
        ev: &mut Evaluator,
        what: &str,
        s: &Sym,
        span: ByteSpan,
    ) -> Result<u32, String> {
        match self.truth(s) {
            Some(c) => Ok(c),
            None => self.err(
                ev,
                EvalErrorKind::ArgumentType {
                    callee: what.to_owned(),
                    name: "condition".to_owned(),
                    expected: "`true` or `false`",
                    found: s.kind(),
                },
                span,
            ),
        }
    }

    fn expr(&mut self, ev: &mut Evaluator, e: &Expr, env: &Env) -> Result<Sym, String> {
        if !mentions_sym(e, env) {
            return ev.eval_expr(e, &concrete(env)).map(Sym::Val);
        }
        if self.nodes.len() > MAX_PERFORM_NODES {
            return self.fail(ev, FnReason::TooLarge, e.span);
        }
        let span = e.span;
        match &e.kind {
            ExprKind::Ident(name) => Ok(env.get(name).cloned().expect("a per-note name")),
            ExprKind::Field { base, field } => {
                let b = self.expr(ev, base, env)?;
                self.field(ev, b, &field.name, span)
            }
            ExprKind::Index { base, index } => {
                let b = self.expr(ev, base, env)?;
                let i = self.expr(ev, index, env)?;
                self.index(ev, b, i, span)
            }
            ExprKind::Unary { op, expr } => {
                let v = self.expr(ev, expr, env)?;
                match op {
                    UnaryOp::Pos => Ok(v),
                    UnaryOp::Neg => match self.num(&v) {
                        Some((n, dim)) => Ok(Sym::Num {
                            node: self.unary(FnUnary::Neg, n),
                            dim,
                        }),
                        None => self.err(
                            ev,
                            EvalErrorKind::OperandType {
                                op: "-",
                                lhs: v.kind(),
                                rhs: None,
                            },
                            span,
                        ),
                    },
                    UnaryOp::Not => {
                        let c = self.condition(ev, "!", &v, span)?;
                        Ok(Sym::Bool(self.unary(FnUnary::Not, c)))
                    }
                }
            }
            ExprKind::Binary { op, lhs, rhs } => self.binary_expr(ev, *op, lhs, rhs, env, span),
            ExprKind::Call { callee, args } => self.call(ev, callee, args, env, span),
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                let c = self.expr(ev, cond, env)?;
                if let Sym::Val(v) = c {
                    let taken = ev.condition("if", v).inspect_err(|m| {
                        ev.locate_error(m, cond.span);
                    })?;
                    return match (taken, else_branch) {
                        (true, _) => self.expr(ev, then_branch, env),
                        (false, Some(b)) => self.expr(ev, b, env),
                        (false, None) => Ok(Sym::Val(Value::Null)),
                    };
                }
                let c = self.condition(ev, "if", &c, cond.span)?;
                let outer = self.path;
                let then_path = match outer {
                    Some(p) => self.and(p, c),
                    None => c,
                };
                self.path = Some(then_path);
                let a = self.expr(ev, then_branch, env);
                let not_c = self.unary(FnUnary::Not, c);
                let else_path = match outer {
                    Some(p) => self.and(p, not_c),
                    None => not_c,
                };
                self.path = Some(else_path);
                let b = match else_branch {
                    Some(b) => self.expr(ev, b, env),
                    None => Ok(Sym::Val(Value::Null)),
                };
                self.path = outer;
                let (a, b) = (a?, b?);
                self.merge(ev, c, a, b, span)
            }
            ExprKind::Block { stmts, tail } => self.block(ev, stmts, tail.as_deref(), env),
            ExprKind::Record(entries) => {
                let mut out = BTreeMap::new();
                for entry in entries {
                    match entry {
                        RecordEntry::Field { key, value, .. } => {
                            let v = self.expr(ev, value, env)?;
                            out.insert(key.clone(), v);
                        }
                        RecordEntry::Spread { expr, span } => {
                            let v = self.expr(ev, expr, env)?;
                            match self.as_record(ev, v) {
                                Some(fields) => out.extend(fields),
                                None => {
                                    return self.fail(
                                        ev,
                                        FnReason::Unsupported {
                                            what: "a spread of a non-record value",
                                        },
                                        *span,
                                    );
                                }
                            }
                        }
                    }
                }
                Ok(Sym::Record(out))
            }
            ExprKind::List(items) => {
                let mut out = Vec::new();
                for item in items {
                    if let ExprKind::Spread(inner) = &item.kind {
                        match self.expr(ev, inner, env)? {
                            Sym::List(xs) => out.extend(xs),
                            Sym::Val(Value::List(xs)) => {
                                out.extend(xs.iter().cloned().map(Sym::Val));
                            }
                            _ => {
                                return self.fail(
                                    ev,
                                    FnReason::Unsupported {
                                        what: "a spread of a non-list value",
                                    },
                                    item.span,
                                );
                            }
                        }
                    } else {
                        out.push(self.expr(ev, item, env)?);
                    }
                }
                Ok(Sym::List(out))
            }
            ExprKind::Lambda { .. } => self.fail(
                ev,
                FnReason::Unsupported {
                    what: "a function that captures per-note values",
                },
                span,
            ),
            ExprKind::Spread(_) => self.fail(
                ev,
                FnReason::Unsupported {
                    what: "a spread outside a list or record",
                },
                span,
            ),
            ExprKind::PrefixCmp { .. } => self.fail(
                ev,
                FnReason::Unsupported {
                    what: "a comparator outside a check rule",
                },
                span,
            ),
            ExprKind::Score(_) | ExprKind::Drums(_) => self.fail(
                ev,
                FnReason::Unsupported {
                    what: "a `score` or `drums` block",
                },
                span,
            ),
            ExprKind::Number { .. }
            | ExprKind::Bool(_)
            | ExprKind::StringLit(_)
            | ExprKind::PitchLit { .. } => unreachable!("literals do not depend on the note"),
        }
    }

    fn block(
        &mut self,
        ev: &mut Evaluator,
        stmts: &[Stmt],
        tail: Option<&Expr>,
        env: &Env,
    ) -> Result<Sym, String> {
        let mut scope = env.clone();
        let mut last = Sym::Val(Value::Null);
        for stmt in stmts {
            match stmt {
                Stmt::Let(ld) => {
                    let v = self.expr(ev, &ld.value, &scope)?;
                    if let Sym::Val(val) = &v {
                        ev.check_let_annotation(ld, val)?;
                    }
                    scope.insert(ld.name.name.clone(), v);
                }
                Stmt::Return(Some(x), _) => return self.expr(ev, x, &scope),
                Stmt::Return(None, _) => return Ok(Sym::Val(Value::Null)),
                Stmt::Expr(x) => last = self.expr(ev, x, &scope)?,
                Stmt::Out(_, span) => {
                    return self.fail(
                        ev,
                        FnReason::Unsupported {
                            what: "`out`, which belongs in a patch",
                        },
                        *span,
                    );
                }
                Stmt::Node(ns) => {
                    return self.fail(
                        ev,
                        FnReason::Unsupported {
                            what: "`node`, which belongs in a patch",
                        },
                        ns.span,
                    );
                }
            }
        }
        match tail {
            Some(t) => self.expr(ev, t, &scope),
            None => Ok(last),
        }
    }

    fn field(
        &mut self,
        ev: &mut Evaluator,
        base: Sym,
        field: &str,
        span: ByteSpan,
    ) -> Result<Sym, String> {
        match base {
            Sym::Note(offset) => self.note_field(ev, offset, field, span),
            Sym::Record(mut fields) => match fields.remove(field) {
                Some(v) => Ok(v),
                None => {
                    let available = fields.keys().cloned().collect();
                    self.err(
                        ev,
                        EvalErrorKind::MissingField {
                            field: field.to_owned(),
                            available,
                        },
                        span,
                    )
                }
            },
            Sym::Val(v) => {
                // A record known now, read with the evaluator's own rules.
                let mut env = Env::new();
                env.insert("__base".to_owned(), Sym::Val(v));
                let expr = Expr {
                    kind: ExprKind::Field {
                        base: Box::new(Expr {
                            kind: ExprKind::Ident("__base".to_owned()),
                            span,
                        }),
                        field: muz_syntax::Ident {
                            name: field.to_owned(),
                            span,
                        },
                    },
                    span,
                };
                ev.eval_expr(&expr, &concrete(&env)).map(Sym::Val)
            }
            other => self.err(
                ev,
                EvalErrorKind::NoFields {
                    field: field.to_owned(),
                    found: other.kind(),
                },
                span,
            ),
        }
    }

    fn index(
        &mut self,
        ev: &mut Evaluator,
        base: Sym,
        index: Sym,
        span: ByteSpan,
    ) -> Result<Sym, String> {
        match (base, index) {
            (Sym::Notes, Sym::Index(k)) => {
                if k.unsigned_abs() > u64::from(MAX_PERFORM_RADIUS) {
                    return self.fail(ev, FnReason::TooFar { offset: k }, span);
                }
                let k = k as i8;
                if k != 0 {
                    let exists = self.node(FnNode::Exists { offset: k });
                    let missing = self.unary(FnUnary::Not, exists);
                    self.fault(missing, FnFault::MissingNote(k));
                }
                Ok(Sym::Note(k))
            }
            (Sym::Notes, _) => self.fail(ev, FnReason::UnboundedNeighbour, span),
            (Sym::List(items), Sym::Val(Value::Num { value, .. })) => {
                let len = items.len();
                let i = value as i64;
                if value.fract() != 0.0 || i < 0 || i as usize >= len {
                    return self.err(ev, EvalErrorKind::IndexOutOfRange { index: i, len }, span);
                }
                Ok(items[i as usize].clone())
            }
            _ => self.fail(
                ev,
                FnReason::Unsupported {
                    what: "a list index that varies per note",
                },
                span,
            ),
        }
    }

    /// The fields of a record value, read per note where they change.
    fn as_record(&mut self, ev: &mut Evaluator, v: Sym) -> Option<BTreeMap<String, Sym>> {
        match v {
            Sym::Note(offset) => Some(self.note_record(ev, offset)),
            Sym::Record(fields) => Some(fields),
            Sym::Val(Value::Record(r)) => Some(
                r.iter()
                    .map(|(k, v)| (k.clone(), Sym::Val(v.clone())))
                    .collect(),
            ),
            _ => None,
        }
    }

    /// `a` where `cond` holds, else `b`.
    fn merge(
        &mut self,
        ev: &mut Evaluator,
        cond: u32,
        a: Sym,
        b: Sym,
        span: ByteSpan,
    ) -> Result<Sym, String> {
        match (a, b) {
            (Sym::Note(x), Sym::Note(y)) if x == y => Ok(Sym::Note(x)),
            (Sym::Index(x), Sym::Index(y)) if x == y => Ok(Sym::Index(x)),
            (Sym::Val(x), Sym::Val(y))
                if x.eq_val(&y)
                    && super::incomparable_dims(&x, &y).is_none()
                    && x.type_name() == y.type_name() =>
            {
                Ok(Sym::Val(x))
            }
            (
                a @ (Sym::Bool(_) | Sym::Val(Value::Bool(_))),
                b @ (Sym::Bool(_) | Sym::Val(Value::Bool(_))),
            ) => {
                let (x, y) = (self.truth(&a).expect("bool"), self.truth(&b).expect("bool"));
                Ok(Sym::Bool(self.node(FnNode::Select(cond, x, y))))
            }
            (a, b) if self.is_number(&a) && self.is_number(&b) => {
                let (x, da) = self.num(&a).expect("number");
                let (y, db) = self.num(&b).expect("number");
                let dim = match super::comparable_dim(da, db) {
                    Some(dim) => dim,
                    None => {
                        return self.fail(
                            ev,
                            FnReason::Unsupported {
                                what: "`if` branches with different units",
                            },
                            span,
                        );
                    }
                };
                Ok(Sym::Num {
                    node: self.node(FnNode::Select(cond, x, y)),
                    dim,
                })
            }
            (Sym::List(xs), Sym::List(ys)) if xs.len() == ys.len() => {
                let mut out = Vec::with_capacity(xs.len());
                for (x, y) in xs.into_iter().zip(ys) {
                    out.push(self.merge(ev, cond, x, y, span)?);
                }
                Ok(Sym::List(out))
            }
            (a, b) => {
                let (Some(mut x), Some(mut y)) = (self.as_record(ev, a), self.as_record(ev, b))
                else {
                    return self.fail(
                        ev,
                        FnReason::Unsupported {
                            what: "`if` branches with different value types",
                        },
                        span,
                    );
                };
                // Two changes to the note: a field one leaves out is the note's own.
                let is_change =
                    |r: &BTreeMap<String, Sym>| r.keys().all(|k| FIELDS.contains(&k.as_str()));
                if x.keys().ne(y.keys()) && is_change(&x) && is_change(&y) {
                    let own = self.note_record(ev, 0);
                    for (k, v) in own {
                        if x.contains_key(&k) || y.contains_key(&k) {
                            x.entry(k.clone()).or_insert_with(|| v.clone());
                            y.entry(k).or_insert(v);
                        }
                    }
                }
                if x.keys().ne(y.keys()) {
                    return self.fail(
                        ev,
                        FnReason::Unsupported {
                            what: "`if` branches returning records with different fields",
                        },
                        span,
                    );
                }
                let mut out = BTreeMap::new();
                for (k, xv) in std::mem::take(&mut x) {
                    let yv = y.remove(&k).expect("same keys");
                    out.insert(k, self.merge(ev, cond, xv, yv, span)?);
                }
                Ok(Sym::Record(out))
            }
        }
    }

    fn is_number(&self, s: &Sym) -> bool {
        matches!(
            s,
            Sym::Num { .. } | Sym::Index(_) | Sym::Val(Value::Num { .. })
        )
    }

    fn binary_expr(
        &mut self,
        ev: &mut Evaluator,
        op: BinaryOp,
        lhs: &Expr,
        rhs: &Expr,
        env: &Env,
        span: ByteSpan,
    ) -> Result<Sym, String> {
        if matches!(op, BinaryOp::And | BinaryOp::Or) {
            let symbol = if op == BinaryOp::And { "&&" } else { "||" };
            let l = self.expr(ev, lhs, env)?;
            if let Sym::Val(v) = l {
                let lv = ev.condition(symbol, v).inspect_err(|m| {
                    ev.locate_error(m, lhs.span);
                })?;
                if lv == (op == BinaryOp::Or) {
                    return Ok(Sym::Val(Value::Bool(lv)));
                }
                let r = self.expr(ev, rhs, env)?;
                let c = self.condition(ev, symbol, &r, rhs.span)?;
                return Ok(Sym::Bool(c));
            }
            let lc = self.condition(ev, symbol, &l, lhs.span)?;
            // The right side runs only where the left does not decide.
            let decides = if op == BinaryOp::And {
                lc
            } else {
                self.unary(FnUnary::Not, lc)
            };
            let outer = self.path;
            self.path = Some(match outer {
                Some(p) => self.and(p, decides),
                None => decides,
            });
            let r = self.expr(ev, rhs, env);
            self.path = outer;
            let rc = self.condition(ev, symbol, &r?, rhs.span)?;
            return Ok(Sym::Bool(if op == BinaryOp::And {
                self.and(lc, rc)
            } else {
                self.or(lc, rc)
            }));
        }
        let l = self.expr(ev, lhs, env)?;
        let r = self.expr(ev, rhs, env)?;
        // `i + k`, `i - k` and `k + i` stay an index for `notes[...]`.
        if let (Sym::Index(k), Sym::Val(Value::Num { value, dim, .. }))
        | (Sym::Val(Value::Num { value, dim, .. }), Sym::Index(k)) = (&l, &r)
            && *dim == DimHint::None
            && value.fract() == 0.0
            && value.abs() < 1e9
        {
            match op {
                BinaryOp::Add => return Ok(Sym::Index(k + *value as i64)),
                BinaryOp::Sub if matches!(l, Sym::Index(_)) => {
                    return Ok(Sym::Index(k - *value as i64));
                }
                _ => {}
            }
        }
        let symbol = match op {
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Mod => "%",
            BinaryOp::Lt => "<",
            BinaryOp::LtEq => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::GtEq => ">=",
            BinaryOp::Eq => "==",
            BinaryOp::NotEq => "!=",
            _ => {
                return self.fail(
                    ev,
                    FnReason::Unsupported {
                        what: "a range, route or send of per-note values",
                    },
                    span,
                );
            }
        };
        if matches!(op, BinaryOp::Eq | BinaryOp::NotEq)
            && let (Some(a), Some(b)) = (self.truth(&l), self.truth(&r))
            && !self.is_number(&l)
            && !self.is_number(&r)
        {
            let fop = if op == BinaryOp::Eq {
                FnBinary::Eq
            } else {
                FnBinary::Ne
            };
            return Ok(Sym::Bool(self.binary(fop, a, b)));
        }
        let (Some((a, da)), Some((b, db))) = (self.num(&l), self.num(&r)) else {
            return self.err(
                ev,
                EvalErrorKind::OperandType {
                    op: symbol,
                    lhs: l.kind(),
                    rhs: Some(r.kind()),
                },
                span,
            );
        };
        let mismatch = |ev: &mut Evaluator, this: &Self| {
            this.err::<Sym>(ev, super::quantity_error(symbol, da, db), span)
        };
        let arith = |op| match op {
            BinaryOp::Add => Some(FnBinary::Add),
            BinaryOp::Sub => Some(FnBinary::Sub),
            BinaryOp::Mul => Some(FnBinary::Mul),
            BinaryOp::Div => Some(FnBinary::Div),
            BinaryOp::Mod => Some(FnBinary::Rem),
            _ => None,
        };
        if let Some(fop) = arith(op) {
            let Some(dim) = super::arithmetic_dim(op, da, db) else {
                return mismatch(ev, self);
            };
            if matches!(op, BinaryOp::Div | BinaryOp::Mod) {
                let (fault, what) = if op == BinaryOp::Div {
                    (FnFault::DivisionByZero, "division")
                } else {
                    (FnFault::ModuloByZero, "modulo")
                };
                match &r {
                    Sym::Val(v) => {
                        let y = v.as_f64().unwrap_or(0.0);
                        if y.abs() <= 1e-15 {
                            if self.path.is_none() {
                                return self.err(
                                    ev,
                                    EvalErrorKind::DivisionByZero { op: what },
                                    span,
                                );
                            }
                            let one = self.constant(1.0);
                            self.fault(one, fault);
                        }
                    }
                    _ => {
                        let abs = self.unary(FnUnary::Abs, b);
                        let tiny = self.constant(1e-15);
                        let zero = self.binary(FnBinary::Le, abs, tiny);
                        self.fault(zero, fault);
                    }
                }
            }
            return Ok(Sym::Num {
                node: self.binary(fop, a, b),
                dim,
            });
        }
        if super::comparable_dim(da, db).is_none() {
            return mismatch(ev, self);
        }
        let fop = match op {
            BinaryOp::Lt => FnBinary::Lt,
            BinaryOp::LtEq => FnBinary::Le,
            BinaryOp::Gt => FnBinary::Gt,
            BinaryOp::GtEq => FnBinary::Ge,
            BinaryOp::Eq => FnBinary::Eq,
            _ => FnBinary::Ne,
        };
        Ok(Sym::Bool(self.binary(fop, a, b)))
    }

    fn call(
        &mut self,
        ev: &mut Evaluator,
        callee: &Expr,
        args: &[muz_syntax::CallArg],
        env: &Env,
        span: ByteSpan,
    ) -> Result<Sym, String> {
        // The function called: a binding (a local, the module's, or a module's member),
        // else a builtin by name.
        let (name, target) = match &callee.kind {
            ExprKind::Ident(name) => {
                if let Some(s) = env.get(name)
                    && !matches!(s, Sym::Val(_))
                {
                    return self.err(
                        ev,
                        EvalErrorKind::NotCallable {
                            name: name.clone(),
                            found: s.kind(),
                        },
                        span,
                    );
                }
                let bound = match env.get(name) {
                    Some(Sym::Val(v)) => Some(v.clone()),
                    _ => ev.lookup_var(name, &Scope::new()),
                };
                (name.clone(), bound)
            }
            ExprKind::Field { base, field } if !mentions_sym(base, env) => {
                let b = ev.eval_expr(base, &concrete(env))?;
                let target = match &b {
                    Value::Module(m) => m.get(&field.name).cloned(),
                    Value::Record(r) => r.get(&field.name).cloned(),
                    _ => None,
                };
                if target.is_none() {
                    return self.fail(
                        ev,
                        FnReason::PerNoteCall {
                            call: field.name.clone(),
                        },
                        span,
                    );
                }
                (field.name.clone(), target)
            }
            ExprKind::Field { field, .. } => {
                return self.fail(
                    ev,
                    FnReason::PerNoteCall {
                        call: field.name.clone(),
                    },
                    span,
                );
            }
            _ => {
                let target = self.expr(ev, callee, env)?;
                match target {
                    Sym::Val(v) => ("function".to_owned(), Some(v)),
                    other => {
                        return self.err(
                            ev,
                            EvalErrorKind::NotCallable {
                                name: "function".to_owned(),
                                found: other.kind(),
                            },
                            span,
                        );
                    }
                }
            }
        };
        let mut pos = Vec::new();
        let mut named = BTreeMap::new();
        for a in args {
            let v = self.expr(ev, &a.value, env)?;
            match &a.name {
                Some(n) => {
                    if named.insert(n.name.clone(), v).is_some() {
                        return self.err(
                            ev,
                            EvalErrorKind::DuplicateArgument {
                                callee: name.clone(),
                                name: n.name.clone(),
                            },
                            a.span,
                        );
                    }
                }
                None => pos.push(v),
            }
        }
        match target {
            Some(Value::Closure(cl)) => self.inline(ev, &name, &cl, pos, named, span),
            Some(other)
                if !ev.is_builtin_function(&name) || !matches!(callee.kind, ExprKind::Ident(_)) =>
            {
                self.err(
                    ev,
                    EvalErrorKind::NotCallable {
                        name,
                        found: other.type_name(),
                    },
                    span,
                )
            }
            _ => self.builtin(ev, &name, pos, named, span),
        }
    }

    fn inline(
        &mut self,
        ev: &mut Evaluator,
        name: &str,
        cl: &ClosureVal,
        pos: Vec<Sym>,
        named: BTreeMap<String, Sym>,
        span: ByteSpan,
    ) -> Result<Sym, String> {
        if let Some(call) = effectful_call(&cl.body) {
            return self.fail(ev, FnReason::Impure { call }, span);
        }
        if self.depth >= MAX_INLINE_DEPTH {
            return self.fail(
                ev,
                FnReason::Recursive {
                    call: name.to_owned(),
                },
                span,
            );
        }
        if pos.len() > cl.params.len() {
            return self.err(
                ev,
                EvalErrorKind::TooManyArguments {
                    callee: name.to_owned(),
                    max: cl.params.len(),
                    found: pos.len(),
                },
                span,
            );
        }
        if let Some(k) = named
            .keys()
            .find(|k| !cl.params.iter().any(|p| &p.name.name == *k))
        {
            return self.err(
                ev,
                EvalErrorKind::UnknownArgument {
                    callee: name.to_owned(),
                    name: k.clone(),
                    accepted: cl.params.iter().map(|p| p.name.name.clone()).collect(),
                },
                span,
            );
        }
        let prev_module = std::mem::replace(&mut ev.current_module, cl.module_key.clone());
        self.depth += 1;
        let result = self.inline_body(ev, name, cl, pos, named, span);
        self.depth -= 1;
        ev.current_module = prev_module;
        result
    }

    fn inline_body(
        &mut self,
        ev: &mut Evaluator,
        name: &str,
        cl: &ClosureVal,
        mut pos: Vec<Sym>,
        mut named: BTreeMap<String, Sym>,
        span: ByteSpan,
    ) -> Result<Sym, String> {
        let mut env: Env = cl
            .captured
            .visible()
            .into_iter()
            .map(|(k, v)| (k.to_owned(), Sym::Val(v.clone())))
            .collect();
        pos.reverse();
        for p in cl.params.iter() {
            let v = match named.remove(&p.name.name) {
                Some(v) => v,
                None => match pos.pop() {
                    Some(v) => v,
                    None => match &p.default {
                        Some(def) => self.expr(ev, def, &env)?,
                        None => {
                            return self.err(
                                ev,
                                EvalErrorKind::MissingArgument {
                                    callee: name.to_owned(),
                                    name: p.name.name.clone(),
                                },
                                span,
                            );
                        }
                    },
                },
            };
            if let Some(kind) = self.mismatch(&p.name.name, p.ty.as_ref(), &v) {
                return self.err(ev, kind, span);
            }
            env.insert(p.name.name.clone(), v);
        }
        let result = match &cl.body {
            ClosureBody::Expr(e) => self.expr(ev, e, &env)?,
            ClosureBody::Block { stmts, tail } => self.block(ev, stmts, tail.as_deref(), &env)?,
        };
        let returned = format!("{name}(...)");
        if let Some(kind) = self.mismatch(&returned, cl.return_ty.as_ref(), &result) {
            return self.err(ev, kind, span);
        }
        Ok(result)
    }

    /// A type annotation `ty` that `v` does not meet. A per-note number is checked by its
    /// unit; other per-note values are not checked.
    fn mismatch(
        &self,
        name: &str,
        ty: Option<&muz_syntax::TypeRef>,
        v: &Sym,
    ) -> Option<EvalErrorKind> {
        let probe = match v {
            Sym::Val(v) => v.clone(),
            Sym::Num { dim, .. } => Value::quantity(0.0, *dim),
            Sym::Index(_) => Value::num(0.0),
            Sym::Bool(_) => Value::Bool(false),
            _ => return None,
        };
        annotation_mismatch(name, ty, &probe)
    }

    fn builtin(
        &mut self,
        ev: &mut Evaluator,
        name: &str,
        pos: Vec<Sym>,
        named: BTreeMap<String, Sym>,
        span: ByteSpan,
    ) -> Result<Sym, String> {
        if EFFECTFUL.contains(&name) {
            return self.fail(
                ev,
                FnReason::Impure {
                    call: name.to_owned(),
                },
                span,
            );
        }
        let per_note = |this: &Self, ev: &mut Evaluator| {
            this.fail::<Sym>(
                ev,
                FnReason::PerNoteCall {
                    call: name.to_owned(),
                },
                span,
            )
        };
        if !named.is_empty() {
            return per_note(self, ev);
        }
        if name == "len" && matches!(pos.as_slice(), [Sym::Notes]) {
            return Ok(Sym::Num {
                node: self.node(FnNode::Count),
                dim: DimHint::None,
            });
        }
        let mut nums = Vec::with_capacity(pos.len());
        for p in &pos {
            match self.num(p) {
                Some(n) => nums.push(n),
                None => return per_note(self, ev),
            }
        }
        let plain = |node| Sym::Num {
            node,
            dim: DimHint::None,
        };
        // Functions of a pure number take a plain number or a ratio, as the evaluator does.
        let pure_number = matches!(
            name,
            "sin"
                | "cos"
                | "tan"
                | "atan"
                | "atan2"
                | "tanh"
                | "exp"
                | "exp2"
                | "log"
                | "ln"
                | "log2"
                | "sqrt"
                | "pow"
        );
        if pure_number {
            for (i, (_, dim)) in nums.iter().enumerate() {
                if !matches!(dim, DimHint::None | DimHint::Ratio) {
                    return self.err(
                        ev,
                        EvalErrorKind::ArgumentUnit {
                            callee: name.to_owned(),
                            name: format!("argument {}", i + 1),
                            expected: "a plain number or a ratio (`%`)",
                            found: dim.label(),
                        },
                        span,
                    );
                }
            }
        }
        let arity = |n: usize, this: &Self, ev: &mut Evaluator| -> Result<(), String> {
            if nums.len() == n {
                Ok(())
            } else {
                this.err(
                    ev,
                    EvalErrorKind::ArgumentType {
                        callee: name.to_owned(),
                        name: "arguments".to_owned(),
                        expected: if n == 1 { "one number" } else { "numbers" },
                        found: "the wrong number of arguments",
                    },
                    span,
                )
            }
        };
        let unary_op = match name {
            "sin" => Some(FnUnary::Sin),
            "cos" => Some(FnUnary::Cos),
            "tan" => Some(FnUnary::Tan),
            "atan" => Some(FnUnary::Atan),
            "tanh" => Some(FnUnary::Tanh),
            _ => None,
        };
        if let Some(op) = unary_op {
            arity(1, self, ev)?;
            return Ok(plain(self.unary(op, nums[0].0)));
        }
        match name {
            "min" | "max" if !nums.is_empty() => {
                let function = if name == "min" { "min" } else { "max" };
                let op = if name == "min" {
                    FnBinary::Min
                } else {
                    FnBinary::Max
                };
                let (mut acc, mut dim) = nums[0];
                for &(x, d) in &nums[1..] {
                    acc = self.binary(op, acc, x);
                    dim = ev.common_dim(function, dim, d).inspect_err(|m| {
                        ev.locate_error(m, span);
                    })?;
                }
                Ok(Sym::Num { node: acc, dim })
            }
            "abs" => {
                arity(1, self, ev)?;
                let (x, dim) = nums[0];
                Ok(Sym::Num {
                    node: self.unary(FnUnary::Abs, x),
                    dim,
                })
            }
            "clamp" => {
                arity(3, self, ev)?;
                let [(x, dx), (lo, dlo), (hi, dhi)] = [nums[0], nums[1], nums[2]];
                let locate = |ev: &mut Evaluator, m: String| {
                    ev.locate_error(&m, span);
                    m
                };
                let bounds = ev
                    .common_dim("clamp", dlo, dhi)
                    .map_err(|m| locate(ev, m))?;
                let dim = ev
                    .common_dim("clamp", dx, bounds)
                    .map_err(|m| locate(ev, m))?;
                match (&pos[1], &pos[2]) {
                    (Sym::Val(l), Sym::Val(h)) => {
                        let (l, h) = (l.as_f64().unwrap_or(0.0), h.as_f64().unwrap_or(1.0));
                        if l > h || l.is_nan() || h.is_nan() {
                            return self.err(ev, EvalErrorKind::ClampBounds { lo: l, hi: h }, span);
                        }
                    }
                    _ => {
                        let crossed = self.binary(FnBinary::Gt, lo, hi);
                        let lo_nan = self.is_nan(lo);
                        let hi_nan = self.is_nan(hi);
                        let nan = self.or(lo_nan, hi_nan);
                        let bad = self.or(crossed, nan);
                        self.fault(bad, FnFault::ClampBounds);
                    }
                }
                let below = self.binary(FnBinary::Lt, x, lo);
                let above = self.binary(FnBinary::Gt, x, hi);
                let upper = self.node(FnNode::Select(above, hi, x));
                Ok(Sym::Num {
                    node: self.node(FnNode::Select(below, lo, upper)),
                    dim,
                })
            }
            "floor" | "ceil" | "round" => {
                arity(1, self, ev)?;
                let (x, dim) = nums[0];
                let op = match name {
                    "floor" => FnUnary::Floor,
                    "ceil" => FnUnary::Ceil,
                    _ => FnUnary::Round,
                };
                // Score time rounds in beats, not ticks.
                let node = if dim == DimHint::Ticks {
                    let scale = self.constant(CANONICAL_PPQ as f64);
                    let beats = self.binary(FnBinary::Div, x, scale);
                    let r = self.unary(op, beats);
                    self.binary(FnBinary::Mul, r, scale)
                } else {
                    self.unary(op, x)
                };
                Ok(Sym::Num { node, dim })
            }
            // The magnitude in the unit the value is written in: score time
            // in beats, never raw ticks.
            "float" | "num" | "int" => {
                arity(1, self, ev)?;
                let (x, dim) = nums[0];
                let x = if dim == DimHint::Ticks {
                    let scale = self.constant(CANONICAL_PPQ as f64);
                    self.binary(FnBinary::Div, x, scale)
                } else {
                    x
                };
                Ok(plain(if name == "int" {
                    self.unary(FnUnary::Trunc, x)
                } else {
                    x
                }))
            }
            "sqrt" => {
                arity(1, self, ev)?;
                let x = nums[0].0;
                let zero = self.constant(0.0);
                let neg = self.binary(FnBinary::Lt, x, zero);
                let nan = self.is_nan(x);
                let bad = self.or(neg, nan);
                self.fault(bad, FnFault::SqrtOfNegative);
                Ok(plain(self.unary(FnUnary::Sqrt, x)))
            }
            "log" | "ln" | "log2" => {
                arity(1, self, ev)?;
                let x = nums[0].0;
                let zero = self.constant(0.0);
                let non_positive = self.binary(FnBinary::Le, x, zero);
                let nan = self.is_nan(x);
                let bad = self.or(non_positive, nan);
                self.fault(bad, FnFault::LogOfNonPositive);
                let op = if name == "log2" {
                    FnUnary::Log2
                } else {
                    FnUnary::Ln
                };
                Ok(plain(self.unary(op, x)))
            }
            "exp" | "exp2" => {
                arity(1, self, ev)?;
                let x = nums[0].0;
                let op = if name == "exp" {
                    FnUnary::Exp
                } else {
                    FnUnary::Exp2
                };
                let result = self.unary(op, x);
                self.overflow(x, result);
                Ok(plain(result))
            }
            "pow" => {
                arity(2, self, ev)?;
                let (a, b) = (nums[0].0, nums[1].0);
                let result = self.binary(FnBinary::Pow, a, b);
                let nan = self.is_nan(result);
                let a_nan = self.is_nan(a);
                let b_nan = self.is_nan(b);
                let inputs_nan = self.or(a_nan, b_nan);
                let inputs_ok = self.unary(FnUnary::Not, inputs_nan);
                let domain = self.and(nan, inputs_ok);
                self.fault(domain, FnFault::PowDomain);
                self.overflow(a, result);
                Ok(plain(result))
            }
            "atan2" => {
                arity(2, self, ev)?;
                Ok(plain(self.binary(FnBinary::Atan2, nums[0].0, nums[1].0)))
            }
            "mod" => {
                arity(2, self, ev)?;
                let ((a, da), (b, db)) = (nums[0], nums[1]);
                let Some(dim) = super::arithmetic_dim(BinaryOp::Mod, da, db) else {
                    return self.err(
                        ev,
                        EvalErrorKind::DimensionMismatch {
                            function: "%",
                            lhs: da.label(),
                            rhs: db.label(),
                        },
                        span,
                    );
                };
                let abs = self.unary(FnUnary::Abs, b);
                let tiny = self.constant(1e-15);
                let zero = self.binary(FnBinary::Le, abs, tiny);
                self.fault(zero, FnFault::ModuloByZero);
                Ok(Sym::Num {
                    node: self.binary(FnBinary::Rem, a, b),
                    dim,
                })
            }
            _ => per_note(self, ev),
        }
    }

    /// A fault when `result` is not finite although `input` is, as the evaluator reports
    /// an overflow.
    fn overflow(&mut self, input: u32, result: u32) {
        let bad = self.not_finite(result);
        let input_bad = self.not_finite(input);
        let input_ok = self.unary(FnUnary::Not, input_bad);
        let overflow = self.and(bad, input_ok);
        self.fault(overflow, FnFault::Overflow);
    }

    /// Turns the function's result into column writes.
    fn finish(
        mut self,
        ev: &mut Evaluator,
        result: Sym,
        span: ByteSpan,
    ) -> Result<PerformFn, String> {
        let kind = result.kind();
        let fields = match result {
            Sym::Note(0) => BTreeMap::new(),
            other => match self.as_record(ev, other) {
                Some(fields) => fields,
                None => return self.fail(ev, FnReason::NotARecord { found: kind }, span),
            },
        };
        let mut writes = Vec::new();
        for (key, value) in fields {
            let Some(v) = view(&key) else {
                let candidates = super::nearest_names(&key, FIELDS.iter().copied());
                return self.fail(
                    ev,
                    FnReason::UnknownField {
                        field: key,
                        candidates,
                    },
                    span,
                );
            };
            let unchanged = self.note_field(ev, 0, &key, span)?;
            let View::Column(field, _) = v else {
                // `dur` and `tied` cannot change.
                if !self.same(&value, &unchanged) {
                    return self.fail(ev, FnReason::ReadOnlyField { field: key }, span);
                }
                continue;
            };
            if !field.is_writable() {
                if !self.same(&value, &unchanged) {
                    return self.fail(ev, FnReason::ReadOnlyField { field: key }, span);
                }
                continue;
            }
            let (accepted, expected): (&[DimHint], &'static str) = match field {
                NoteField::Onset | NoteField::Release => (
                    &[DimHint::Seconds],
                    "a time (`ms`, `s`) or a plain number of seconds",
                ),
                NoteField::Pitch => (&[DimHint::Pitch], "a pitch or a plain MIDI note number"),
                _ => (
                    &[DimHint::Ratio],
                    "a ratio (`%`) or a plain number from 0 to 1",
                ),
            };
            let Some((node, dim)) = self.num(&value) else {
                return self.fail(
                    ev,
                    FnReason::FieldUnit {
                        field: field.name(),
                        expected,
                        found: value.kind(),
                    },
                    span,
                );
            };
            if dim != DimHint::None && !accepted.contains(&dim) {
                return self.fail(
                    ev,
                    FnReason::FieldUnit {
                        field: field.name(),
                        expected,
                        found: dim.label(),
                    },
                    span,
                );
            }
            if self.same(&value, &unchanged) {
                continue;
            }
            writes.push((field, node));
        }
        self.path = None;
        for &(field, node) in &writes {
            let bad = self.not_finite(node);
            self.fault(bad, FnFault::NotFinite(field));
            if field == NoteField::Velocity {
                let zero = self.constant(0.0);
                let one = self.constant(1.0);
                let low = self.binary(FnBinary::Lt, node, zero);
                let high = self.binary(FnBinary::Gt, node, one);
                let out = self.or(low, high);
                self.fault(out, FnFault::VelocityRange);
            }
        }
        let written = |f: NoteField| writes.iter().find(|w| w.0 == f).map(|w| w.1);
        if written(NoteField::Onset).is_some() || written(NoteField::Release).is_some() {
            let onset = written(NoteField::Onset).unwrap_or_else(|| self.load(NoteField::Onset, 0));
            let release =
                written(NoteField::Release).unwrap_or_else(|| self.load(NoteField::Release, 0));
            let inverted = self.binary(FnBinary::Lt, release, onset);
            self.fault(inverted, FnFault::ReleaseBeforeOnset);
        }
        let lowered = PerformFn {
            name: self.function.clone(),
            nodes: self.nodes,
            faults: self.faults,
            writes,
        };
        if lowered.nodes.len() > MAX_PERFORM_NODES || lowered.registers().is_none() {
            let kind = EvalErrorKind::PerformFn(PerformFnError {
                function: lowered.name,
                reason: FnReason::TooLarge,
            });
            let message = ev.fail::<()>(kind).unwrap_err();
            ev.locate_error(&message, span);
            return Err(message);
        }
        Ok(lowered)
    }

    /// Whether two values are the same per-note value (the same node, thanks to sharing).
    fn same(&mut self, a: &Sym, b: &Sym) -> bool {
        match (self.num(a), self.num(b)) {
            (Some((x, _)), Some((y, _))) => x == y,
            _ => false,
        }
    }
}

impl Evaluator {
    /// Lowers `function`, written in `with` position under `name` at `span`, to a
    /// performance modifier. A function that is not pure, reads neighbours at no fixed
    /// distance, or does not return a note change is an error naming the reason.
    pub(super) fn lower_perform_fn(
        &mut self,
        name: &str,
        function: &ClosureVal,
        span: ByteSpan,
    ) -> Result<PerformFn, String> {
        let mut lowering = Lowering {
            function: name.to_owned(),
            nodes: Vec::new(),
            memo: HashMap::new(),
            faults: Vec::new(),
            path: None,
            depth: 0,
        };
        let params = &function.params;
        if params.is_empty() || params.len() > 3 || params[1..].iter().any(|p| p.default.is_some())
        {
            let found = params.len();
            return lowering.fail(self, FnReason::Arity { found }, span);
        }
        if let Some(call) = effectful_call(&function.body) {
            return lowering.fail(self, FnReason::Impure { call }, span);
        }
        let mut env: Env = function
            .captured
            .visible()
            .into_iter()
            .map(|(k, v)| (k.to_owned(), Sym::Val(v.clone())))
            .collect();
        for (p, sym) in params.iter().zip([Sym::Note(0), Sym::Index(0), Sym::Notes]) {
            env.insert(p.name.name.clone(), sym);
        }
        let prev_module = std::mem::replace(&mut self.current_module, function.module_key.clone());
        let result = match &function.body {
            ClosureBody::Expr(e) => lowering.expr(self, e, &env),
            ClosureBody::Block { stmts, tail } => {
                lowering.block(self, stmts, tail.as_deref(), &env)
            }
        };
        self.current_module = prev_module;
        let result = result?;
        lowering.finish(self, result, span)
    }
}
