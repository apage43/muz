//! Compile-time lists: `range`, `map`, `sum` and `xs[i]` inside a patch, with the meaning
//! they have in score code. A list has a known length when the patch is compiled, and
//! `map` lowers its function once per element, so each element owns its operator state.
use super::*;

#[cfg(test)]
#[allow(non_snake_case)]
pub(super) mod W_patch_fold_cost;

/// Longest list a patch can hold, and the most instructions `map` may expand a patch to.
const MAX_ELEMENTS: usize = 256;
const MAX_OPS: usize = 8192;

/// One element: the instruction with its value, and the value itself when it is known.
#[derive(Clone)]
pub(super) struct Element {
    op: u16,
    dim: DimType,
    constant: Option<ConstVal>,
}

/// What `xs[i]` names: an element of a list of the patch, or a number of a module list.
enum Indexed<'e> {
    Local(&'e Element),
    Module((f64, DimType)),
}

impl Indexed<'_> {
    fn constant(&self) -> Option<ConstVal> {
        match *self {
            Self::Local(e) => e.constant.clone(),
            Self::Module((value, dim)) => Some(ConstVal::leaf(value, dim)),
        }
    }
}

/// A list's elements. `None` when they are not known: an error was reported, or the first
/// pass cannot see a module list.
pub(super) type Elements = Option<Vec<Element>>;

/// What a name meant before a `map` element bound it again.
#[derive(Default)]
pub(super) struct Binding {
    signal: Option<(u16, DimType)>,
    list: Option<Elements>,
    constant: Option<ConstVal>,
    table: Option<Expr>,
    delay: Option<(u16, u16, ByteSpan)>,
}

/// For a call that `map` can fold: the dimension its instructions have, and whether they
/// can give zero.
fn plain_call(callee: &Expr) -> Option<(DimType, bool)> {
    match expr_dotted_name(callee)?.as_str() {
        "pow" | "sqrt" => Some((DimType::Signal, true)),
        "exp" | "exp2" => Some((DimType::Signal, false)),
        "db_to_lin" => Some((DimType::Scalar, false)),
        "midi_to_hz" => Some((DimType::Hz, false)),
        _ => None,
    }
}

