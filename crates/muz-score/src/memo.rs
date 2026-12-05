//! Memoisation across compiles, and the long-lived [`CompileSession`].
//!
//! A [`CompileMemo`] is what one compile reads and fills: the [`QueryDb`] (per-declaration
//! semantic analysis) and the memo of pure per-declaration evaluation results. Today the
//! pure result memoised here is the lowering of each `patch` against the module values it
//! reads (`compile_patch_with_extern`). Everything else the evaluator does (bindings,
//! parts, routing, checks) is evaluated afresh on every compile, because the evaluator
//! carries state across declarations.
//!
//! The one-shot entry points (`compile_target`, `compile_source_str`) use a fresh memo, so
//! nothing outlives the call. A daemon, the desk or a watcher keeps a [`CompileSession`]
//! per project instead and calls it again after each edit; its results equal a cold
//! compile of the same sources.

use crate::compiler::{
    CompiledWorkspace, compile_loaded_sources_with, compile_source_str_with, compile_target_with,
};
use muz_sema::{
    CompiledPatch, DimType, PatchExternData, QueryDb, RecomputedDecl, RelocatableDiagnostics,
    compile_patch_with_extern, fingerprint_of, semantic_hash_of,
};
use muz_syntax::PatchDecl;
use muz_types::{Diagnostic, SemanticHash};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

/// The memo one compile reads and fills.
#[derive(Debug, Default)]
pub(crate) struct CompileMemo {
    pub(crate) query_db: QueryDb,
    pub(crate) patches: PatchMemo,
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
    /// Files the previous compile loaded and this one did not; their memo is gone.
    pub dropped_files: Vec<String>,
}

impl RecompileReport {
    /// True when nothing was recomputed.
    pub fn is_empty(&self) -> bool {
        self.reparsed_files.is_empty()
            && self.analysis_recomputed.is_empty()
            && self.patches_recomputed.is_empty()
    }
}

/// A long-lived compiler for one project: holds the [`CompileMemo`] and recompiles the
/// project's source set after edits, reusing every memoised result that still applies.
///
/// The result of each call equals a cold compile of the same sources.
#[derive(Debug, Default)]
pub struct CompileSession {
    memo: CompileMemo,
    report: RecompileReport,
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
        self.memo.query_db.start_generation();
        self.memo.patches.start_compile();
        let result = compile(&mut self.memo);
        let dropped_files = self.memo.query_db.drop_stale_files();
        let log = self.memo.query_db.take_log();
        self.report = RecompileReport {
            reparsed_files: log.reparsed,
            analysis_recomputed: log.recomputed,
            patches_recomputed: std::mem::take(&mut self.memo.patches.recomputed),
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
