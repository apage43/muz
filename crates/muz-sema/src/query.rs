//! Line-shift-invariant semantic query database (`QueryDb`), dimensional expression
//! checker, and static effect (`pure`, `asset`, `seed`) analyzer.

use crate::hash::{combine_hashes, hash_item, item_identity, module_def_id, structural_def_id};
use crate::patch::{CompiledPatch, compile_patch, expr_dotted_name};
use crate::types::{DimType, EffectSet, check_add_sub, check_div, check_mul, normalize_unit_value};
use muz_syntax::*;
use muz_types::{ByteSpan, DefId, Diagnostic, DiagnosticSeverity, SemanticHash, SourceSpanTable};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Default)]
pub struct ModuleSummary {
    pub module_id: DefId,
    pub semantic_hash: SemanticHash,
    pub spans: SourceSpanTable,
}

#[derive(Clone, Debug)]
pub struct DeclAnalysis {
    pub def_id: DefId,
    pub semantic_hash: SemanticHash,
    pub kind: String,
    pub name: String,
    pub dim_type: Option<DimType>,
    pub effects: EffectSet,
    pub patch: Option<CompiledPatch>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Clone, Debug)]
pub struct ModuleAnalysis {
    pub file: String,
    pub summary: ModuleSummary,
    pub cst: SyntaxNode,
    pub ast: SourceFile,
    pub decls: Vec<DeclAnalysis>,
    pub patches: BTreeMap<String, CompiledPatch>,
    pub assets: BTreeMap<String, String>,
    pub bindings: BTreeMap<String, (f64, DimType, EffectSet)>,
    pub fn_effects: BTreeMap<String, EffectSet>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Incremental, line-shift-invariant query database.
///
/// Byte spans live strictly inside `SourceSpanTable`; editing comments, blank lines,
/// or indentation above any declaration preserves `SemanticHash` and performs **0**
/// semantic re-evaluations.
#[derive(Clone, Debug, Default)]
pub struct QueryDb {
    sources: BTreeMap<String, String>,
    analyses: BTreeMap<String, ModuleAnalysis>,
    decl_cache: BTreeMap<(DefId, SemanticHash, SemanticHash), DeclAnalysis>,
    re_evals: u64,
}

impl QueryDb {
    pub fn new() -> Self {
        Self::default()
    }

    /// Total count of declaration-level semantic evaluations performed by this DB.
    pub fn re_eval_count(&self) -> u64 {
        self.re_evals
    }

    /// Sets or updates the source text for `file` and incrementally updates its analysis.
    pub fn set_source(
        &mut self,
        file: impl Into<String>,
        src: impl Into<String>,
    ) -> &ModuleAnalysis {
        let file = file.into();
        let src = src.into();
        self.sources.insert(file.clone(), src.clone());
        self.analyze_file(&file, &src);
        self.analyses.get(&file).expect("analysis inserted")
    }

    pub fn get_analysis(&self, file: &str) -> Option<&ModuleAnalysis> {
        self.analyses.get(file)
    }

    pub fn check_source_once(file: &str, src: &str) -> ModuleAnalysis {
        let mut db = Self::new();
        db.set_source(file, src).clone()
    }