impl<'a> PatchLowerer<'a> {
    /// Whether `expr` is written as a list, so that a `node` or `let` binds all of it.
    pub(super) fn is_list(&self, expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::List(_) => true,
            ExprKind::Ident(name) if self.is_bound(name) => {
                matches!(self.env.get(name), Some((_, DimType::List)))
            }
            ExprKind::Ident(_) | ExprKind::Field { .. } => {
                matches!(self.module_list(expr), Some(Some(_)))
            }
            ExprKind::Call { callee, .. } => {
                expr_dotted_name(callee).is_some_and(|path| self.is_list_call(&path))
            }
            _ => false,
        }
    }

    fn is_list_call(&self, path: &str) -> bool {
        matches!(path, "map" | "range") && !self.extern_data.helpers.defines(path)
    }

    /// Notes that `name` is bound now, and what it named before.
    pub(super) fn log_binding(&mut self, name: &str) {
        let hidden = self.is_bound(name).then(|| Binding {
            signal: self.env.get(name).copied(),
            list: self.lists.get(name).cloned(),
            constant: self.local_consts.get(name).cloned(),
            table: self.local_table_exprs.get(name).cloned(),
            delay: self.node_delay_refs.get(name).copied(),
        });
        self.bound.push((name.to_owned(), hidden));
    }

    /// Ends the last binding of `name`, so that it names again what it did before.
    fn unbind(&mut self, name: &str, hidden: Option<Binding>) {
        fn restore<T>(map: &mut BTreeMap<String, T>, name: &str, old: Option<T>) -> Option<T> {
            match old {
                Some(old) => map.insert(name.to_owned(), old),
                None => map.remove(name),
            }
        }
        let hidden = hidden.unwrap_or_default();
        let outer_delay = hidden.delay;
        restore(&mut self.env, name, hidden.signal);
        restore(&mut self.lists, name, hidden.list);
        restore(&mut self.local_consts, name, hidden.constant);
        restore(&mut self.local_table_exprs, name, hidden.table);
        let delay = restore(&mut self.node_delay_refs, name, outer_delay);
        if let Some(delay) = delay.filter(|_| delay != outer_delay) {
            self.element_delays.push((name.to_owned(), delay));
        }
    }

    pub(super) fn bind_list(&mut self, ident: &Ident, elements: Elements) {
        // The instruction stands in for the name only until a read of it is reported.
        self.bind_name(ident, 0, DimType::List);
        self.lists.insert(ident.name.clone(), elements);
    }

    /// The first pass reads a name it cannot see as a signal, but it may name a module list.
    pub(super) fn record_unseen_list(&mut self, name: &str, value: &Expr) {
        let alias = matches!(&value.kind, ExprKind::Ident(n) if self.lists.contains_key(n));
        if alias || self.module_list(value).is_some() {
            self.lists.insert(name.to_owned(), None);
        }
    }

    pub(super) fn list_error(&mut self, op: &str, detail: impl Into<String>, span: ByteSpan) {
        self.report(
            PatchErrorKind::ListArgument {
                op: op.to_owned(),
                detail: detail.into(),
            },
            span,
        );
    }

    /// The operands of `op`, which takes `min` to `max` positional ones.
    fn list_args<'e>(
        &mut self,
        op: &str,
        args: &'e [CallArg],
        (min, max): (usize, usize),
        span: ByteSpan,
    ) -> Option<Vec<&'e Expr>> {
        if args.iter().any(|a| a.name.is_some()) || !(min..=max).contains(&args.len()) {
            let form = match op {
                "range" => "`range(end)` or `range(start, end[, step])`",
                "map" => "`map(list, fn(x) => ...)`",
                _ => "`sum(list)`",
            };
            self.list_error(op, format!("write {form}"), span);
            return None;
        }
        Some(args.iter().map(|a| &a.value).collect())
    }

    pub(super) fn lower_list(&mut self, expr: &Expr, ctx: StateContext) -> Elements {
        let outer = std::mem::replace(&mut self.cur_span, expr.span);
        let mut elements = self.lower_list_here(expr, ctx);
        self.cur_span = outer;
        if elements.is_some() && self.expanded_too_far(expr.span) {
            elements = None;
        }
        elements
    }

    fn expanded_too_far(&mut self, span: ByteSpan) -> bool {
        let too_far = self.ops.len().max(self.map_elements) > MAX_OPS;
        // Reported by the list that passes the limit, not by every later one.
        if too_far && !std::mem::replace(&mut self.expansion_reported, true) {
            let detail =
                format!("the patch expands to more than {MAX_OPS} instructions or elements");
            self.list_error("map", detail, span);
        }
        too_far
    }

    fn lower_list_here(&mut self, expr: &Expr, ctx: StateContext) -> Elements {
        match &expr.kind {
            ExprKind::List(items) => {
                if items.len() > MAX_ELEMENTS {
                    let detail = format!("a patch list holds at most {MAX_ELEMENTS} elements");
                    self.list_error("[...]", detail, expr.span);
                    return None;
                }
                return Some(items.iter().map(|x| self.element(x, ctx)).collect());
            }
            ExprKind::Call { callee, args } => {
                let path = expr_dotted_name(callee).unwrap_or_default();
                if self.is_list_call(&path) {
                    return if path == "map" {
                        self.lower_map(args, expr.span, ctx)
                    } else {
                        self.lower_range(args, expr.span)
                    };
                }
            }
            ExprKind::Ident(_) | ExprKind::Field { .. } => {
                let name = expr_dotted_name(expr).unwrap_or_default();
                if let Some(elements) = self.lists.get(&name) {
                    return elements.clone();
                }
                match self.module_list(expr) {
                    Some(Some(numbers)) if numbers.len() > MAX_ELEMENTS => {
                        let detail = format!("a patch list holds at most {MAX_ELEMENTS} elements");
                        self.list_error(&name, detail, expr.span);
                        return None;
                    }
                    Some(Some(numbers)) => {
                        let constants = numbers.iter().map(|&(v, d)| ConstVal::leaf(v, d));
                        return Some(constants.map(|c| self.constant(c)).collect());
                    }
                    Some(None) => return None,
                    None => {}
                }
            }
            _ => {}
        }
        let detail = "expected a list: `range(...)`, `map(...)`, `[a, b, ...]`, \
                      a list `node` or `let`, or a module list of numbers";
        let name = expr_dotted_name(expr).unwrap_or_else(|| expr_kind_label(&expr.kind).to_owned());
        self.list_error(&name, detail, expr.span);
        None
    }

    /// The module list of numbers `expr` names, if it names one. `Some(None)` when this
    /// pass cannot see what the name is.
    fn module_list(&self, expr: &Expr) -> Option<Option<&'a Vec<(f64, DimType)>>> {
        let name = expr_dotted_name(expr)?;
        if self.is_bound(&name) {
            return None;
        }
        if let Some(numbers) = self.extern_data.number_lists.get(&name) {
            return Some(Some(numbers));
        }
        let list = matches!(
            self.global_consts.get(&name),
            Some((_, DimType::List | DimType::Any))
        );
        let unseen = !self.extern_data.complete && (list || self.unseen_import_path(expr));
        unseen.then_some(None)
    }

    fn constant(&mut self, c: ConstVal) -> Element {
        Element {
            op: self.push_op(PatchOp::Const(c.value as f32)),
            dim: c.dim,
            constant: Some(c),
        }
    }

    fn element(&mut self, expr: &Expr, ctx: StateContext) -> Element {
        let (op, dim) = self.lower_expr(expr, ctx.nested());
        Element {
            op,
            dim,
            constant: self.const_eval(expr).ok(),
        }
    }

    fn lower_range(&mut self, args: &[CallArg], span: ByteSpan) -> Elements {
        let args = self.list_args("range", args, (1, 3), span)?;
        let mut bounds = Vec::with_capacity(args.len());
        for arg in args {
            let (value, dim) = self.const_value(arg);
            if dim == DimType::Any || value.is_nan() {
                return None;
            }
            if dim != DimType::Scalar || value.fract() != 0.0 || value.abs() > 1e9 {
                self.list_error("range", "bounds and step are whole plain numbers", arg.span);
                return None;
            }
            bounds.push(value as i64);
        }
        let (start, end, step) = match bounds[..] {
            [end] => (0, end, 1),
            [start, end] => (start, end, 1),
            [start, end, step, ..] => (start, end, step),
            [] => unreachable!("`range` has at least one argument"),
        };
        if step == 0 {
            self.list_error("range", "the step is zero", span);
            return None;
        }
        let count = ((end - start) as f64 / step as f64).ceil().max(0.0) as usize;
        if count > MAX_ELEMENTS {
            let detail = format!("{count} elements; a patch list holds at most {MAX_ELEMENTS}");
            self.list_error("range", detail, span);
            return None;
        }
        let values = (0..count as i64).map(|k| (start + k * step) as f64);
        Some(
            values
                .map(|v| self.constant(ConstVal::leaf(v, DimType::Scalar)))
                .collect(),
        )
    }

    fn lower_map(&mut self, args: &[CallArg], span: ByteSpan, ctx: StateContext) -> Elements {
        let args = self.list_args("map", args, (2, 2), span)?;
        let ExprKind::Lambda { params, body } = &args[1].kind else {
            let detail = "the second argument is a function written here: `fn(x) => ...`";
            self.list_error("map", detail, args[1].span);
            return None;
        };
        let [param] = &params[..] else {
            let detail = format!("the function takes one element, not {}", params.len());
            self.list_error("map", detail, args[1].span);
            return None;
        };
        let elements = self.lower_list(args[0], ctx)?;
        let ty = param.ty.as_ref().map(DimType::from_type_ref);
        let mut mapped = Vec::with_capacity(elements.len());
        for (k, element) in elements.into_iter().enumerate() {
            let errors = self.diagnostics.len();
            if let Some(ty) = ty.filter(|&ty| !element.dim.is_compatible_with(ty)) {
                let detail = format!("`{}` takes {ty}, found {}", param.name.name, element.dim);
                self.error(DiagCode::E0202, param.name.span, detail);
            }
            let outer_names = self.bound.len();
            self.map_depth += 1;
            self.map_elements += 1;
            self.unfolded = None;
            self.bind_name(&param.name, element.op, element.dim);
            if let Some(c) = element.constant {
                self.local_consts.insert(param.name.name.clone(), c);
            }
            let value = self.lower_map_body(body, ctx);
            self.map_depth -= 1;
            // Names bound for one element end with it; its delays are still checked.
            for (name, hidden) in self.bound.split_off(outer_names).into_iter().rev() {
                self.unbind(&name, hidden);
            }
            mapped.push(value);
            if let Some(first) = self.diagnostics.get_mut(errors) {
                // Later elements would mostly repeat the errors of this one.
                if k > 0 {
                    first.message += &format!(" (in element {k} of `map`)");
                }
                return None;
            }
            if self.expanded_too_far(span) {
                return None;
            }
        }
        Some(mapped)
    }

    fn lower_map_body(&mut self, body: &Expr, ctx: StateContext) -> Element {
        let ExprKind::Block { stmts, tail } = &body.kind else {
            return self.element(body, ctx);
        };
        let tables = collect_table_only_let_indices(stmts, tail.as_deref());
        for (k, stmt) in stmts.iter().enumerate() {
            match stmt {
                Stmt::Node(ns) if !ctx.allows_stateful() => self.error(
                    DiagCode::E0210,
                    ns.span,
                    "a `map` with `node`s inside keeps state; bind it to a `node`, not a `let`",
                ),
                Stmt::Let(ld)
                    if tables.contains(&k) && matches!(ld.value.kind, ExprKind::Call { .. }) =>
                {
                    let detail = "bind a computed table outside `map`; every element reads it";
                    self.list_error("map", detail, ld.value.span);
                }
                Stmt::Out(_, span) | Stmt::Return(_, span) => {
                    let detail = "end the function with the element's value, without a keyword";
                    self.list_error("map", detail, *span);
                }
                stmt => self.lower_stmt(stmt, tables.contains(&k)),
            }
        }
        match tail {
            Some(value) if !value.is_patch_statement_call() => self.element(value, ctx),
            _ => {
                let detail = "the function ends without a value for the element";
                self.list_error("map", detail, body.span);
                self.constant(ConstVal::leaf(0.0, DimType::Any))
            }
        }
    }

    /// `sum(xs)`: adds like `+`, from the first element. An empty list sums to zero.
    pub(super) fn lower_sum(
        &mut self,
        args: &[CallArg],
        span: ByteSpan,
        ctx: StateContext,
    ) -> (u16, DimType) {
        let elements = self
            .list_args("sum", args, (1, 1), span)
            .and_then(|args| self.lower_list(args[0], ctx));
        let Some(elements) = elements else {
            return (self.push_op(PatchOp::Const(0.0)), DimType::Any);
        };
        let mut elements = elements.into_iter().map(|e| (e.op, e.dim));
        let Some(mut total) = elements.next() else {
            return (self.push_op(PatchOp::Const(0.0)), DimType::Scalar);
        };
        for (op, dim) in elements {
            match crate::quantities::arithmetic(BinaryOp::Add, total.1, dim) {
                Ok(dim) => total = (self.push_op(PatchOp::Add(total.0, op)), dim),
                Err(message) => {
                    self.report(PatchErrorKind::Dimension { message }, span);
                    return (total.0, DimType::Any);
                }
            }
        }
        total
    }

    /// The element `base[index]` names, with the parameters `index` reads. `None` when the
    /// list or the index is not known in this pass.
    fn indexed(
        &self,
        base: &Expr,
        index: &Expr,
    ) -> Result<Option<(Indexed<'_>, BTreeSet<String>)>, PatchError> {
        let err = |detail: String, span| PatchError {
            kind: PatchErrorKind::ListArgument {
                op: "xs[i]".to_owned(),
                detail,
            },
            span,
        };
        let local = match &base.kind {
            ExprKind::Ident(name) => self.lists.get(name),
            _ => None,
        };
        let module = self.module_list(base);
        if local.is_none() && module.is_none() {
            let detail = "indexing reads a list `node` or `let`, or a module list of numbers";
            return Err(err(detail.to_owned(), base.span));
        }
        let at = self.const_eval(index)?;
        let local = local.and_then(Option::as_ref);
        let module = module.flatten();
        let len = local.map(Vec::len).or(module.map(Vec::len));
        let Some(len) = len.filter(|_| !at.unknown) else {
            return Ok(None);
        };
        if at.dim != DimType::Scalar || at.value.fract() != 0.0 {
            return Err(err("a position is a whole number".to_owned(), index.span));
        }
        // A negative position counts from the end, as in score code.
        let k = if at.value < 0.0 {
            at.value + len as f64
        } else {
            at.value
        };
        if !(0.0..len as f64).contains(&k) {
            let detail = format!("position {} is outside a list of {len} elements", at.value);
            return Err(err(detail, index.span));
        }
        let k = k as usize;
        Ok(match (local, module) {
            (Some(elements), _) => Some((Indexed::Local(&elements[k]), at.params)),
            (None, Some(numbers)) => Some((Indexed::Module(numbers[k]), at.params)),
            (None, None) => None,
        })
    }

    pub(super) fn lower_index(&mut self, base: &Expr, index: &Expr) -> (u16, DimType) {
        match self.indexed(base, index) {
            Ok(Some((element, params))) => {
                let found = match element {
                    Indexed::Local(e) => Ok((e.op, e.dim)),
                    Indexed::Module(number) => Err(number),
                };
                self.compile_time_params.extend(params);
                return found.unwrap_or_else(|(value, dim)| {
                    (self.push_op(PatchOp::Const(value as f32)), dim)
                });
            }
            Ok(None) => {}
            Err(e) => self.report_err(e),
        }
        (self.push_op(PatchOp::Const(0.0)), DimType::Any)
    }

    pub(super) fn const_index(
        &self,
        base: &Expr,
        index: &Expr,
        span: ByteSpan,
    ) -> Result<ConstVal, PatchError> {
        match self.indexed(base, index)? {
            Some((element, params)) => match element.constant() {
                Some(mut c) => {
                    c.params.extend(params);
                    Ok(c)
                }
                None => Err(PatchError {
                    kind: PatchErrorKind::NotConstant {
                        what: "this list element".to_owned(),
                    },
                    span,
                }),
            },
            None => Ok(ConstVal::module_const(f64::NAN, DimType::Any)),
        }
    }

    /// The value of constant arithmetic that the engine does as it is written, with the
    /// dimension its instructions have. `None` leaves the instructions in place: near the
    /// engine's guards (division by nearly zero, the ends of `exp2` and `f32`), where
    /// cancellation leaves mostly rounding error, and for operators that the engine
    /// defines in its own way.
    /// `Err` is the innermost expression that is not such arithmetic.
    fn plain_constant(&self, expr: &Expr) -> Result<(ConstVal, DimType), ByteSpan> {
        let instruction = match &expr.kind {
            ExprKind::Number { .. } | ExprKind::PitchLit { .. } | ExprKind::Field { .. } => None,
            ExprKind::Ident(name) => self.env.get(name).copied(),
            ExprKind::Index { base, index } => match self.indexed(base, index) {
                Ok(Some((Indexed::Local(e), _))) => Some((e.op, e.dim)),
                Ok(Some((Indexed::Module(_), _))) => None,
                _ => return Err(expr.span),
            },
            ExprKind::Unary { op, .. } if *op != UnaryOp::Not => None,
            ExprKind::Binary {
                op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div,
                ..
            } => None,
            ExprKind::Call { callee, .. } if plain_call(callee).is_some() => None,
            _ => return Err(expr.span),
        };
        let mut operands = Vec::new();
        let mut unfolded = expr.span;
        let value = self.const_eval_from(expr, &mut |operand| {
            let (c, dim) = self.plain_constant(operand).map_err(|span| {
                unfolded = span;
                PatchError {
                    kind: PatchErrorKind::NotConstant {
                        what: String::new(),
                    },
                    span,
                }
            })?;
            operands.push((c.value.abs(), dim));
            Ok(c)
        });
        let Ok(c) = value else {
            return Err(unfolded);
        };
        // A bound name or element counts when its own instruction is the constant.
        let read = |(op, dim): (u16, DimType)| {
            matches!(self.ops[usize::from(op)], PatchOp::Const(x) if x == c.value as f32)
                .then_some(dim)
        };
        let (dim, zero, smallest) = match (&expr.kind, &operands[..]) {
            (ExprKind::Unary { .. }, &[(_, dim)]) => (Some(dim), true, 0.0),
            (ExprKind::Binary { op, .. }, &[(l, l_dim), (r, r_dim)]) => {
                let sum = matches!(op, BinaryOp::Add | BinaryOp::Sub);
                let dim = crate::quantities::arithmetic(*op, l_dim, r_dim).ok();
                (dim, true, if sum { l.max(r) * 1e-3 } else { 0.0 })
            }
            (ExprKind::Call { callee, .. }, _) => {
                let (dim, zero) = plain_call(callee).unzip();
                (dim, zero == Some(true), 0.0)
            }
            _ => (instruction.map_or(Some(c.dim), read), true, 0.0),
        };
        let size = c.value.abs();
        let plain = if size == 0.0 {
            zero
        } else {
            size >= smallest && (1e-20..1e20).contains(&size)
        };
        match dim {
            Some(dim) if plain && !c.unknown && c.params.is_empty() => Ok((c, dim)),
            _ => Err(expr.span),
        }
    }

    /// Inside `map`, arithmetic on constants alone is done here, not on every sample: a
    /// band's frequency and gain follow from its element.
    pub(super) fn folded(&mut self, expr: &Expr) -> Option<(u16, DimType)> {
        if self.map_depth == 0
            || self.expansion.caller().is_some()
            || !matches!(
                expr.kind,
                ExprKind::Unary { .. } | ExprKind::Binary { .. } | ExprKind::Call { .. }
            )
        {
            return None;
        }
        if self
            .unfolded
            .is_some_and(|e| expr.span.start <= e.start && e.end <= expr.span.end)
        {
            return None;
        }
        match self.plain_constant(expr) {
            Ok((c, dim)) => Some((self.push_op(PatchOp::Const(c.value as f32)), dim)),
            Err(span) => {
                self.unfolded = Some(span);
                None
            }
        }
    }
}
