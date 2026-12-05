//! Memoisation across compiles, and the long-lived [`CompileSession`].
//!
//! A [`CompileMemo`] is what one compile reads and fills: the [`QueryDb`] (per-declaration
//! semantic analysis) and the memo of pure per-declaration evaluation results. Two pure
//! results are memoised here:
//! - the lowering of each `patch` against the module values it reads
//!   (`compile_patch_with_extern`);
//! - the lowering of each part block body (`score`, `drums`, `lyrics`, `with`) into one
//!   place, when every name the body reads is unbound in its module (so it can only mean a
//!   built-in) and the lowering reported nothing. Its key is the declaration's semantic
//!   hash, the place, the form spine and meters; a body that reads a `let`, `fn`, part or
//!   routing id is lowered afresh. Every note takes the evaluator's next voicing-group id,
//!   so a body is replayed with its group ids moved to where the counter now stands; a
//!   body with `${...}` interpolations, whose ids need not move that way, also keys on the
//!   counter.
//!
//! Everything else the evaluator does (bindings, pattern-valued parts, routing, checks) is
//! evaluated afresh on every compile, because the evaluator carries state across
//! declarations.
//!
//! The one-shot entry points (`compile_target`, `compile_source_str`) use a fresh memo, so
//! nothing outlives the call. A daemon, the desk or a watcher keeps a [`CompileSession`]
//! per project instead and calls it again after each edit; its results equal a cold
//! compile of the same sources.

use crate::binding::FreeVars;
use crate::compiler::{
    BodyLowering, CompiledWorkspace, compile_loaded_sources_with, compile_source_str_with,
    compile_target_with,
};
use crate::eval::Evaluator;
use muz_sema::{
    CompiledPatch, DimType, ModuleAnalysis, PatchExternData, QueryDb, RecomputedDecl,
    RelocatableDiagnostics, compile_patch_with_extern, fingerprint_of, semantic_hash_of,
};
use muz_syntax::{Item, PartBody, PatchDecl, ScoreItem};
use muz_types::{ByteSpan, Diagnostic, FormSpine, Meter, ScoreTick, SemanticHash};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

/// The memo one compile reads and fills.
#[derive(Debug, Default)]
pub(crate) struct CompileMemo {
    pub(crate) query_db: QueryDb,
    pub(crate) patches: PatchMemo,
    pub(crate) bodies: BodyMemo,
}

/// A patch lowering memoised against the values it read.
#[derive(Debug)]
struct MemoPatch {
    compiled: CompiledPatch,
    diagnostics: RelocatableDiagnostics,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PatchKey {
    file: String,
    semantic_hash: SemanticHash,
    /// Hash of the asset names, module constants and extern tables the patch can read.
    reads: u64,
}

/// A `patch` whose lowering was computed rather than taken from the memo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecomputedPatch {
    pub file: String,
    pub name: String,
}

/// Memo of `compile_patch_with_extern` results. Entries used by the latest compile are
/// kept, and those of the compile before it, so the memo stays bounded by the project.
#[derive(Debug, Default)]
pub(crate) struct PatchMemo {
    current: HashMap<PatchKey, MemoPatch>,
    previous: HashMap<PatchKey, MemoPatch>,
    recomputed: Vec<RecomputedPatch>,
}

impl PatchMemo {
    fn start_compile(&mut self) {
        self.previous = std::mem::take(&mut self.current);
    }

