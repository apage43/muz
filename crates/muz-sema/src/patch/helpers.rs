//! Lexically scoped signal helpers. Arguments become existing instruction indices.
//! Expansion never copies a stateful operator or captures the caller's locals.
use super::*;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

const MAX_DEPTH: usize = 16;
const MAX_EXPRESSIONS: usize = 4096;

/// The transitive set of local functions read by a patch, including forward references.
#[derive(Clone, Debug, Default)]
pub struct SignalHelpers {
    definitions: BTreeMap<String, Arc<FnDecl>>,
    fingerprint: u64,
}

impl SignalHelpers {
    pub fn for_patch(items: &[Item], patch: &PatchDecl) -> Self {
        let functions: BTreeMap<_, _> = items
            .iter()
            .filter_map(|item| match item {
                Item::Fn(f) => Some((f.name.name.as_str(), f)),
                _ => None,
            })
            .collect();
        if functions.is_empty() {
            return Self::default();
        }
        let mut pending = referenced_roots(patch);
        let mut helpers = Self::default();
        let mut hash = DefaultHasher::new();
        while let Some(name) = pending.pop_first() {
            let Some(&decl) = functions.get(name.as_str()) else {
                continue;
            };
            if helpers.definitions.contains_key(&name) {
                continue;
            }
            // Anchoring at zero includes each definition's absolute locations.
            // A moved patch may reuse its body, a moved helper needs fresh spans.
            let fp = crate::hash::fingerprint_of("signal-helper", decl, 0);
            fp.semantic_hash.hash(&mut hash);
            fp.layout.hash(&mut hash);
            pending.extend(fp.reads);
            helpers.definitions.insert(name, Arc::new(decl.clone()));
        }
        if !helpers.definitions.is_empty() {
            helpers.fingerprint = hash.finish();
        }
        helpers
    }

    pub(super) fn defines(&self, name: &str) -> bool {
        self.definitions.contains_key(name)
    }

    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }
}

#[derive(Default)]
pub(super) struct Expansion {
    stack: Vec<(String, ByteSpan)>,
    expressions: usize,
    exhausted: bool,
    pub(super) definitions: BTreeMap<u16, ByteSpan>,
}

impl Expansion {
    pub(super) fn caller(&self) -> Option<ByteSpan> {
        self.stack.first().map(|frame| frame.1)
    }
}

impl PatchLowerer<'_> {
    fn rejected(&mut self, span: ByteSpan, message: impl Into<String>) -> (u16, DimType) {
        self.error(DiagCode::E0230, span, message);
        (0, DimType::Any)
    }

    /// Check before resolving any identifier or call in the patch's environment.
    pub(super) fn helper_expr(&mut self, expr: &Expr) -> Option<(u16, DimType)> {
        self.expansion.caller()?;
        if self.expansion.exhausted {
            return Some((0, DimType::Any));
        }
        self.expansion.expressions += 1;
        if self.expansion.expressions > MAX_EXPRESSIONS || self.ops.len() >= u16::MAX as usize {
            self.expansion.exhausted = true;
            return Some(self.rejected(expr.span,format!("signal helper expansion exceeds {MAX_EXPRESSIONS} expressions or the instruction limit")));
        }
        let issue = match &expr.kind {
            ExprKind::Ident(name) => {
                return Some(match self.env.get(name).copied() {
                    Some(value) => value,
                    None => self.rejected(
                        expr.span,
                        format!("pass `{name}` explicitly as a signal helper argument"),
                    ),
                });
            }
            ExprKind::Number { .. }
            | ExprKind::Bool(_)
            | ExprKind::PitchLit { .. }
            | ExprKind::Unary { .. }
            | ExprKind::Binary { .. } => return None,
            ExprKind::Call { callee, .. } => {
                let path = expr_dotted_name(callee).unwrap_or_default();
                if is_stateful_op(&path) {
                    self.error(DiagCode::E0210, expr.span, format!("stateful operator `{path}` in a signal helper. Bind it to a patch node and pass the result instead"));
                    return Some((0, DimType::Any));
                }
                if !self.env.contains_key(&path)
                    && (is_const_math(&path)
                        || path == "clip"
                        || self.extern_data.helpers.definitions.contains_key(&path))
                {
                    return None;
                }
                "a signal helper can only call named local helpers or stateless math operators"
            }
            _ => {
                "signal helpers require a fixed arithmetic expression. Pass all signal inputs as arguments"
            }
        };
        Some(self.rejected(expr.span, issue))
    }

    pub(super) fn inline_helper(
        &mut self,
        name: &str,
        args: &[CallArg],
        call: ByteSpan,
        ctx: StateContext,
    ) -> Option<(u16, DimType)> {
        let f = self.extern_data.helpers.definitions.get(name)?.clone();
        if self.expansion.exhausted {
            return Some((0, DimType::Any));
        }
        if self.expansion.stack.iter().any(|(n, _)| n == name) {
            return Some(self.rejected(call, format!("recursive signal helper `{name}`")));
        }
        if self.expansion.stack.len() >= MAX_DEPTH {
            return Some(self.rejected(
                call,
                format!("signal helper nesting exceeds {MAX_DEPTH} calls"),
            ));
        }
        if !f.body.is_empty() || f.tail.is_none() || f.params.iter().any(|p| p.default.is_some()) {
            self.error(DiagCode::E0230, f.span, format!("signal helper `{name}` requires one expression and explicit parameters without defaults"));
            return Some(self.rejected(call, format!("cannot inline `{name}` here")));
        }
        if args.len() != f.params.len() || args.iter().any(|arg| arg.name.is_some()) {
            return Some(self.rejected(
                call,
                format!(
                    "signal helper `{name}` takes {} positional arguments",
                    f.params.len()
                ),
            ));
        }
        // Evaluate once in caller order. Bind only the formals for the body.
        let mut locals = BTreeMap::new();
        for (arg, param) in args.iter().zip(&f.params) {
            let value = self.lower_expr(&arg.value, ctx.nested());
            if let Some(ty) = param.ty.as_ref() {
                let want = DimType::from_type_ref(ty);
                if !value.1.is_compatible_with(want) {
                    self.error(
                        DiagCode::E0202,
                        arg.span,
                        format!(
                            "argument `{}` to `{name}` expects {want}, found {}",
                            param.name.name, value.1
                        ),
                    );
                    self.error(
                        DiagCode::E0202,
                        param.span,
                        "signal helper parameter declared here",
                    );
                }
            }
            locals.insert(param.name.name.clone(), value);
        }
        let start = self.diagnostics.len();
        let parent = std::mem::replace(&mut self.env, locals);
        self.expansion.stack.push((name.to_owned(), call));
        let result = self.lower_expr(f.tail.as_ref().unwrap(), StateContext::PureOnly);
        if let Some(ty) = f.return_ty.as_ref() {
            let want = DimType::from_type_ref(ty);
            if !result.1.is_compatible_with(want) {
                self.error(
                    DiagCode::E0202,
                    f.span,
                    format!(
                        "signal helper `{name}` returns {}, expected {want}",
                        result.1
                    ),
                );
            }
        }
        self.expansion.stack.pop();
        self.env = parent;
        if let Some(error) = self.diagnostics.get(start) {
            self.error(
                error.code,
                call,
                format!("while expanding signal helper `{name}` here"),
            );
        }
        Some(result)
    }
}