    fn analyze_file(&mut self, file: &str, src: &str) {
        let parsed = parse(file, src);
        let module_id = module_def_id(file);

        // Compute stable structural `DefId`s, span table, and span-stripped item hashes.
        let mut spans = SourceSpanTable::default();
        let mut seen_counts: BTreeMap<(String, String), u32> = BTreeMap::new();
        let mut item_meta: Vec<(DefId, SemanticHash, &'static str, String)> =
            Vec::with_capacity(parsed.file.items.len());
        let mut item_hashes = Vec::with_capacity(parsed.file.items.len());

        for item in &parsed.file.items {
            let (kind, name) = item_identity(item);
            let occ = seen_counts
                .entry((kind.to_owned(), name.clone()))
                .and_modify(|c| *c += 1)
                .or_insert(0);
            let def_id = structural_def_id(file, kind, &name, *occ);
            let sh = hash_item(item);
            spans.spans.insert(def_id, item.span());
            item_meta.push((def_id, sh, kind, name));
            item_hashes.push(sh);
        }

        let module_hash = combine_hashes(&item_hashes);

        // Fast path: if module `SemanticHash` and parse-error status are unchanged,
        // update only CST/AST/SourceSpanTable with **0 semantic re-evaluations**!
        if parsed.diagnostics.is_empty() {
            if let Some(existing) = self.analyses.get_mut(file) {
                if existing.summary.semantic_hash == module_hash {
                    existing.summary.spans = spans;
                    existing.cst = parsed.cst;
                    existing.ast = parsed.file;
                    return;
                }
            }
        }

        // Collect module-header assets & global declarations environment.
        let mut assets = BTreeMap::new();
        let mut asset_names = BTreeSet::new();
        let mut bindings: BTreeMap<String, (f64, DimType, EffectSet)> = BTreeMap::new();
        let mut fn_effects: BTreeMap<String, EffectSet> = BTreeMap::new();
        let mut patches: BTreeMap<String, CompiledPatch> = BTreeMap::new();
        let mut decls = Vec::with_capacity(parsed.file.items.len());
        let mut all_diagnostics = parsed.diagnostics;

        // Pass 1: collect all module-header assets so forward refs work cleanly.
        for item in &parsed.file.items {
            if let Item::Asset(a) = item {
                assets.insert(a.name.name.clone(), a.path.clone());
                asset_names.insert(a.name.name.clone());
            }
        }

        // Track an incremental environment hash for declaration-level memoization.
        let mut env_hashes: Vec<SemanticHash> = Vec::new();

        for (item, (def_id, sh, kind, name)) in parsed.file.items.iter().zip(item_meta) {
            let env_hash = combine_hashes(&env_hashes);
            let cache_key = (def_id, sh, env_hash);

            let decl_analysis = if let Some(cached) = self.decl_cache.get(&cache_key) {
                cached.clone()
            } else {
                self.re_evals += 1;
                let fresh = evaluate_item(
                    file,
                    item,
                    def_id,
                    sh,
                    kind,
                    &name,
                    &asset_names,
                    &bindings,
                    &fn_effects,
                );
                self.decl_cache.insert(cache_key, fresh.clone());
                fresh
            };

            // Update rolling environment for downstream items.
            match item {
                Item::Let(ld) => {
                    // NaN: value not known in this pass (see `compile_patch`).
                    let val = eval_scalar_hint(&ld.value, &bindings).unwrap_or(f64::NAN);
                    let dim = decl_analysis.dim_type.unwrap_or(DimType::Any);
                    bindings.insert(ld.name.name.clone(), (val, dim, decl_analysis.effects));
                    env_hashes.push(sh);
                }
                Item::Fn(fd) => {
                    fn_effects.insert(fd.name.name.clone(), decl_analysis.effects);
                    env_hashes.push(sh);
                }
                Item::Asset(_) => {
                    env_hashes.push(sh);
                }
                Item::Patch(pd) => {
                    if let Some(cp) = &decl_analysis.patch {
                        patches.insert(pd.name.name.clone(), cp.clone());
                    }
                    env_hashes.push(sh);
                }
                _ => {}
            }

            all_diagnostics.extend(decl_analysis.diagnostics.clone());
            decls.push(decl_analysis);
        }

        let summary = ModuleSummary {
            module_id,
            semantic_hash: module_hash,
            spans,
        };
        let analysis = ModuleAnalysis {
            file: file.to_owned(),
            summary,
            cst: parsed.cst,
            ast: parsed.file,
            decls,
            patches,
            assets,
            bindings,
            fn_effects,
            diagnostics: all_diagnostics,
        };
        self.analyses.insert(file.to_owned(), analysis);
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_item(
    file: &str,
    item: &Item,
    def_id: DefId,
    semantic_hash: SemanticHash,
    kind: &str,
    name: &str,
    asset_names: &BTreeSet<String>,
    bindings: &BTreeMap<String, (f64, DimType, EffectSet)>,
    fn_effects: &BTreeMap<String, EffectSet>,
) -> DeclAnalysis {
    let mut diagnostics = Vec::new();
    let mut dim_type = None;
    let mut effects = EffectSet::PURE;
    let mut patch = None;

    let mut ctx = ExprChecker {
        file,
        asset_names,
        bindings,
        fn_effects,
        locals: BTreeMap::new(),
        diagnostics: &mut diagnostics,
    };

    match item {
        Item::Asset(_) => {
            effects.uses_asset = true;
            dim_type = Some(DimType::String);
        }
        Item::Let(ld) => {
            let (ty, eff) = ctx.check_expr(&ld.value);
            effects = eff;
            if let Some(ann) = &ld.ty {
                ctx.check_type_name(ann);
                let expected = DimType::from_type_ref(ann);
                if !ty.is_compatible_with(expected) {
                    ctx.error(
                        "E0202",
                        ld.value.span,
                        format!(
                            "type mismatch for `{}`: expected `{expected}`, found `{ty}`",
                            ld.name.name
                        ),
                    );
                }
                dim_type = Some(expected);
            } else {
                dim_type = Some(ty);
            }
        }
        Item::Fn(fd) => {
            for ty in fd
                .params
                .iter()
                .filter_map(|p| p.ty.as_ref())
                .chain(&fd.return_ty)
            {
                ctx.check_type_name(ty);
            }
            for p in &fd.params {
                let p_dim = p.ty.as_ref().map_or(DimType::Any, DimType::from_type_ref);
                if let Some(def) = &p.default {
                    let (d_ty, d_eff) = ctx.check_expr(def);
                    effects = effects.union(d_eff);
                    if !d_ty.is_compatible_with(p_dim) {
                        ctx.error(
                            "E0202",
                            def.span,
                            format!(
                                "default for parameter `{}` expects `{p_dim}`, found `{d_ty}`",
                                p.name.name
                            ),
                        );
                    }
                }
                ctx.locals
                    .insert(p.name.name.clone(), (p_dim, EffectSet::PURE));
            }
            for stmt in &fd.body {
                let eff = ctx.check_stmt(stmt);
                effects = effects.union(eff);
            }
            let ret_ty = if let Some(tail) = &fd.tail {
                let (ty, eff) = ctx.check_expr(tail);
                effects = effects.union(eff);
                ty
            } else {
                DimType::Any
            };
            if let Some(ann) = &fd.return_ty {
                let expected = DimType::from_type_ref(ann);
                if !ret_ty.is_compatible_with(expected) {
                    ctx.error(
                        "E0202",
                        fd.span,
                        format!(
                            "function `{}` return type mismatch: expected `{expected}`, found `{ret_ty}`",
                            fd.name.name
                        ),
                    );
                }
                dim_type = Some(expected);
            } else {
                dim_type = Some(ret_ty);
            }
        }
        Item::Patch(pd) => {
            for ty in pd.params.iter().filter_map(|p| p.ty.as_ref()) {
                ctx.check_type_name(ty);
            }
            let global_consts: BTreeMap<String, (f64, DimType)> = bindings
                .iter()
                .map(|(k, &(v, d, _))| (k.clone(), (v, d)))
                .collect();
            let compiled = compile_patch(file, pd, asset_names, &global_consts, &mut diagnostics);
            patch = Some(compiled);
            dim_type = Some(DimType::Device);
        }
        Item::Pickup(p) => {
            let (_, eff) = ctx.check_expr(&p.duration);
            effects = eff;
            dim_type = Some(DimType::ScoreTick);
        }
        Item::Tail(t) => {
            let (_, eff) = ctx.check_expr(&t.duration);
            effects = eff;
            dim_type = Some(DimType::Seconds);
        }
        Item::Part(p) => {
            effects = ctx.check_part_body(&p.body);
            if let Some(pe) = &p.pattern_expr {
                let (_, e) = ctx.check_expr(pe);
                effects = effects.union(e);
            }
        }
        Item::Override(ov) => {
            effects = ctx.check_part_body(&ov.body);
        }
        Item::Track(tr) => {
            let (_, e1) = ctx.check_expr(&tr.device);
            effects = effects.union(e1);
            for ins in &tr.inserts {
                let (_, ei) = ctx.check_expr(ins);
                effects = effects.union(ei);
            }
            if let Some(g) = &tr.gain_db {
                effects = effects.union(ctx.check_expr(g).1);
            }
            if let Some(p) = &tr.pan {
                effects = effects.union(ctx.check_expr(p).1);
            }
            if let Some(s) = &tr.sends {
                effects = effects.union(ctx.check_expr(s).1);
            }
        }
        Item::Bus(b) => {
            for ins in &b.inserts {
                let (_, ei) = ctx.check_expr(ins);
                effects = effects.union(ei);
            }
            if let Some(g) = &b.gain_db {
                effects = effects.union(ctx.check_expr(g).1);
            }
            if let Some(p) = &b.pan {
                effects = effects.union(ctx.check_expr(p).1);
            }
            if let Some(s) = &b.sends {
                effects = effects.union(ctx.check_expr(s).1);
            }
        }
        Item::Automate(auto) => match &auto.body {
            AutomateBody::Ramp { from, to, .. } => {
                let (t_from, e1) = ctx.check_expr(from);
                let (t_to, e2) = ctx.check_expr(to);
                effects = e1.union(e2);
                if !t_from.is_compatible_with(t_to) && !t_to.is_compatible_with(t_from) {
                    ctx.error(
                        "E0201",
                        auto.span,
                        format!(
                            "automation ramp endpoints have incompatible dimensions `{t_from}` and `{t_to}`"
                        ),
                    );
                }
                dim_type = Some(t_from);
            }
            AutomateBody::Curve(c) => {
                let (tc, ec) = ctx.check_expr(c);
                effects = ec;
                dim_type = Some(tc);
            }
        },
        Item::Mute(m) => {
            let (tw, ew) = ctx.check_expr(&m.window);
            effects = ew;
            dim_type = Some(tw);
        }
        Item::Check(c) => match &c.kind {
            CheckKind::Rules { rules, .. } => {
                for rule in rules {
                    for arg in &rule.args {
                        let (_, eff) = ctx.check_expr(&arg.value);
                        effects = effects.union(eff);
                    }
                }
            }
            CheckKind::Assert { expr, .. } => {
                let (_, eff) = ctx.check_expr(expr);
                effects = eff;
                dim_type = Some(DimType::Bool);
            }
        },
        _ => {}
    }

    DeclAnalysis {
        def_id,
        semantic_hash,
        kind: kind.to_owned(),
        name: name.to_owned(),
        dim_type,
        effects,
        patch,
        diagnostics,
    }
}

struct ExprChecker<'a> {
    file: &'a str,
    asset_names: &'a BTreeSet<String>,
    bindings: &'a BTreeMap<String, (f64, DimType, EffectSet)>,
    fn_effects: &'a BTreeMap<String, EffectSet>,
    locals: BTreeMap<String, (DimType, EffectSet)>,
    diagnostics: &'a mut Vec<Diagnostic>,
}

/// Every type name an annotation may use.
const TYPE_NAMES: &[&str] = &[
    "Any",
    "ScoreTick",
    "Ticks",
    "Beats",
    "Seconds",
    "Time",
    "Duration",
    "Freq",
    "Hz",
    "Db",
    "Gain",
    "Level",
    "Ratio",
    "Percent",
    "Bpm",
    "Tempo",
    "Semitones",
    "Cents",
    "Interval",
    "Float",
    "Int",
    "Number",
    "Scalar",
    "Signal",
    "Audio",
    "Stereo",
    "Bool",
    "String",
    "Pitch",
    "Instrument",
    "Fx",
    "Device",
    "Modifier",
    "FxChain",
    "List",
    "Array",
    "Record",
    "Map",
    "Pattern",
    "Curve",
    "Fn",
];

/// Up to three type names within a small edit distance of `name`.
fn type_name_candidates(name: &str) -> Vec<&'static str> {
    fn distance(a: &str, b: &str) -> usize {
        let b: Vec<char> = b.chars().collect();
        let mut prev: Vec<usize> = (0..=b.len()).collect();
        for (i, ca) in a.chars().enumerate() {
            let mut row = vec![i + 1];
            for (j, cb) in b.iter().enumerate() {
                let cost = usize::from(!ca.eq_ignore_ascii_case(cb));
                row.push((prev[j] + cost).min(prev[j + 1] + 1).min(row[j] + 1));
            }
            prev = row;
        }
        prev[b.len()]
    }
    let limit = (name.chars().count() / 3).max(1);
    let mut scored: Vec<(usize, &str)> = TYPE_NAMES
        .iter()
        .map(|t| (distance(name, t), *t))
        .filter(|(d, _)| *d <= limit)
        .collect();
    scored.sort();
    scored.into_iter().take(3).map(|(_, t)| t).collect()
}

impl<'a> ExprChecker<'a> {
    /// Reports an annotation naming no type (E0250); `let x: Bogus` used to be
    /// read as "any type".
    fn check_type_name(&mut self, ty: &TypeRef) {
        if TYPE_NAMES.contains(&ty.name.as_str()) {
            return;
        }
        let candidates = type_name_candidates(&ty.name);
        let hint = if candidates.is_empty() {
            String::new()
        } else {
            format!("; did you mean `{}`?", candidates.join("`, `"))
        };
        self.error(
            "E0250",
            ty.span,
            format!("unknown type `{}`{hint}", ty.name),
        );
    }