    /// Same contract as [`compile_patch_with_extern`]: lowers `patch` of module `file`,
    /// pushing its diagnostics, and returns the program. A memoised result is returned
    /// when the patch and every value it can read are unchanged.
    pub(crate) fn compile(
        &mut self,
        file: &str,
        patch: &PatchDecl,
        asset_names: &BTreeSet<String>,
        global_consts: &BTreeMap<String, (f64, DimType)>,
        extern_data: &PatchExternData,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> CompiledPatch {
        let fp = fingerprint_of("patch", patch, patch.span.start);
        let key = PatchKey {
            file: file.to_owned(),
            semantic_hash: fp.semantic_hash,
            reads: patch_reads_hash(&fp.reads, asset_names, global_consts, extern_data),
        };
        if let Some(hit) = self.current.get(&key)
            && let Some(diags) = hit.diagnostics.replay(patch.span, fp.layout)
        {
            diagnostics.extend(diags);
            return hit.compiled.clone();
        }
        if let Some(hit) = self.previous.remove(&key)
            && let Some(diags) = hit.diagnostics.replay(patch.span, fp.layout)
        {
            diagnostics.extend(diags);
            let compiled = hit.compiled.clone();
            self.current.insert(key, hit);
            return compiled;
        }
        self.recomputed.push(RecomputedPatch {
            file: file.to_owned(),
            name: patch.name.name.clone(),
        });
        let mut fresh = Vec::new();
        let compiled = compile_patch_with_extern(
            file,
            patch,
            asset_names,
            global_consts,
            extern_data,
            &mut fresh,
        );
        if let Some(relocatable) = RelocatableDiagnostics::capture(&fresh, patch.span, fp.layout) {
            self.current.insert(
                key,
                MemoPatch {
                    compiled: compiled.clone(),
                    diagnostics: relocatable,
                },
            );
        }
        diagnostics.extend(fresh);
        compiled
    }
}

/// Hash of every value a patch reading `reads` can look up: asset-name membership, and
/// each constant and extern table named `r` or `r.<field>` (module aliases).
fn patch_reads_hash(
    reads: &BTreeSet<String>,
    asset_names: &BTreeSet<String>,
    global_consts: &BTreeMap<String, (f64, DimType)>,
    extern_data: &PatchExternData,
) -> u64 {
    fn named<'a, V>(
        map: &'a BTreeMap<String, V>,
        name: &str,
    ) -> impl Iterator<Item = (&'a String, &'a V)> {
        map.get_key_value(name)
            .into_iter()
            .chain(map.range(format!("{name}.")..format!("{name}/")))
    }
    let mut h = DefaultHasher::new();
    for name in reads {
        name.hash(&mut h);
        asset_names.contains(name).hash(&mut h);
        for (k, (v, d)) in named(global_consts, name) {
            (1u8, k, v.to_bits(), d).hash(&mut h);
        }
        for (k, v) in named(&extern_data.shape_tables, name) {
            (2u8, k, semantic_hash_of("shape", v)).hash(&mut h);
        }
        for (k, v) in named(&extern_data.wavetables, name) {
            (3u8, k, semantic_hash_of("wavetable", v)).hash(&mut h);
        }
        for (k, v) in named(&extern_data.sample_zones, name) {
            (4u8, k, semantic_hash_of("zones", v)).hash(&mut h);
        }
        0xFFu8.hash(&mut h);
    }
    h.finish()
}

/// A part block body whose lowering was computed rather than taken from the memo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecomputedBody {
    pub file: String,
    pub part: String,
    /// The place it was lowered into, as diagnostics name it (``section `verse` ``).
    pub place: String,
}

/// Where one part block body is lowered: everything `lower_part_body` reads besides the
/// evaluator.
pub(crate) struct BodySite<'a> {
    pub file: &'a str,
    pub part: &'a str,
    pub body: &'a PartBody,
    /// The lyrics text, already resolved.
    pub lyrics: Option<&'a str>,
    pub start: ScoreTick,
    pub end: ScoreTick,
    pub meter: Meter,
    pub scope: &'a str,
    pub place: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BodyKey {
    file: String,
    /// Semantic hash of the whole part or override declaration.
    decl: SemanticHash,
    part: String,
    scope: String,
    place: String,
    lyrics: Option<String>,
    start: i64,
    end: i64,
    meter: Meter,
    written_in: i64,
    /// The evaluator's next voicing-group id for a body with interpolations; `0` for a
    /// plain body, whose group ids are moved on replay.
    group: u64,
    /// Hash of the form spine, the meters and the root directory of this pass.
    env: u64,
}

#[derive(Debug)]
struct MemoBody {
    lowered: BodyLowering,
    written_out: ScoreTick,
    /// The voicing-group counter the lowering started from, and how many ids it took.
    group_start: u64,
    groups: u64,
}

