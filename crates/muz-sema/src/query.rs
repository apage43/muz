//! Line-shift-invariant semantic query database (`QueryDb`), dimensional expression
//! checker, and static effect (`pure`, `asset`, `seed`) analyzer.

use crate::hash::{
    Fingerprint, combine_hashes, item_fingerprint, item_identity, module_def_id, structural_def_id,
};
use crate::patch::{
    CompiledPatch, PatchExternData, SignalHelpers, compile_patch_with_extern, expr_dotted_name,
};
use crate::types::{DimType, EffectSet, normalize_unit_value};
use muz_syntax::*;
use muz_types::DiagCode;
use muz_types::{ByteSpan, DefId, Diagnostic, DiagnosticSeverity, SemanticHash, SourceSpanTable};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};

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

/// A declaration whose analysis was computed rather than taken from the memo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecomputedDecl {
    pub file: String,
    pub def_id: DefId,
    pub kind: String,
    pub name: String,
}

/// What a [`QueryDb`] did since the log was last taken.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryLog {
    /// Files whose text changed and were parsed again, in the order they were set.
    pub reparsed: Vec<String>,
    /// Declarations analysed afresh, in the order they were analysed.
    pub recomputed: Vec<RecomputedDecl>,
}

/// Long-lived, incremental, line-shift-invariant query database.
///
/// Keep one per project and feed it every file on each compile with
/// [`QueryDb::set_source`]. A file whose text is unchanged is not parsed again. In a
/// changed file each declaration's analysis is memoised under
/// `(DefId, SemanticHash, reads)`: its structural identity, its span-free semantic hash,
/// and the environment entries (module `let`s, `fn` effects, asset names) of the names it
/// reads. Byte spans are kept apart in the [`SourceSpanTable`]; a memoised analysis stores
/// its diagnostics relative to the declaration's start and is rebased onto the new
/// position, so editing comments, blank lines or indentation above a declaration, or
/// moving it, recomputes nothing and still reports exact spans. A declaration whose text
/// is unchanged in a file that parses cleanly also keeps its fingerprint without walking
/// its syntax tree again.
///
/// The result of every `set_source` equals what a fresh database computes for the same
/// text. The memo keeps the entries the current text of each file uses, so it stays
/// bounded by the size of the project.
#[derive(Clone, Debug, Default)]
pub struct QueryDb {
    files: BTreeMap<String, FileEntry>,
    // Discovery can inspect a module before deciding whether it belongs
    // to the project. Never mark such a scan as an active source.
    scans: BTreeMap<String, (String, ParseOutput)>,
    re_evals: u64,
    log: QueryLog,
    parse_time: std::time::Duration,
    /// Bumped by [`QueryDb::start_generation`]; each file remembers the last one it was set in.
    generation: u64,
}

#[derive(Clone, Debug)]
struct FileEntry {
    generation: u64,
    source: String,
    analysis: ModuleAnalysis,
    memo: FileMemo,
}

/// What one file's analysis keeps for the next version of its text.
#[derive(Clone, Debug, Default)]
struct FileMemo {
    decls: HashMap<DeclKey, MemoDecl>,
    /// Fingerprint of each declaration by a hash of its exact text. Kept only from a parse
    /// without diagnostics, where a declaration's syntax tree (spans relative to its
    /// start) is a function of its text.
    fingerprints: HashMap<u64, Fingerprint>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DeclKey {
    def_id: DefId,
    semantic_hash: SemanticHash,
    /// Hash of the environment entries of every name the declaration reads.
    reads: u64,
}

/// A memoised declaration analysis, independent of where the declaration sits.
#[derive(Clone, Debug)]
struct MemoDecl {
    /// The analysis with an empty `diagnostics` list.
    analysis: DeclAnalysis,
    diagnostics: RelocatableDiagnostics,
}

impl MemoDecl {
    fn new(fresh: &DeclAnalysis, item_span: ByteSpan, layout: u64) -> Option<Self> {
        let diagnostics = RelocatableDiagnostics::capture(&fresh.diagnostics, item_span, layout)?;
        let mut analysis = fresh.clone();
        analysis.diagnostics.clear();
        Some(Self {
            analysis,
            diagnostics,
        })
    }