    fn error(&mut self, code: &str, span: ByteSpan, msg: impl Into<String>) {
        self.diagnostics.push(Diagnostic {
            code: code.to_owned(),
            severity: DiagnosticSeverity::Error,
            file: self.file.to_owned(),
            span,
            message: msg.into(),
        });
    }

    fn check_part_body(&mut self, body: &PartBody) -> EffectSet {
        let mut eff = EffectSet::PURE;
        if let Some(score) = &body.score {
            for seg in &score.segments {
                for bar in &seg.bars {
                    for item in &bar.items {
                        match item {
                            ScoreItem::Note { annotations, .. }
                            | ScoreItem::Chord { annotations, .. } => {
                                for ann in annotations {
                                    match ann {
                                        NoteAnnotation::Glide { expr, .. } => {
                                            let (ty, e) = self.check_expr(expr);
                                            eff = eff.union(e);
                                            if !ty.is_compatible_with(DimType::Seconds) {
                                                self.error(
                                                    "E0201",
                                                    expr.span,
                                                    format!("`@glide(...)` expects Seconds (`ms`/`s`), found `{ty}`"),
                                                );
                                            }
                                        }
                                        NoteAnnotation::Velocity { expr, .. } => {
                                            let (ty, e) = self.check_expr(expr);
                                            eff = eff.union(e);
                                            if !ty.is_compatible_with(DimType::Ratio) {
                                                self.error(
                                                    "E0201",
                                                    expr.span,
                                                    format!("`@vel(...)` expects Ratio (`%` or scalar), found `{ty}`"),
                                                );
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            ScoreItem::Interpolation { expr, .. } => {
                                let (_, e) = self.check_expr(expr);
                                eff = eff.union(e);
                            }
                            ScoreItem::Rest { .. } => {}
                        }
                    }
                }
            }
        }
        for m in body.modifiers.iter().chain(&body.lyrics_expr) {
            let (_, e) = self.check_expr(m);
            eff = eff.union(e);
        }
        eff
    }

    fn check_stmt(&mut self, stmt: &Stmt) -> EffectSet {
        match stmt {
            Stmt::Let(ld) => {
                let (ty, eff) = self.check_expr(&ld.value);
                if let Some(ann) = &ld.ty {
                    self.check_type_name(ann);
                    let expected = DimType::from_type_ref(ann);
                    if !ty.is_compatible_with(expected) {
                        self.error(
                            "E0202",
                            ld.value.span,
                            format!(
                                "type mismatch for `{}`: expected `{expected}`, found `{ty}`",
                                ld.name.name
                            ),
                        );
                    }
                }
                self.locals.insert(ld.name.name.clone(), (ty, eff));
                eff
            }
            Stmt::Node(ns) => {
                self.error(
                    "E0220",
                    ns.span,
                    "`node` statements are only valid inside `patch` declarations",
                );
                self.check_expr(&ns.value).1
            }
            Stmt::Out(e, _) | Stmt::Expr(e) => self.check_expr(e).1,
            Stmt::Return(Some(e), _) => self.check_expr(e).1,
            Stmt::Return(None, _) => EffectSet::PURE,
        }
    }

    fn check_expr(&mut self, expr: &Expr) -> (DimType, EffectSet) {
        match &expr.kind {
            ExprKind::Number { unit, .. } => (DimType::from_unit(*unit), EffectSet::PURE),
            ExprKind::Bool(_) => (DimType::Bool, EffectSet::PURE),
            ExprKind::StringLit(_) => (DimType::String, EffectSet::PURE),
            ExprKind::PitchLit { .. } => (DimType::Pitch, EffectSet::PURE),
            ExprKind::Ident(name) => {
                if self.asset_names.contains(name) {
                    return (
                        DimType::String,
                        EffectSet {
                            uses_asset: true,
                            uses_seed: false,
                        },
                    );
                }
                if let Some(&(dim, eff)) = self.locals.get(name) {
                    return (dim, eff);
                }
                if let Some(&(_, dim, eff)) = self.bindings.get(name) {
                    return (dim, eff);
                }
                (DimType::Any, EffectSet::PURE)
            }
            ExprKind::Field { base, .. } => {
                let (_, eff) = self.check_expr(base);
                (DimType::Any, eff)
            }
            ExprKind::Index { base, index } => {
                let (_, e1) = self.check_expr(base);
                let (_, e2) = self.check_expr(index);
                (DimType::Any, e1.union(e2))
            }
            ExprKind::Spread(inner) => self.check_expr(inner),
            ExprKind::Record(entries) => {
                let mut eff = EffectSet::PURE;
                for entry in entries {
                    match entry {
                        RecordEntry::Field { value, .. } => {
                            eff = eff.union(self.check_expr(value).1)
                        }
                        RecordEntry::Spread { expr, .. } => {
                            eff = eff.union(self.check_expr(expr).1)
                        }
                    }
                }
                (DimType::Record, eff)
            }
            ExprKind::Lambda { params, body } => {
                let saved = self.locals.clone();
                let mut eff = EffectSet::PURE;
                for p in params {
                    if let Some(ty) = &p.ty {
                        self.check_type_name(ty);
                    }
                    let p_dim = p.ty.as_ref().map_or(DimType::Any, DimType::from_type_ref);
                    if let Some(def) = &p.default {
                        eff = eff.union(self.check_expr(def).1);
                    }
                    self.locals
                        .insert(p.name.name.clone(), (p_dim, EffectSet::PURE));
                }
                eff = eff.union(self.check_expr(body).1);
                self.locals = saved;
                (DimType::Fn, eff)
            }
            ExprKind::Score(score) => {
                let mut eff = EffectSet::PURE;
                for seg in &score.segments {
                    for bar in &seg.bars {
                        for item in &bar.items {
                            if let ScoreItem::Interpolation { expr, .. } = item {
                                eff = eff.union(self.check_expr(expr).1);
                            }
                        }
                    }
                }
                (DimType::Pattern, eff)
            }
            ExprKind::Drums(_) => (DimType::Pattern, EffectSet::PURE),
            ExprKind::Unary { expr: inner, .. } => self.check_expr(inner),
            ExprKind::PrefixCmp { rhs, .. } => {
                let (ty, eff) = self.check_expr(rhs);
                (ty, eff)
            }
            ExprKind::Binary { op, lhs, rhs } => {
                let (l_ty, l_eff) = self.check_expr(lhs);
                let (r_ty, r_eff) = self.check_expr(rhs);
                let eff = l_eff.union(r_eff);
                let ty = match op {
                    BinaryOp::Add | BinaryOp::Sub => match check_add_sub(l_ty, r_ty) {
                        Ok(d) => d,
                        Err(msg) => {
                            self.error("E0201", expr.span, msg);
                            DimType::Any
                        }
                    },
                    // A factor of unknown dimension leaves the product unknown;
                    // it must not be read as the other factor's dimension.
                    BinaryOp::Mul if l_ty == DimType::Any || r_ty == DimType::Any => DimType::Any,
                    BinaryOp::Mul => match check_mul(l_ty, r_ty) {
                        Ok(d) => d,
                        Err(msg) => {
                            self.error("E0201", expr.span, msg);
                            DimType::Any
                        }
                    },
                    BinaryOp::Div | BinaryOp::Mod => match check_div(l_ty, r_ty) {
                        Ok(d) => d,
                        Err(msg) => {
                            self.error("E0201", expr.span, msg);
                            DimType::Any
                        }
                    },
                    BinaryOp::Range | BinaryOp::Arrow => {
                        if !l_ty.is_compatible_with(r_ty) && !r_ty.is_compatible_with(l_ty) {
                            self.error(
                                "E0201",
                                expr.span,
                                format!("range endpoints have incompatible dimensions `{l_ty}` and `{r_ty}`"),
                            );
                        }
                        l_ty
                    }
                    BinaryOp::SendAt => {
                        if !r_ty.is_compatible_with(DimType::Db) {
                            self.error(
                                "E0201",
                                rhs.span,
                                format!("send gain after `@` expects `Db`, found `{r_ty}`"),
                            );
                        }
                        l_ty
                    }
                    BinaryOp::Eq
                    | BinaryOp::NotEq
                    | BinaryOp::Lt
                    | BinaryOp::LtEq
                    | BinaryOp::Gt
                    | BinaryOp::GtEq
                    | BinaryOp::And
                    | BinaryOp::Or => DimType::Bool,
                };
                (ty, eff)
            }
            ExprKind::Call { callee, args } => {
                let name = expr_dotted_name(callee).unwrap_or_default();
                let mut eff = self
                    .fn_effects
                    .get(&name)
                    .copied()
                    .unwrap_or(EffectSet::PURE);
                if matches!(
                    name.as_str(),
                    "seed"
                        | "rand"
                        | "humanize"
                        | "humanize_timing"
                        | "humanize_velocity"
                        | "jitter"
                ) {
                    eff.uses_seed = true;
                }
                if matches!(
                    name.as_str(),
                    "sampler.sfz" | "sampler.dir" | "sampler.zones" | "audio_info" | "audio_onsets"
                ) {
                    eff.uses_asset = true;
                }
                let mut arg_types = Vec::with_capacity(args.len());
                for a in args {
                    let (at, ae) = self.check_expr(&a.value);
                    eff = eff.union(ae);
                    if a.name.is_none() {
                        arg_types.push(at);
                    }
                }
                let ty = match name.as_str() {
                    // These keep the dimension of their arguments: `min(1beats, 2beats)`
                    // is a duration. A bare number beside a dimensioned value adopts it.
                    "min" | "max" | "clamp" | "abs" => {
                        let mut dims = arg_types.iter().copied().filter(|t| *t != DimType::Scalar);
                        match dims.next() {
                            None if arg_types.is_empty() => DimType::Any,
                            None => DimType::Scalar,
                            Some(first) if dims.all(|t| t == first) => first,
                            Some(_) => DimType::Any,
                        }
                    }
                    "detune" => DimType::Scalar,
                    "curve" => DimType::Curve,
                    "note" | "rest" | "chord" | "seq" | "stack" => DimType::Pattern,
                    "fx" | "rack" | "kit" | "plugin" | "clap" | "vst3" => DimType::Device,
                    "json_encode" | "part_lyrics" => DimType::String,
                    other
                        if crate::types::resolve_builtin_type_id(other).is_some()
                            || matches!(
                                other,
                                "strum" | "gate" | "vibrato" | "swing" | "humanize"
                            ) =>
                    {
                        DimType::Device
                    }
                    _ => DimType::Any,
                };
                (ty, eff)
            }
            ExprKind::List(items) => {
                let mut eff = EffectSet::PURE;
                for it in items {
                    let (_, ie) = self.check_expr(it);
                    eff = eff.union(ie);
                }
                (DimType::List, eff)
            }
            ExprKind::Block { stmts, tail } => {
                let mut eff = EffectSet::PURE;
                for s in stmts {
                    eff = eff.union(self.check_stmt(s));
                }
                let ty = if let Some(t) = tail {
                    let (tt, te) = self.check_expr(t);
                    eff = eff.union(te);
                    tt
                } else {
                    DimType::Any
                };
                (ty, eff)
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                let (_, ce) = self.check_expr(cond);
                let (tt, te) = self.check_expr(then_branch);
                let mut eff = ce.union(te);
                if let Some(eb) = else_branch {
                    let (_, ee) = self.check_expr(eb);
                    eff = eff.union(ee);
                }
                (tt, eff)
            }
        }
    }
}

fn eval_scalar_hint(
    expr: &Expr,
    bindings: &BTreeMap<String, (f64, DimType, EffectSet)>,
) -> Option<f64> {
    match &expr.kind {
        ExprKind::Number { value, unit, .. } => Some(normalize_unit_value(*value, *unit)),
        ExprKind::Ident(id) => bindings.get(id).map(|(v, _, _)| *v),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr,
        } => eval_scalar_hint(expr, bindings).map(|v| -v),
        ExprKind::Unary {
            op: UnaryOp::Pos,
            expr,
        } => eval_scalar_hint(expr, bindings),
        _ => None,
    }
}