impl MemoBody {
    /// The lowering as it comes out when the voicing-group counter stands at `start`: the
    /// ids it took are moved by the same amount.
    fn replay(&self, start: u64) -> BodyLowering {
        let mut out = self.lowered.clone();
        if start != self.group_start {
            let taken = self.group_start..self.group_start.wrapping_add(self.groups);
            for n in &mut out.pattern.notes {
                if taken.contains(&n.voicing_group) {
                    n.voicing_group = n
                        .voicing_group
                        .wrapping_sub(self.group_start)
                        .wrapping_add(start);
                }
            }
        }
        out
    }
}

/// What the memo knows about one part or override declaration of this pass.
#[derive(Debug)]
struct BodyDecl {
    hash: SemanticHash,
    body_end: u32,
    /// The names the body reads and whether it has no interpolation, filled on first use.
    reads: Option<(Vec<String>, bool)>,
}

/// Memo of part block body lowerings (see the module docs). Off unless a
/// [`CompileSession`] turns it on: a one-shot compile would only pay for the copies.
#[derive(Debug, Default)]
pub(crate) struct BodyMemo {
    enabled: bool,
    current: HashMap<BodyKey, MemoBody>,
    previous: HashMap<BodyKey, MemoBody>,
    /// This pass's part and override declarations by `(file, body start)`.
    decls: HashMap<(String, u32), BodyDecl>,
    env: u64,
    recomputed: Vec<RecomputedBody>,
}

impl BodyMemo {
    fn start_compile(&mut self) {
        self.previous = std::mem::take(&mut self.current);
    }

    /// Records the part and override declarations of the modules one pass compiles.
    pub(crate) fn start_pass(&mut self, analyses: &[(PathBuf, &ModuleAnalysis)]) {
        self.decls.clear();
        self.env = 0;
        if !self.enabled {
            return;
        }
        for (path, analysis) in analyses {
            let file = path.to_string_lossy();
            for (item, decl) in analysis.ast.items.iter().zip(&analysis.decls) {
                let body = match item {
                    Item::Part(p) => &p.body,
                    Item::Override(o) => &o.body,
                    _ => continue,
                };
                self.decls.insert(
                    (file.to_string(), body.span.start),
                    BodyDecl {
                        hash: decl.semantic_hash,
                        body_end: body.span.end,
                        reads: None,
                    },
                );
            }
        }
    }

    /// Fixes the global state part lowering reads for the rest of the pass: the form spine
    /// (given and the evaluator's), the meters, and the root directory.
    pub(crate) fn set_env(&mut self, spine: &FormSpine, eval: &Evaluator) {
        if !self.enabled {
            return;
        }
        let env = (
            spine,
            &eval.spine,
            eval.default_meter,
            &eval.declared_bar_ticks,
            &eval.root_dir,
        );
        self.env = semantic_hash_of("part_body_env", &env).0;
    }

    /// The memo key of `site`, or `None` when its lowering must be computed: the memo is
    /// off, the declaration is unknown, or the body reads a name bound in its module or a
    /// routing id (so its value is not part of the key).
    fn key(
        &mut self,
        site: &BodySite<'_>,
        eval: &Evaluator,
        written_in: ScoreTick,
    ) -> Option<BodyKey> {
        if !self.enabled {
            return None;
        }
        let decl = self
            .decls
            .get_mut(&(site.file.to_owned(), site.body.span.start))
            .filter(|d| d.body_end == site.body.span.end)?;
        let (reads, plain) = decl.reads.get_or_insert_with(|| {
            let mut free = FreeVars::default();
            free.part_body(site.body);
            let plain = !site.body.score.iter().any(|score| {
                score.segments.iter().any(|seg| {
                    seg.bars.iter().any(|bar| {
                        bar.items
                            .iter()
                            .any(|i| matches!(i, ScoreItem::Interpolation { .. }))
                    })
                })
            });
            (free.names.into_keys().collect(), plain)
        });
        if reads
            .iter()
            .any(|n| eval.get_binding(site.file, n).is_some() || eval.is_routing_symbol(n))
        {
            return None;
        }
        Some(BodyKey {
            file: site.file.to_owned(),
            decl: decl.hash,
            part: site.part.to_owned(),
            scope: site.scope.to_owned(),
            place: site.place.to_owned(),
            lyrics: site.lyrics.map(str::to_owned),
            start: site.start.0,
            end: site.end.0,
            meter: site.meter,
            written_in: written_in.0,
            group: if *plain { 0 } else { eval.next_group_id },
            env: self.env,
        })
    }