    fn replay(&self, item_span: ByteSpan, layout: u64) -> Option<DeclAnalysis> {
        let diagnostics = self.diagnostics.replay(item_span, layout)?;
        let mut out = self.analysis.clone();
        if let Some(patch) = out.patch.as_mut() {
            // A compiled patch maps each instruction to its source span, so it is reused
            // only where those spans land exactly.
            if !self.diagnostics.same_layout(layout) {
                return None;
            }
            patch.relocate_to(item_span.start);
        }
        out.diagnostics = diagnostics;
        Some(out)
    }
}

/// The diagnostics of one declaration, stored relative to the declaration's start so a
/// memoised result can report them at the declaration's new position.
///
/// They are replayed only where they land exactly: on a declaration with the same layout
/// fingerprint (see [`crate::hash::Fingerprint::layout`]), so the same spans relative to
/// its start. A declaration without diagnostics replays anywhere.
#[derive(Clone, Debug, Default)]
pub struct RelocatableDiagnostics {
    items: Vec<RelocatableDiagnostic>,
    layout: u64,
    /// Set when a diagnostic has no span (`0..0`): replayed only at the very same place.
    pinned: Option<ByteSpan>,
}

#[derive(Clone, Debug)]
struct RelocatableDiagnostic {
    diagnostic: Diagnostic,
    /// Span relative to the declaration's start; `None` keeps the span as written.
    relative: Option<(u32, u32)>,
}

impl RelocatableDiagnostics {
    /// Captures `diagnostics` of the declaration at `decl_span` with layout `layout`.
    /// `None` when one points outside the declaration: such a result depends on other
    /// text and must not be replayed.
    pub fn capture(diagnostics: &[Diagnostic], decl_span: ByteSpan, layout: u64) -> Option<Self> {
        let mut pinned = None;
        let mut items = Vec::with_capacity(diagnostics.len());
        for d in diagnostics {
            let relative = if d.span == ByteSpan::default() {
                pinned = Some(decl_span);
                None
            } else if d.span.start >= decl_span.start && d.span.end <= decl_span.end {
                Some((d.span.start - decl_span.start, d.span.end - decl_span.start))
            } else {
                return None;
            };
            items.push(RelocatableDiagnostic {
                diagnostic: d.clone(),
                relative,
            });
        }
        Some(Self {
            items,
            layout,
            pinned,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// True when the declaration had layout `layout` when these were captured.
    pub fn same_layout(&self, layout: u64) -> bool {
        self.layout == layout
    }

    /// The diagnostics for the declaration now at `decl_span` with layout `layout`, or
    /// `None` when they cannot be placed exactly there.
    pub fn replay(&self, decl_span: ByteSpan, layout: u64) -> Option<Vec<Diagnostic>> {
        if !self.items.is_empty() && layout != self.layout {
            return None;
        }
        if self.pinned.is_some_and(|at| at != decl_span) {
            return None;
        }
        Some(
            self.items
                .iter()
                .map(|m| {
                    let mut d = m.diagnostic.clone();
                    if let Some((s, e)) = m.relative {
                        d.span = ByteSpan {
                            start: decl_span.start + s,
                            end: decl_span.start + e,
                        };
                    }
                    d
                })
                .collect(),
        )
    }
}

/// Hash of what the analysis of a declaration reading `reads` can look up: membership
/// in the module's asset names, the `let` binding (and any `name.`-prefixed one), and the
/// `fn` effect of each name.
fn reads_hash(
    reads: &BTreeSet<String>,
    asset_names: &BTreeSet<String>,
    bindings: &BTreeMap<String, (f64, DimType, EffectSet)>,
    fn_effects: &BTreeMap<String, EffectSet>,
) -> u64 {
    let mut h = DefaultHasher::new();
    for name in reads {
        name.hash(&mut h);
        asset_names.contains(name).hash(&mut h);
        let prefixed = (format!("{name}."), format!("{name}/"));
        let found = bindings
            .get_key_value(name.as_str())
            .into_iter()
            .chain(bindings.range(prefixed.0..prefixed.1));
        for (k, (v, d, e)) in found {
            k.hash(&mut h);
            v.to_bits().hash(&mut h);
            d.hash(&mut h);
            e.hash(&mut h);
        }
        0xFFu8.hash(&mut h);
        fn_effects.get(name).hash(&mut h);
    }
    h.finish()
}

impl QueryDb {
    pub fn new() -> Self {
        Self::default()
    }

    /// Total count of declaration-level semantic evaluations performed by this DB.
    pub fn re_eval_count(&self) -> u64 {
        self.re_evals
    }

    fn parse_source(&mut self, file: &str, src: &str) -> ParseOutput {
        let start = std::time::Instant::now();
        let parsed = parse(file, src);
        self.parse_time += start.elapsed();
        parsed
    }

    /// Inspect syntax during discovery without changing project membership.
    /// The next set_source for the same path and exact text consumes the
    /// parse, including diagnostics and the lossless syntax tree.
    pub fn scan_source(&mut self, file: &str, src: &str) -> &SourceFile {
        if self.source(file) == Some(src) {
            return &self.files[file].analysis.ast;
        }
        if self.scans.get(file).is_none_or(|(text, _)| text != src) {
            let parsed = self.parse_source(file, src);
            self.scans.insert(file.into(), (src.into(), parsed));
        }
        &self.scans[file].1.file
    }

    /// Sets or updates the source text for `file` and incrementally updates its analysis.
    /// Unchanged text returns the stored analysis without parsing.
    pub fn set_source(
        &mut self,
        file: impl Into<String>,
        src: impl Into<String>,
    ) -> &ModuleAnalysis {
        let file = file.into();
        let src = src.into();
        let generation = self.generation;
        if let Some(entry) = self.files.get_mut(&file)
            && entry.source == src
        {
            entry.generation = generation;
        } else {
            self.log.reparsed.push(file.clone());
            let memo = self.files.remove(&file).map(|e| e.memo).unwrap_or_default();
            let (analysis, memo) = self.analyze_file(&file, &src, memo);
            self.files.insert(
                file.clone(),
                FileEntry {
                    generation,
                    source: src,
                    analysis,
                    memo,
                },
            );
        }
        &self.files[&file].analysis
    }

    /// Time inside the parser for changed files in this generation.
    pub fn parse_time(&self) -> std::time::Duration {
        self.parse_time
    }

    pub fn get_analysis(&self, file: &str) -> Option<&ModuleAnalysis> {
        self.files.get(file).map(|e| &e.analysis)
    }

    /// The text last set for `file`.
    pub fn source(&self, file: &str) -> Option<&str> {
        self.files.get(file).map(|e| e.source.as_str())
    }

    /// Every file the database holds.
    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// Forgets `file`, its analysis and its memo.
    pub fn remove_source(&mut self, file: &str) -> bool {
        self.files.remove(file).is_some()
    }

    /// Keeps only the files for which `keep` returns true.
    pub fn retain_files(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.files.retain(|f, _| keep(f));
    }

    /// Starts a new generation: files not set again before [`QueryDb::drop_stale_files`]
    /// are dropped then. A compile session calls this before each compile, so files that
    /// left the project do not stay in memory.
    pub fn start_generation(&mut self) {
        self.parse_time = std::time::Duration::ZERO;
        self.scans.clear();
        self.generation += 1;
    }

    /// Drops every file not set since the last [`QueryDb::start_generation`] and returns
    /// their names. Does nothing when no file was set in this generation (a compile that
    /// stopped before analysis), so the memo survives a failed load.
    pub fn drop_stale_files(&mut self) -> Vec<String> {
        self.scans.clear();
        let generation = self.generation;
        if !self.files.values().any(|e| e.generation == generation) {
            return Vec::new();
        }
        let stale: Vec<String> = self
            .files
            .iter()
            .filter(|(_, e)| e.generation != generation)
            .map(|(f, _)| f.clone())
            .collect();
        for f in &stale {
            self.files.remove(f);
        }
        stale
    }

    /// Returns and clears what was reparsed and recomputed since the last call.
    pub fn take_log(&mut self) -> QueryLog {
        std::mem::take(&mut self.log)
    }

    pub fn check_source_once(file: &str, src: &str) -> ModuleAnalysis {
        let mut db = Self::new();
        db.set_source(file, src);
        db.files.remove(file).expect("analysis inserted").analysis
    }

    fn analyze_file(&mut self, file: &str, src: &str, old: FileMemo) -> (ModuleAnalysis, FileMemo) {
        let parsed = match self.scans.remove(file) {
            Some((text, parsed)) if text == src => parsed,
            _ => self.parse_source(file, src),
        };
        let module_id = module_def_id(file);
        let FileMemo {
            decls: mut old_memo,
            fingerprints: old_fingerprints,
        } = old;
        // Walking a declaration's syntax tree costs more than hashing its text, and most
        // declarations of an edited file are unchanged.
        let clean = parsed.diagnostics.is_empty();
        let mut fingerprints = HashMap::new();

        // Stable structural `DefId`s, the span table, and span-free fingerprints.
        let mut spans = SourceSpanTable::default();
        let mut seen_counts: BTreeMap<(&'static str, String), u32> = BTreeMap::new();
        let mut item_meta = Vec::with_capacity(parsed.file.items.len());
        let mut item_hashes = Vec::with_capacity(parsed.file.items.len());

        for item in &parsed.file.items {
            let (kind, name) = item_identity(item);
            let occ = seen_counts
                .entry((kind, name.clone()))
                .and_modify(|c| *c += 1)
                .or_insert(0);
            let def_id = structural_def_id(file, kind, &name, *occ);
            let text = item_text_hash(src, item.span()).filter(|_| clean);
            let fp = match text.and_then(|t| old_fingerprints.get(&t)) {
                Some(fp) => fp.clone(),
                None => item_fingerprint(item),
            };
            if let Some(t) = text {
                fingerprints.insert(t, fp.clone());
            }
            spans.spans.insert(def_id, item.span());
            item_hashes.push(fp.semantic_hash);
            item_meta.push((def_id, fp, kind, name));
        }

        let module_hash = combine_hashes(&item_hashes);

        let mut assets = BTreeMap::new();
        let mut asset_names = BTreeSet::new();
        let mut bindings: BTreeMap<String, (f64, DimType, EffectSet)> = BTreeMap::new();
        let mut fn_effects: BTreeMap<String, EffectSet> = BTreeMap::new();
        let mut patches: BTreeMap<String, CompiledPatch> = BTreeMap::new();
        let mut decls = Vec::with_capacity(parsed.file.items.len());
        let mut all_diagnostics = parsed.diagnostics;
        let mut memo = HashMap::with_capacity(parsed.file.items.len());

        // Pass 1: collect all module-header assets so forward refs work cleanly.
        for item in &parsed.file.items {
            if let Item::Asset(a) = item {
                assets.insert(a.name.name.clone(), a.path.clone());
                asset_names.insert(a.name.name.clone());
            }
        }

        for (item, (def_id, fp, kind, name)) in parsed.file.items.iter().zip(item_meta) {
            let helpers = match item {
                Item::Patch(patch) => SignalHelpers::for_patch(&parsed.file.items, patch),
                _ => SignalHelpers::default(),
            };
            let key = DeclKey {
                def_id,
                semantic_hash: fp.semantic_hash,
                reads: reads_hash(&fp.reads, &asset_names, &bindings, &fn_effects)
                    ^ helpers.fingerprint(),
            };
            let item_span = item.span();
            let replayed = old_memo
                .remove(&key)
                .and_then(|m| m.replay(item_span, fp.layout).map(|d| (d, m)));
            let decl_analysis = match replayed {
                Some((analysis, entry)) => {
                    memo.insert(key, entry);
                    analysis
                }
                None => {
                    self.re_evals += 1;
                    self.log.recomputed.push(RecomputedDecl {
                        file: file.to_owned(),
                        def_id,
                        kind: kind.to_owned(),
                        name: name.clone(),
                    });
                    let fresh = evaluate_item(
                        file,
                        item,
                        def_id,
                        fp.semantic_hash,
                        kind,
                        &name,
                        &asset_names,
                        &bindings,
                        &fn_effects,
                        helpers,
                    );
                    if let Some(entry) = MemoDecl::new(&fresh, item_span, fp.layout) {
                        memo.insert(key, entry);
                    }
                    fresh
                }
            };

            // Update the rolling environment for downstream items.
            match item {
                Item::Let(ld) => {
                    // NaN: value not known in this pass (see `compile_patch`).
                    let val = eval_scalar_hint(&ld.value, &bindings).unwrap_or(f64::NAN);
                    let dim = decl_analysis.dim_type.unwrap_or(DimType::Any);
                    bindings.insert(ld.name.name.clone(), (val, dim, decl_analysis.effects));
                }
                Item::Fn(fd) => {
                    fn_effects.insert(fd.name.name.clone(), decl_analysis.effects);
                }
                Item::Patch(pd) => {
                    if let Some(cp) = &decl_analysis.patch {
                        patches.insert(pd.name.name.clone(), cp.clone());
                    }
                }
                _ => {}
            }

            all_diagnostics.extend(decl_analysis.diagnostics.iter().cloned());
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
        (
            analysis,
            FileMemo {
                decls: memo,
                fingerprints,
            },
        )
    }
}

/// Hash of the text a declaration spans, or `None` when the span is not in `src`.
fn item_text_hash(src: &str, span: ByteSpan) -> Option<u64> {
    let text = src.get(span.start as usize..span.end as usize)?;
    let mut h = DefaultHasher::new();
    h.write(text.as_bytes());
    Some(h.finish())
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
    helpers: SignalHelpers,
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
                        DiagCode::E0202,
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
                            DiagCode::E0202,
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
                        DiagCode::E0202,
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
            let compiled = compile_patch_with_extern(
                file,
                pd,
                asset_names,
                &global_consts,
                &PatchExternData {
                    helpers,
                    ..Default::default()
                },
                &mut diagnostics,
            );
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
                        DiagCode::E0201,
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
            CheckKind::Assert { expr, message } => {
                let (_, eff) = ctx.check_expr(expr);
                effects = eff;
                if let Some(m) = message {
                    let (_, eff) = ctx.check_expr(m);
                    effects = effects.union(eff);
                }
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
            DiagCode::E0250,
            ty.span,
            format!("unknown type `{}`{hint}", ty.name),
        );
    }

    fn error(&mut self, code: DiagCode, span: ByteSpan, msg: impl Into<String>) {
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
                            ScoreItem::Note { annotations, .. } => {
                                for ann in annotations {
                                    eff = eff.union(self.check_note_annotation(ann));
                                }
                            }
                            ScoreItem::Chord {
                                pitches,
                                annotations,
                                ..
                            } => {
                                for ann in pitches
                                    .iter()
                                    .flat_map(|gp| gp.annotations.iter())
                                    .chain(annotations.iter())
                                {
                                    eff = eff.union(self.check_note_annotation(ann));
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

    fn check_note_annotation(&mut self, ann: &NoteAnnotation) -> EffectSet {
        let mut eff = EffectSet::PURE;
        match ann {
            NoteAnnotation::Glide { expr, .. } => {
                let (ty, e) = self.check_expr(expr);
                eff = eff.union(e);
                if !ty.is_compatible_with(DimType::Seconds) {
                    self.error(
                        DiagCode::E0201,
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
                        DiagCode::E0201,
                        expr.span,
                        format!("`@vel(...)` expects Ratio (`%` or scalar), found `{ty}`"),
                    );
                }
            }
            _ => {}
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
                            DiagCode::E0202,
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
                    DiagCode::E0220,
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
                for p in params.iter() {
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
                    BinaryOp::Add
                    | BinaryOp::Sub
                    | BinaryOp::Mul
                    | BinaryOp::Div
                    | BinaryOp::Mod => match crate::quantities::arithmetic(*op, l_ty, r_ty) {
                        Ok(d) => d,
                        Err(msg) => {
                            self.error(DiagCode::E0201, expr.span, msg);
                            DimType::Any
                        }
                    },
                    BinaryOp::Range | BinaryOp::Arrow => {
                        match crate::quantities::comparable(l_ty, r_ty) {
                            Ok(dim) => dim,
                            Err(msg) => {
                                self.error(DiagCode::E0201, expr.span, msg);
                                DimType::Any
                            }
                        }
                    }
                    BinaryOp::SendAt => {
                        if !r_ty.is_compatible_with(DimType::Db) {
                            self.error(
                                DiagCode::E0201,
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

#[cfg(test)]
mod scan_tests {
    use super::*;

    #[test]
    fn scans_are_provisional_until_exact_text_is_analyzed() {
        let mut db = QueryDb::new();
        db.start_generation();
        let src = "let a = 3\n";
        db.scan_source("a", src);
        let elapsed = db.parse_time();
        db.scan_source("a", src);
        assert!(db.files().next().is_none());
        db.set_source("a", src);
        assert_eq!(db.parse_time(), elapsed);
        assert!(db.scans.is_empty());
        db.start_generation();
        db.scan_source("a", "let a = (\n");
        let changed = "let a = 7\n";
        let warm = db.set_source("a", changed);
        assert_eq!(
            format!("{warm:?}"),
            format!("{:?}", QueryDb::check_source_once("a", changed))
        );
        db.start_generation();
        db.scan_source("b", src);
        db.drop_stale_files();
        assert!(db.scans.is_empty());
        assert_eq!(db.source("a"), Some(changed));
        db.start_generation();
        db.scan_source("a", changed);
        db.set_source("b", src);
        assert_eq!(db.drop_stale_files(), ["a"]);
    }
}