    /// Lowers the body at `site` with `compute` (which is `lower_part_body`), or returns
    /// the memoised lowering and replays its effect on `written_end` and on the evaluator's
    /// voicing-group counter. A lowering is memoised only when it reported nothing.
    pub(crate) fn lower(
        &mut self,
        site: BodySite<'_>,
        eval: &mut Evaluator,
        diagnostics: &mut Vec<Diagnostic>,
        written_end: &mut ScoreTick,
        compute: impl FnOnce(&mut Evaluator, &mut Vec<Diagnostic>, &mut ScoreTick) -> BodyLowering,
    ) -> BodyLowering {
        let key = self.key(&site, eval, *written_end);
        if let Some(key) = &key {
            let hit = match self.previous.remove(key) {
                Some(m) => Some(self.current.entry(key.clone()).or_insert(m)),
                None => self.current.get_mut(key),
            };
            if let Some(hit) = hit {
                let lowered = hit.replay(eval.next_group_id);
                *written_end = hit.written_out;
                eval.next_group_id = eval.next_group_id.wrapping_add(hit.groups);
                return lowered;
            }
        }
        if self.enabled {
            self.recomputed.push(RecomputedBody {
                file: site.file.to_owned(),
                part: site.part.to_owned(),
                place: site.place.to_owned(),
            });
        }
        let (diags_before, warnings_before) = (diagnostics.len(), eval.warnings.len());
        let group_before = eval.next_group_id;
        let lowered = compute(eval, diagnostics, written_end);
        // Nothing reported: no new entry, and no earlier one this lowering could have
        // repeated (`push_unique` drops a repeat, and a replay would not report it).
        let silent = diagnostics.len() == diags_before
            && eval.warnings.len() == warnings_before
            && !could_repeat(diagnostics, site.file, site.body.span)
            && !could_repeat(&eval.warnings, site.file, site.body.span);
        if let Some(key) = key
            && silent
        {
            self.current.insert(
                key,
                MemoBody {
                    lowered: lowered.clone(),
                    written_out: *written_end,
                    group_start: group_before,
                    groups: eval.next_group_id.wrapping_sub(group_before),
                },
            );
        }
        lowered
    }
}

/// Whether `list` holds a diagnostic a lowering of the body at `span` of `file` could
/// report again: one inside that body, or one without a span.
fn could_repeat(list: &[Diagnostic], file: &str, span: ByteSpan) -> bool {
    list.iter().any(|d| {
        d.span == ByteSpan::default()
            || (d.file == file && d.span.start >= span.start && d.span.end <= span.end)
    })
}

/// What one [`CompileSession`] compile recomputed. Anything not listed was taken from the
/// memo. Evaluation outside the memoised results (see the module docs) always runs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecompileReport {
    /// Files whose text changed since the previous compile (all files on the first).
    pub reparsed_files: Vec<String>,
    /// Declarations whose semantic analysis was recomputed.
    pub analysis_recomputed: Vec<RecomputedDecl>,
    /// `patch` declarations lowered afresh.
    pub patches_recomputed: Vec<RecomputedPatch>,
    /// Part block bodies lowered afresh, one entry per place (a body that reads a module
    /// binding is lowered afresh on every compile).
    pub part_bodies_recomputed: Vec<RecomputedBody>,
    /// Files the previous compile loaded and this one did not; their memo is gone.
    pub dropped_files: Vec<String>,
}

impl RecompileReport {
    /// True when nothing was recomputed.
    pub fn is_empty(&self) -> bool {
        self.reparsed_files.is_empty()
            && self.analysis_recomputed.is_empty()
            && self.patches_recomputed.is_empty()
            && self.part_bodies_recomputed.is_empty()
    }
}

/// A long-lived compiler for one project: holds the [`CompileMemo`] and recompiles the
/// project's source set after edits, reusing every memoised result that still applies.
///
/// The result of each call equals a cold compile of the same sources.
#[derive(Debug)]
pub struct CompileSession {
    memo: CompileMemo,
    report: RecompileReport,
}

impl Default for CompileSession {
    fn default() -> Self {
        let mut memo = CompileMemo::default();
        memo.bodies.enabled = true;
        Self {
            memo,
            report: RecompileReport::default(),
        }
    }
}

impl CompileSession {
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads `path` (a `.mz` file or a piece directory) and its imports from disk, as
    /// [`crate::compile_target`] does, and compiles them.
    pub fn compile_target(&mut self, path: &Path) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
        self.run(|memo| compile_target_with(path, memo))
    }

    /// Compiles one in-memory source, as [`crate::compile_source_str`] does.
    pub fn compile_source_str(
        &mut self,
        file: &str,
        src: &str,
    ) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
        self.run(|memo| compile_source_str_with(file, src, memo))
    }

    /// Compiles an in-memory source set (for example editor buffers that are not saved).
    /// `loaded_files` lists every module in load order, imports before their importers,
    /// library (`std/`, `packs/`) modules included; `sources` holds the text of each. A
    /// `use` is matched to a loaded module by the path it resolves to on disk, so the
    /// files must exist there even when their text here differs.
    pub fn compile_sources(
        &mut self,
        root_dir: PathBuf,
        target_path: PathBuf,
        loaded_files: Vec<PathBuf>,
        sources: BTreeMap<PathBuf, String>,
    ) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
        self.run(|memo| {
            compile_loaded_sources_with(root_dir, target_path, loaded_files, sources, memo)
        })
    }

    /// What the last compile recomputed.
    pub fn last_report(&self) -> &RecompileReport {
        &self.report
    }

    pub fn query_db(&self) -> &QueryDb {
        &self.memo.query_db
    }

    fn run(
        &mut self,
        compile: impl FnOnce(&mut CompileMemo) -> Result<CompiledWorkspace, Vec<Diagnostic>>,
    ) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
        self.memo.query_db.take_log();
        self.memo.patches.recomputed.clear();
        self.memo.bodies.recomputed.clear();
        self.memo.query_db.start_generation();
        self.memo.patches.start_compile();
        self.memo.bodies.start_compile();
        let result = compile(&mut self.memo);
        let dropped_files = self.memo.query_db.drop_stale_files();
        let log = self.memo.query_db.take_log();
        self.report = RecompileReport {
            reparsed_files: log.reparsed,
            analysis_recomputed: log.recomputed,
            patches_recomputed: std::mem::take(&mut self.memo.patches.recomputed),
            part_bodies_recomputed: std::mem::take(&mut self.memo.bodies.recomputed),
            dropped_files,
        };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_memo_entries_age_out_after_two_compiles_unused() {
        let src = "patch p() : Instrument {\n  node o = osc.saw(note.freq)\n  out stereo(o)\n}\n";
        let pd = match &muz_syntax::parse("a.mz", src).file.items[0] {
            muz_syntax::Item::Patch(pd) => pd.clone(),
            _ => unreachable!(),
        };
        let mut memo = PatchMemo::default();
        let compile = |memo: &mut PatchMemo| {
            memo.compile(
                "a.mz",
                &pd,
                &BTreeSet::new(),
                &BTreeMap::new(),
                &PatchExternData::default(),
                &mut Vec::new(),
            )
        };
        memo.start_compile();
        compile(&mut memo);
        assert_eq!(memo.recomputed.len(), 1);
        memo.start_compile();
        compile(&mut memo);
        assert_eq!(memo.recomputed.len(), 1, "second compile hits");
        memo.start_compile();
        memo.start_compile();
        assert!(memo.current.is_empty() && memo.previous.is_empty());
    }
}
