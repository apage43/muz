//! Spine-first workspace loader and Layer `S` (`FormSpine`, `PartScore`, `SessionTopology`) compiler
//! backed by the pure functional `.mz` evaluator and qualified module loader.

use crate::CompileCosts;
use crate::binding::{
    BindIssue, Binding, DeclKind, DepGraph, FreeVars, ModuleInput, Needs, NodeKey, PartRole,
    Scopes, UseEdge, nearest, value_kind,
};
use crate::check_rules::{CheckError, CheckTargets, evaluate_assertion, lower_check_rules_decl};
use crate::eval::{
    ClosureBody, CurveInterp, DEEP_EVAL_STACK_BYTES, DimHint, Evaluator, ModifierSource,
    PatchSource, PatternNote, PatternVal, Relayout, Value, record_to_sample_zone,
};
use crate::lyrics::{LyricMismatch, align_lyrics, foreign_lyric_words};
use crate::memo::{BodyMemo, BodySite, CompileMemo, PatchMemo};
use crate::perf_meta::{CheckAssertionResult, ModifierError, PartPerformanceData, PerformModifier};
use crate::score_lower::{
    self, BarGrid, BarLines, Placed, Placement, ScoreFrame, ScoreIssue, ScoreIssueKind,
};
use crate::{PartScore, ScoreEvent};
use muz_sema::{CompiledPatch, DimType, ModuleAnalysis, PatchExternData, PatchTableValue};
use muz_syntax::*;
use muz_types::DiagCode;
use muz_types::{
    Bar, ByteSpan, CANONICAL_PPQ, ChordSpec, DefId, Diagnostic, DiagnosticSeverity, FormSpine,
    KeySignature, LocalTonalScope, Meter, NodeId, PICKUP_SECTION, PICKUP_SECTION_ID, ScoreTick,
    SectionSpine, SessionTopology, SourceLocation, TempoCurve, TickSpan, VoiceMode,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

/// Synthesis options collected from `vocal.synth(...)`, `with synth_opts(...)`,
/// `with vibrato(...)`, or `Vocal(...)` attributes. All fields are optional so
/// per-section overrides merge cleanly on top of device defaults.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VocalSynthOptions {
    pub voice: Option<String>,
    pub prompt_wav: Option<String>,
    pub prompt_text: Option<String>,
    pub control_mode: Option<String>,
    pub cfg: Option<f32>,
    pub steps: Option<u32>,
    pub seed: Option<u64>,
    pub phrase_gap_s: Option<f64>,
    pub scoop_cents: Option<f32>,
    pub fall_cents: Option<f32>,
    pub vibrato_rate_hz: Option<f32>,
    pub vibrato_depth_cents: Option<f32>,
    pub vibrato_delay_s: Option<f32>,
}

impl VocalSynthOptions {
    pub fn is_empty(&self) -> bool {
        self.voice.is_none()
            && self.prompt_wav.is_none()
            && self.prompt_text.is_none()
            && self.control_mode.is_none()
            && self.cfg.is_none()
            && self.steps.is_none()
            && self.seed.is_none()
            && self.phrase_gap_s.is_none()
            && self.scoop_cents.is_none()
            && self.fall_cents.is_none()
            && self.vibrato_rate_hz.is_none()
            && self.vibrato_depth_cents.is_none()
            && self.vibrato_delay_s.is_none()
    }

    /// Overlay present (`Some`) fields from `other` onto `self`.
    pub fn merge_from(&mut self, other: &Self) {
        if other.voice.is_some() {
            self.voice = other.voice.clone();
        }
        if other.prompt_wav.is_some() {
            self.prompt_wav = other.prompt_wav.clone();
        }
        if other.prompt_text.is_some() {
            self.prompt_text = other.prompt_text.clone();
        }
        if other.control_mode.is_some() {
            self.control_mode = other.control_mode.clone();
        }
        if other.cfg.is_some() {
            self.cfg = other.cfg;
        }
        if other.steps.is_some() {
            self.steps = other.steps;
        }
        if other.seed.is_some() {
            self.seed = other.seed;
        }
        if other.phrase_gap_s.is_some() {
            self.phrase_gap_s = other.phrase_gap_s;
        }
        if other.scoop_cents.is_some() {
            self.scoop_cents = other.scoop_cents;
        }
        if other.fall_cents.is_some() {
            self.fall_cents = other.fall_cents;
        }
        if other.vibrato_rate_hz.is_some() {
            self.vibrato_rate_hz = other.vibrato_rate_hz;
        }
        if other.vibrato_depth_cents.is_some() {
            self.vibrato_depth_cents = other.vibrato_depth_cents;
        }
        if other.vibrato_delay_s.is_some() {
            self.vibrato_delay_s = other.vibrato_delay_s;
        }
    }
}

/// Section/span-scoped `VoiceMode` and optional vocal synthesis overrides for a part.
/// Preserves per-section `Vocal(voice = ...)` declarations when the same `part_id`
/// switches voices across sections.
#[derive(Clone, Debug, PartialEq)]
pub struct SectionVoiceMode {
    pub section_id: String,
    pub span: TickSpan,
    pub voice_mode: VoiceMode,
    pub synth_opts: VocalSynthOptions,
}

#[derive(Clone, Debug)]
pub struct CompiledWorkspace {
    pub root_dir: PathBuf,
    pub target_path: PathBuf,
    pub loaded_files: Vec<PathBuf>,
    pub topology: SessionTopology,
    pub parts: BTreeMap<String, PartScore>,
    pub part_voice_modes: BTreeMap<String, VoiceMode>,
    /// Span/section-keyed voice modes and vocal synthesis options per `part_id`.
    pub part_section_voice_modes: BTreeMap<String, Vec<SectionVoiceMode>>,
    /// Per-device vocal synthesis options extracted from `vocal.synth(...)` calls.
    pub device_vocal_opts: BTreeMap<NodeId, VocalSynthOptions>,
    pub part_performance: BTreeMap<String, PartPerformanceData>,
    pub check_assertions: Vec<CheckAssertionResult>,
    /// Non-fatal diagnostics; the workspace is still renderable.
    pub warnings: Vec<Diagnostic>,
    pub patches: BTreeMap<String, CompiledPatch>,
    pub assets: BTreeMap<String, String>,
    pub sources: BTreeMap<PathBuf, String>,
}

impl CompiledWorkspace {
    /// Returns the active section-scoped voice mode & vocal synthesis options for
    /// `part_id` at `tick`, if any section entry covers `tick`.
    pub fn section_voice_mode_at(
        &self,
        part_id: &str,
        tick: ScoreTick,
    ) -> Option<&SectionVoiceMode> {
        self.part_section_voice_modes.get(part_id).and_then(|list| {
            list.iter()
                .rev()
                .find(|entry| tick >= entry.span.start && tick < entry.span.end)
        })
    }

    /// Returns distinct non-empty vocal voice identifiers declared across sections
    /// of `part_id` in chronological order.
    pub fn distinct_vocal_voices(&self, part_id: &str) -> Vec<String> {
        let mut voices = Vec::new();
        if let Some(entries) = self.part_section_voice_modes.get(part_id) {
            for entry in entries {
                if let VoiceMode::Vocal { voice, .. } = &entry.voice_mode
                    && !voice.is_empty()
                    && !voices.contains(voice)
                {
                    voices.push(voice.clone());
                }
            }
        }
        if voices.is_empty()
            && let Some(VoiceMode::Vocal { voice, .. }) = self.part_voice_modes.get(part_id)
            && !voice.is_empty()
        {
            voices.push(voice.clone());
        }
        voices
    }
}

/// Compiles a `.mz` file or multi-file piece directory using spine-first isolation.
pub fn compile_target(path: &Path) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_target_with(path, &mut CompileMemo::default())
}

/// The files [`compile_target`] loads for `path`, in load order (imports before their
/// importers), library modules included, without compiling them. Fails as `compile_target`
/// does when a file cannot be read or an import does not resolve.
pub fn target_source_files(path: &Path) -> Result<Vec<PathBuf>, Vec<Diagnostic>> {
    load_target(path, &mut CompileCosts::default()).map(|loaded| loaded.loaded_files)
}

/// Lightweight AST-level index of sibling `.mz` files in a spine directory,
/// collected during single-file checks so sibling tracks, buses, parts,
/// sidechain keys, automations, mutes, checks, and patches resolve without
/// forcing unused sibling imports.
#[derive(Clone, Debug, Default)]
pub(crate) struct SiblingIndex {
    pub tracks: BTreeSet<String>,
    pub buses: BTreeSet<String>,
    pub parts: BTreeSet<String>,
    /// Sibling tracks whose insert list contains a `gain` insert (`fx.gain` /
    /// `mix.gain` / `.id("gain")`), so `<track>.gain` still warns in single-file
    /// automation checks.
    pub track_has_gain_insert: BTreeSet<String>,
    /// Sibling buses whose insert list contains a `gain` insert.
    pub bus_has_gain_insert: BTreeSet<String>,
}

impl SiblingIndex {
    pub fn has_route(&self, name: &str) -> bool {
        if self.tracks.contains(name) || self.buses.contains(name) {
            return true;
        }
        if let Some((track, _)) = name.split_once('.') {
            return self.tracks.contains(track);
        }
        false
    }
}

/// Extra loading context produced by [`load_target`] and passed into
/// [`compile_pass`]. In-memory compiles default to empty metadata.
#[derive(Clone, Debug, Default)]
struct LoadContext {
    /// Canonical paths of external `spine.mz` files loaded solely as implicit
    /// value providers for an imported file from another directory.
    external_spines: BTreeSet<PathBuf>,
    /// Map from canonical path of an imported module to the canonical path of
    /// its external neighboring `spine.mz` value provider.
    external_spine_for: BTreeMap<PathBuf, PathBuf>,
    /// Canonical paths of sibling `.mz` files loaded during a single-file check
    /// solely because the target references a `patch` declared in them.
    patch_providers: BTreeSet<PathBuf>,
    /// Sibling `.mz` files discovered in a directory compile (excluding
    /// `spine.mz` and `piece.mz`), for unreferenced-file warnings (`W0318`).
    dir_sibling_seeds: Vec<PathBuf>,
    /// AST-scanned declarations from sibling files not lowered in a single-file
    /// check beside `spine.mz`.
    sibling_index: SiblingIndex,
}

/// What loading a target produced: every file it reads, with their text and resolved imports.
struct LoadedTarget {
    root_dir: PathBuf,
    loaded_files: Vec<PathBuf>,
    sources: BTreeMap<PathBuf, String>,
    import_map: BTreeMap<(PathBuf, String), PathBuf>,
    context: LoadContext,
}

fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn declares_own_piece_or_form(file: &SourceFile) -> bool {
    file.items
        .iter()
        .any(|item| matches!(item, Item::Piece(_) | Item::Form(_)))
}

fn has_piece_items(file: &SourceFile) -> bool {
    file.items.iter().any(|item| {
        matches!(
            item,
            Item::Piece(_)
                | Item::Pickup(_)
                | Item::Tail(_)
                | Item::Meter(_)
                | Item::Tempo(_)
                | Item::Key(_)
                | Item::Form(_)
                | Item::Harmony(_)
                | Item::Part(_)
                | Item::Override(_)
                | Item::Track(_)
                | Item::Bus(_)
                | Item::Automate(_)
                | Item::Mute(_)
                | Item::Check(_)
        )
    })
}

fn top_level_value_names(file: &SourceFile) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for item in &file.items {
        match item {
            Item::Asset(a) => {
                names.insert(a.name.name.clone());
            }
            Item::Let(l) => {
                names.insert(l.name.name.clone());
            }
            Item::Fn(f) => {
                names.insert(f.name.name.clone());
            }
            Item::Patch(p) => {
                names.insert(p.name.name.clone());
            }
            _ => {}
        }
    }
    names
}

fn module_unresolved_free_vars(file: &SourceFile) -> BTreeSet<String> {
    let mut free = FreeVars::default();
    let mut own = BTreeSet::new();
    for item in &file.items {
        match item {
            Item::Use(u) => {
                if let Some(a) = &u.alias {
                    own.insert(a.name.clone());
                }
            }
            Item::Asset(a) => {
                own.insert(a.name.name.clone());
            }
            Item::Let(l) => {
                own.insert(l.name.name.clone());
            }
            Item::Fn(f) => {
                own.insert(f.name.name.clone());
            }
            Item::Patch(p) => {
                own.insert(p.name.name.clone());
            }
            Item::Part(p) => {
                own.insert(p.name.name.clone());
            }
            Item::Track(t) => {
                own.insert(t.name.name.clone());
            }
            Item::Bus(b) => {
                own.insert(b.name.name.clone());
            }
            _ => {}
        }
        free.item(item);
    }
    free.names
        .into_keys()
        .filter(|n| !own.contains(n))
        .collect()
}

fn expr_is_gain_insert(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Call { callee, args } => match &callee.kind {
            ExprKind::Field { field, .. } if field.name == "gain" => true,
            ExprKind::Field { field, .. } if field.name == "id" => args
                .first()
                .is_some_and(|a| matches!(&a.value.kind, ExprKind::StringLit(s) if s == "gain")),
            ExprKind::Ident(name) if name == "gain" => true,
            ExprKind::Ident(name) if name == "fx" => args
                .first()
                .is_some_and(|a| matches!(&a.value.kind, ExprKind::StringLit(s) if s == "fx.gain")),
            _ => false,
        },
        ExprKind::List(items) => items.iter().any(expr_is_gain_insert),
        ExprKind::Spread(inner) => expr_is_gain_insert(inner),
        _ => false,
    }
}

fn index_sibling_ast(file: &SourceFile, index: &mut SiblingIndex) {
    for item in &file.items {
        match item {
            Item::Track(t) => {
                index.tracks.insert(t.name.name.clone());
                if t.inserts.iter().any(expr_is_gain_insert) {
                    index.track_has_gain_insert.insert(t.name.name.clone());
                }
            }
            Item::Bus(b) => {
                index.buses.insert(b.name.name.clone());
                if b.inserts.iter().any(expr_is_gain_insert) {
                    index.bus_has_gain_insert.insert(b.name.name.clone());
                }
            }
            Item::Part(p) => {
                index.parts.insert(p.name.name.clone());
            }
            _ => {}
        }
    }
}

impl CompileCosts {
    fn read_source(&mut self, path: &Path) -> std::io::Result<String> {
        let src = std::fs::read_to_string(path)?;
        self.source_bytes += src.len() as u64;
        Ok(src)
    }

    fn parse_source(&mut self, path: &str, src: &str) -> ParseOutput {
        let start = Instant::now();
        let out = parse(path, src);
        self.parse += start.elapsed();
        out
    }
}

/// Reads `path` (a `.mz` file or a piece directory, spine-first) and its imports.
fn load_target(path: &Path, costs: &mut CompileCosts) -> Result<LoadedTarget, Vec<Diagnostic>> {
    let mut diagnostics = Vec::new();
    let mut context = LoadContext::default();
    let mut active_spine_canon: Option<PathBuf> = None;
    let (root_dir, seed_files): (PathBuf, Vec<PathBuf>) = if path.is_dir() {
        let mut files = Vec::new();
        let spine = path.join("spine.mz");
        let piece = path.join("piece.mz");
        if spine.is_file() {
            active_spine_canon = Some(canonical_or_self(&spine));
            files.push(spine.clone());
        }
        if piece.is_file() {
            files.push(piece.clone());
        }
        let mut rest = Vec::new();
        match std::fs::read_dir(path) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_file()
                        && p.extension().is_some_and(|e| e == "mz")
                        && p != spine
                        && p != piece
                    {
                        rest.push(p);
                    }
                }
            }
            Err(e) => {
                diagnostics.push(io_diag(path, format!("failed to read directory: {e}")));
                return Err(diagnostics);
            }
        }
        rest.sort();
        context.dir_sibling_seeds = rest.clone();
        files.extend(rest);
        (path.to_path_buf(), files)
    } else {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        let mut files = Vec::new();
        let standalone = costs
            .read_source(path)
            .ok()
            .map(|src| {
                declares_own_piece_or_form(&costs.parse_source(&path.to_string_lossy(), &src).file)
            })
            .unwrap_or(false);
        if file_name != "spine.mz" && !standalone {
            let spine = parent.join("spine.mz");
            if spine.is_file() {
                active_spine_canon = Some(canonical_or_self(&spine));
                files.push(spine);
            }
        } else if file_name == "spine.mz" {
            active_spine_canon = Some(canonical_or_self(path));
        }
        files.push(path.to_path_buf());
        (parent, files)
    };

    let mut loaded_files = Vec::new();
    let mut sources = BTreeMap::new();
    let mut import_map: BTreeMap<(PathBuf, String), PathBuf> = BTreeMap::new();
    let mut visited = BTreeSet::new();
    let mut import_stack = Vec::new();

    for seed in &seed_files {
        load_file_recursive(
            costs,
            seed,
            &root_dir,
            active_spine_canon.as_deref(),
            false,
            &mut visited,
            &mut import_stack,
            &mut loaded_files,
            &mut sources,
            &mut import_map,
            &mut context,
            &mut diagnostics,
        );
    }

    // For a single-file check beside `spine.mz`, scan sibling `.mz` files in
    // the spine directory so sibling tracks, buses, parts, sidechain keys,
    // automation/check targets, and referenced sibling patches resolve cleanly.
    let single_file_beside_spine = !path.is_dir()
        && active_spine_canon.is_some()
        && path.file_name().and_then(|s| s.to_str()) != Some("spine.mz");
    if diagnostics.is_empty() && single_file_beside_spine {
        let mut sibling_paths = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&root_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() && p.extension().is_some_and(|e| e == "mz") {
                    let norm = canonical_or_self(&p);
                    if !visited.contains(&norm) {
                        sibling_paths.push(p);
                    }
                }
            }
        }
        sibling_paths.sort();

        // Collect all free variables referenced by the target file and its imports
        // that are not already declared in any loaded file.
        let mut loaded_defined: BTreeSet<String> = BTreeSet::new();
        let mut loaded_free: BTreeSet<String> = BTreeSet::new();
        for lf in &loaded_files {
            if let Some(src) = sources.get(lf) {
                let ast = costs.parse_source(&lf.to_string_lossy(), src).file;
                loaded_defined.extend(top_level_value_names(&ast));
                loaded_free.extend(module_unresolved_free_vars(&ast));
            }
        }
        let needed_names: BTreeSet<String> = loaded_free
            .into_iter()
            .filter(|n| !loaded_defined.contains(n))
            .collect();

        let mut sibling_patch_files: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for sib in &sibling_paths {
            let Ok(src) = costs.read_source(sib) else {
                continue;
            };
            let ast = costs.parse_source(&sib.to_string_lossy(), &src).file;
            if declares_own_piece_or_form(&ast) {
                continue;
            }
            index_sibling_ast(&ast, &mut context.sibling_index);
            for item in &ast.items {
                if let Item::Patch(pd) = item {
                    sibling_patch_files
                        .entry(pd.name.name.clone())
                        .or_default()
                        .push(sib.clone());
                }
            }
        }

        // Load only sibling files that uniquely supply a `patch` referenced by
        // the target file, inserting them before `target_path` so their `let`s
        // and `patch`es are evaluated before the target uses them.
        let mut providers_to_load: Vec<PathBuf> = Vec::new();
        for name in &needed_names {
            if let Some(files) = sibling_patch_files.get(name)
                && files.len() == 1
                && !providers_to_load.contains(&files[0])
            {
                providers_to_load.push(files[0].clone());
            }
        }
        if !providers_to_load.is_empty() {
            let target_pos = loaded_files
                .iter()
                .position(|p| canonical_or_self(p) == canonical_or_self(path))
                .unwrap_or(loaded_files.len());
            let mut provider_files = Vec::new();
            for prov in providers_to_load {
                let norm = canonical_or_self(&prov);
                context.patch_providers.insert(norm);
                load_file_recursive(
                    costs,
                    &prov,
                    &root_dir,
                    active_spine_canon.as_deref(),
                    false,
                    &mut visited,
                    &mut import_stack,
                    &mut provider_files,
                    &mut sources,
                    &mut import_map,
                    &mut context,
                    &mut diagnostics,
                );
            }
            loaded_files.splice(target_pos..target_pos, provider_files);
        }
    }

    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }
    Ok(LoadedTarget {
        root_dir,
        loaded_files,
        sources,
        import_map,
        context,
    })
}

/// [`compile_target`] reading and filling `memo` (see [`crate::CompileSession`]).
pub(crate) fn compile_target_with(
    path: &Path,
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let load_start = Instant::now();
    let LoadedTarget {
        root_dir,
        loaded_files,
        sources,
        import_map,
        context,
    } = load_target(path, &mut memo.costs)?;
    memo.costs.load = load_start.elapsed().saturating_sub(memo.costs.parse);
    compile_loaded_sources_with_imports(
        root_dir,
        path.to_path_buf(),
        loaded_files,
        sources,
        import_map,
        context,
        memo,
    )
}

/// Compiles an in-memory `.mz` source string directly into a `CompiledWorkspace`.
pub fn compile_source_str(file: &str, src: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_source_str_with(file, src, &mut CompileMemo::default())
}

/// [`compile_source_str`] reading and filling `memo`.
pub(crate) fn compile_source_str_with(
    file: &str,
    src: &str,
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let pb = PathBuf::from(file);
    let root_dir = pb
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let mut sources = BTreeMap::new();
    sources.insert(pb.clone(), src.to_owned());
    compile_loaded_sources_with(root_dir, pb.clone(), vec![pb], sources, memo)
}

#[allow(clippy::too_many_arguments)]
fn load_file_recursive(
    costs: &mut CompileCosts,
    path: &Path,
    root_dir: &Path,
    active_spine_canon: Option<&Path>,
    is_imported: bool,
    visited: &mut BTreeSet<PathBuf>,
    import_stack: &mut Vec<PathBuf>,
    loaded_files: &mut Vec<PathBuf>,
    sources: &mut BTreeMap<PathBuf, String>,
    import_map: &mut BTreeMap<(PathBuf, String), PathBuf>,
    context: &mut LoadContext,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let norm = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(norm.clone()) {
        return;
    }
    let src = match costs.read_source(path) {
        Ok(s) => s,
        Err(e) => {
            diagnostics.push(io_diag(path, format!("failed to read source file: {e}")));
            return;
        }
    };
    let parsed = costs.parse_source(&path.to_string_lossy(), &src);
    let importer_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(root_dir);
    let file = path.to_string_lossy().to_string();

    let mut explicit_imports: BTreeSet<PathBuf> = BTreeSet::new();
    let mut bare_import_exports: BTreeSet<String> = BTreeSet::new();
    import_stack.push(norm.clone());
    for item in &parsed.file.items {
        if let Item::Use(u) = item {
            let found = match find_source_import(u, path, importer_dir, root_dir) {
                Ok(found) => found,
                Err(diagnostic) => {
                    diagnostics.push(diagnostic);
                    continue;
                }
            };
            if let Some(project_file) = &found.shadowed_by {
                diagnostics.push(
                    BindIssue::ShadowsStd {
                        import: u.path.clone(),
                        project_file: display_in_root(project_file, root_dir),
                    }
                    .diagnostic(&file, u.span),
                );
            }
            let resolved = found.path;
            let resolved_norm =
                std::fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
            if let Some(at) = import_stack.iter().position(|p| *p == resolved_norm) {
                let mut chain: Vec<String> = import_stack[at..]
                    .iter()
                    .map(|p| display_in_root(p, root_dir))
                    .collect();
                chain.push(display_in_root(&resolved_norm, root_dir));
                diagnostics.push(BindIssue::ImportCycle { chain }.diagnostic(&file, u.span));
                continue;
            }
            explicit_imports.insert(resolved_norm);
            import_map.insert((path.to_path_buf(), u.path.clone()), resolved.clone());
            load_file_recursive(
                costs,
                &resolved,
                root_dir,
                active_spine_canon,
                true,
                visited,
                import_stack,
                loaded_files,
                sources,
                import_map,
                context,
                diagnostics,
            );
            if u.alias.is_none()
                && let Some(imp_src) = sources.get(&resolved)
            {
                let imp_ast = costs
                    .parse_source(&resolved.to_string_lossy(), imp_src)
                    .file;
                bare_import_exports.extend(top_level_value_names(&imp_ast));
            }
        }
    }

    // When a file is imported via `use` from outside its spine directory (or by
    // a standalone bench file that did not adopt that directory's `spine.mz`),
    // only pull in its neighboring `spine.mz` as a value-only provider if the
    // imported file actually references names exported by that `spine.mz`.
    // Library-only helpers sitting next to a `spine.mz` stay completely
    // decoupled from it (`E0384` avoided).
    if is_imported && !declares_own_piece_or_form(&parsed.file) {
        let neighbor_spine = importer_dir.join("spine.mz");
        if neighbor_spine.is_file() {
            let neighbor_norm = canonical_or_self(&neighbor_spine);
            let is_self = neighbor_norm == norm;
            let is_active = active_spine_canon.is_some_and(|s| s == neighbor_norm);
            let already_explicit = explicit_imports.contains(&neighbor_norm);
            let in_cycle = import_stack.contains(&neighbor_norm);
            if !is_self
                && !is_active
                && !already_explicit
                && !in_cycle
                && let Ok(spine_src) = costs.read_source(&neighbor_spine)
            {
                let spine_ast = costs
                    .parse_source(&neighbor_spine.to_string_lossy(), &spine_src)
                    .file;
                let spine_exports = top_level_value_names(&spine_ast);
                let free = module_unresolved_free_vars(&parsed.file);
                let needs_neighbor_spine = free
                    .iter()
                    .any(|n| !bare_import_exports.contains(n) && spine_exports.contains(n));
                if needs_neighbor_spine {
                    context.external_spines.insert(neighbor_norm.clone());
                    context
                        .external_spine_for
                        .insert(norm.clone(), neighbor_norm);
                    load_file_recursive(
                        costs,
                        &neighbor_spine,
                        root_dir,
                        active_spine_canon,
                        true,
                        visited,
                        import_stack,
                        loaded_files,
                        sources,
                        import_map,
                        context,
                        diagnostics,
                    );
                }
            }
        }
    }
    import_stack.pop();

    loaded_files.push(path.to_path_buf());
    sources.insert(path.to_path_buf(), src);
}

/// `path` relative to the project root when it lies inside it.
fn display_in_root(path: &Path, root_dir: &Path) -> String {
    let root = std::fs::canonicalize(root_dir).unwrap_or_else(|_| root_dir.to_path_buf());
    let full = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    full.strip_prefix(&root)
        .unwrap_or(&full)
        .to_string_lossy()
        .to_string()
}

/// A resolved `use` path.
pub(crate) struct ResolvedImport {
    pub path: PathBuf,
    /// A file of the project that sits where this `std/` or `packs/` import
    /// would have resolved had the library not been found first.
    pub shadowed_by: Option<PathBuf>,
}

/// Resolve a syntax-only source import with the same search rules as compilation.
pub fn resolve_source_import(
    import: &UseDecl,
    importer: &Path,
    root: &Path,
) -> Result<PathBuf, Diagnostic> {
    let dir = importer
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(root);
    find_source_import(import, importer, dir, root).map(|found| found.path)
}

fn find_source_import(
    import: &UseDecl,
    importer: &Path,
    importer_dir: &Path,
    root: &Path,
) -> Result<ResolvedImport, Diagnostic> {
    match resolve_import(&import.path, importer_dir, root) {
        Ok(Some(found)) => Ok(found),
        unresolved => Err(BindIssue::ModuleNotLoaded {
            import: import.path.clone(),
            reason: unresolved.err(),
        }
        .diagnostic(&importer.to_string_lossy(), import.span)),
    }
}

/// Resolves a `use` path. `Err` carries why a module this binary embeds could not be loaded
/// from its built-in copy.
fn resolve_import(
    rel: &str,
    importer_dir: &Path,
    root_dir: &Path,
) -> Result<Option<ResolvedImport>, String> {
    let mz_std_dir = std::env::var_os("MZ_STD_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let current_exe = std::env::current_exe().ok();
    let cwd = std::env::current_dir().ok();
    let xdg_data_root = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local").join("share"))
        })
        .map(|d| d.join("mz"));
    let library_cache = crate::library::default_cache_root();
    resolve_import_with_env(
        rel,
        importer_dir,
        root_dir,
        &ImportEnv {
            mz_std_dir: mz_std_dir.as_deref(),
            current_exe: current_exe.as_deref(),
            cwd: cwd.as_deref(),
            xdg_data_root: xdg_data_root.as_deref(),
            library_cache: library_cache.as_deref(),
        },
    )
}

fn resolve_import_path(
    rel: &str,
    importer_dir: &Path,
    root_dir: &Path,
) -> Result<Option<PathBuf>, String> {
    resolve_import(rel, importer_dir, root_dir).map(|r| r.map(|r| r.path))
}

/// Where library imports are looked for, in resolution order.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ImportEnv<'a> {
    /// `$MZ_STD_DIR`.
    pub mz_std_dir: Option<&'a Path>,
    /// This executable; its ancestors are searched.
    pub current_exe: Option<&'a Path>,
    /// The working directory; it and its ancestors are searched last.
    pub cwd: Option<&'a Path>,
    /// `$XDG_DATA_HOME/mz`.
    pub xdg_data_root: Option<&'a Path>,
    /// Where the built-in library is written (`$XDG_CACHE_HOME/mz/library`).
    pub library_cache: Option<&'a Path>,
}

#[cfg(test)]
pub(crate) fn resolve_import_path_with_env(
    rel: &str,
    importer_dir: &Path,
    root_dir: &Path,
    env: &ImportEnv<'_>,
) -> Option<PathBuf> {
    resolve_import_with_env(rel, importer_dir, root_dir, env)
        .expect("library cache")
        .map(|r| r.path)
}

/// Whether `rel` names a library module (`std/...` or `packs/...`). Those
/// resolve against the toolchain before the project, so a project file can
/// never silently replace one.
pub(crate) fn is_library_import(rel: &str) -> bool {
    rel.starts_with("std/") || rel.starts_with("packs/")
}

pub(crate) fn resolve_import_with_env(
    rel: &str,
    importer_dir: &Path,
    root_dir: &Path,
    env: &ImportEnv<'_>,
) -> Result<Option<ResolvedImport>, String> {
    let ImportEnv {
        mz_std_dir,
        current_exe,
        cwd,
        xdg_data_root,
        library_cache,
    } = *env;
    let candidates: Vec<String> = if rel.ends_with(".mz") {
        vec![rel.to_owned()]
    } else {
        vec![rel.to_owned(), format!("{rel}.mz")]
    };
    let probe_dir = |dir: &Path| -> Option<PathBuf> {
        for c in &candidates {
            let probe = dir.join(c);
            if probe.is_file() {
                return Some(probe);
            }
        }
        None
    };

    // The importing file's directory, then the project root.
    let probe_project = || probe_dir(importer_dir).or_else(|| probe_dir(root_dir));
    // Ancestors of the project root.
    let probe_root_ancestors = || {
        let mut cur = std::fs::canonicalize(root_dir).ok()?;
        for _ in 0..8 {
            if let Some(found) = probe_dir(&cur) {
                return Some(found);
            }
            if !cur.pop() {
                break;
            }
        }
        None
    };
    // `$MZ_STD_DIR` (checking `$MZ_STD_DIR/<rel>`, `$MZ_STD_DIR/std/<rel>`,
    // and `$MZ_STD_DIR/<rel without std/>` when `$MZ_STD_DIR` points directly at `std/`).
    let probe_std_dir = || {
        let std_dir = mz_std_dir?;
        if let Some(found) = probe_dir(std_dir) {
            return Some(found);
        }
        for c in &candidates {
            let nested = std_dir.join("std").join(c);
            if nested.is_file() {
                return Some(nested);
            }
            if let Some(stripped) = c.strip_prefix("std/") {
                let direct = std_dir.join(stripped);
                if direct.is_file() {
                    return Some(direct);
                }
            }
        }
        None
    };
    // `current_exe()` parent ancestors (up to 6 levels so `target/debug/mz`
    // and `target/debug/deps/<test>` automatically locate repo `{std,packs}`).
    let probe_exe = || {
        let exe = current_exe?;
        let mut bases = Vec::new();
        if let Ok(canon) = std::fs::canonicalize(exe) {
            bases.push(canon);
        }
        bases.push(exe.to_path_buf());
        for mut cur in bases {
            if !cur.pop() {
                continue;
            }
            for _ in 0..6 {
                if let Some(found) = probe_dir(&cur) {
                    return Some(found);
                }
                if !cur.pop() {
                    break;
                }
            }
        }
        None
    };
    // Current working directory and its ancestors.
    let probe_cwd = || {
        let mut cur = cwd?.to_path_buf();
        for _ in 0..8 {
            if let Some(found) = probe_dir(&cur) {
                return Some(found);
            }
            if !cur.pop() {
                break;
            }
        }
        None
    };
    // `$XDG_DATA_HOME/mz` or `~/.local/share/mz`.
    let probe_xdg = || xdg_data_root.and_then(probe_dir);
    let plain = |path: PathBuf| ResolvedImport {
        path,
        shadowed_by: None,
    };

    if is_library_import(rel) {
        // The toolchain's copy wins; a different project file at the same
        // path is reported instead of replacing it. The copy built into this
        // binary comes after every installed one.
        let mut toolchain = probe_std_dir().or_else(probe_exe).or_else(probe_xdg);
        if toolchain.is_none() {
            for c in &candidates {
                if let Some(path) = crate::library::materialize(library_cache, c)? {
                    toolchain = Some(path);
                    break;
                }
            }
        }
        if let Some(path) = toolchain {
            let same =
                |a: &Path, b: &Path| std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok();
            let shadowed_by = probe_project().filter(|local| !same(local, &path));
            return Ok(Some(ResolvedImport { path, shadowed_by }));
        }
        return Ok(probe_project()
            .or_else(probe_root_ancestors)
            .or_else(probe_cwd)
            .map(plain));
    }

    Ok(probe_project()
        .or_else(probe_root_ancestors)
        .or_else(probe_std_dir)
        .or_else(probe_exe)
        .or_else(probe_cwd)
        .or_else(probe_xdg)
        .map(plain))
}

/// Compiles an in-memory source set (see [`crate::CompileSession::compile_sources`]) reading
/// and filling `memo`.
pub(crate) fn compile_loaded_sources_with(
    root_dir: PathBuf,
    target_path: PathBuf,
    loaded_files: Vec<PathBuf>,
    sources: BTreeMap<PathBuf, String>,
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let mut context = LoadContext::default();
    let spine_path = root_dir.join("spine.mz");
    let spine_canon = canonical_or_self(&spine_path);
    let target_canon = canonical_or_self(&target_path);
    let has_spine = loaded_files
        .iter()
        .any(|p| canonical_or_self(p) == spine_canon);
    if !target_path.is_dir() && has_spine && target_canon != spine_canon {
        let loaded_canons: BTreeSet<PathBuf> =
            loaded_files.iter().map(|p| canonical_or_self(p)).collect();
        if let Ok(entries) = std::fs::read_dir(&root_dir) {
            let mut siblings: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.extension().is_some_and(|e| e == "mz")
                        && !loaded_canons.contains(&canonical_or_self(p))
                })
                .collect();
            siblings.sort();
            for sib in siblings {
                if let Ok(src) = std::fs::read_to_string(&sib) {
                    let ast = parse(&sib.to_string_lossy(), &src).file;
                    if !declares_own_piece_or_form(&ast) {
                        index_sibling_ast(&ast, &mut context.sibling_index);
                    }
                }
            }
        }
    }
    compile_loaded_sources_with_imports(
        root_dir,
        target_path,
        loaded_files,
        sources,
        BTreeMap::new(),
        context,
        memo,
    )
}

/// What one compile pass produced.
enum PassOutcome {
    Done(Box<CompiledWorkspace>),
    /// The piece has no `form`; its parts need this many bars.
    Measured(u32),
}

/// Section end used while measuring a piece without `form`: nothing is cut.
const OPEN_END: ScoreTick = ScoreTick(i64::MAX / 4);

/// Compiles on a thread with [`DEEP_EVAL_STACK_BYTES`] of stack, so `.mz`
/// recursion may nest [`crate::eval::DEEP_CALL_LIMIT`] calls and runaway recursion ends in a
/// diagnostic instead of overflowing the caller's stack.
fn compile_loaded_sources_with_imports(
    root_dir: PathBuf,
    target_path: PathBuf,
    loaded_files: Vec<PathBuf>,
    sources: BTreeMap<PathBuf, String>,
    import_map: BTreeMap<(PathBuf, String), PathBuf>,
    context: LoadContext,
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let result = on_deep_stack({
        let target_path = target_path.clone();
        move || {
            compile_on_this_thread(
                root_dir,
                target_path,
                loaded_files,
                sources,
                import_map,
                context,
                memo,
            )
        }
    });
    match result {
        Ok(compiled) => compiled,
        Err(e) => Err(vec![io_diag(
            &target_path,
            format!("could not start the evaluation thread: {e}"),
        )]),
    }
}

thread_local! {
    /// Set on a thread [`on_deep_stack`] started.
    static ON_DEEP_STACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` on a thread with [`DEEP_EVAL_STACK_BYTES`] of stack and waits for it; on
/// such a thread already, runs it in place. The thread is scoped, so `f` may borrow
/// from the caller.
pub(crate) fn on_deep_stack<R: Send>(f: impl FnOnce() -> R + Send) -> std::io::Result<R> {
    if ON_DEEP_STACK.with(std::cell::Cell::get) {
        return Ok(f());
    }
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("mz-eval".to_owned())
            .stack_size(DEEP_EVAL_STACK_BYTES)
            .spawn_scoped(scope, move || {
                ON_DEEP_STACK.with(|on| on.set(true));
                f()
            })?;
        Ok(handle
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
    })
}

fn compile_on_this_thread(
    root_dir: PathBuf,
    target_path: PathBuf,
    loaded_files: Vec<PathBuf>,
    sources: BTreeMap<PathBuf, String>,
    import_map: BTreeMap<(PathBuf, String), PathBuf>,
    context: LoadContext,
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let mut pass = |main_bars: Option<u32>| {
        compile_pass(
            &root_dir,
            &target_path,
            &loaded_files,
            &sources,
            &import_map,
            &context,
            main_bars,
            memo,
        )
    };
    match pass(None)? {
        PassOutcome::Done(ws) => Ok(*ws),
        // A piece without `form` is as long as its longest part. Compile again
        // at that length so every section query and span agrees with it.
        PassOutcome::Measured(bars) => match pass(Some(bars))? {
            PassOutcome::Done(ws) => Ok(*ws),
            PassOutcome::Measured(_) => unreachable!("a fixed length is not measured again"),
        },
    }
}

fn item_is_pub(item: &Item) -> bool {
    match item {
        Item::Asset(d) => d.is_pub,
        Item::Let(d) => d.is_pub,
        Item::Fn(d) => d.is_pub,
        Item::Patch(d) => d.is_pub,
        Item::Part(d) => d.is_pub,
        Item::Track(d) => d.is_pub,
        Item::Bus(d) => d.is_pub,
        _ => false,
    }
}

fn push_unique(diagnostics: &mut Vec<Diagnostic>, diag: Diagnostic) {
    if !diagnostics.contains(&diag) {
        diagnostics.push(diag);
    }
}

/// Records `issue` as an error in `diagnostics` or as a warning on `eval`.
fn report(
    issue: BindIssue,
    file: &str,
    span: ByteSpan,
    diagnostics: &mut Vec<Diagnostic>,
    eval: &mut Evaluator,
) {
    let diag = issue.diagnostic(file, span);
    if diag.severity == DiagnosticSeverity::Warning {
        push_unique(&mut eval.warnings, diag);
    } else {
        push_unique(diagnostics, diag);
    }
}

/// The value a module alias evaluates to: the module's own declarations, its
/// declared parts, its track and bus names, and dedicated `.tracks` / `.buses`
/// sub-namespaces for tracks/buses shadowed by local bindings.
fn module_alias_value(eval: &Evaluator, scopes: &Scopes, target: &str) -> Value {
    let mut out = BTreeMap::new();
    if let (Some(scope), Some(env)) = (scopes.modules.get(target), eval.modules.get(target)) {
        let names = scope
            .exports()
            .map(|(n, _)| n)
            .chain(scope.routing.iter())
            .chain(scope.own_parts.iter());
        for name in names {
            if let Some(v) = env.get(name) {
                out.insert(name.clone(), v.clone());
            }
        }
        if !scope.tracks.is_empty() && !out.contains_key("tracks") {
            let tracks_map: BTreeMap<String, Value> = scope
                .tracks
                .iter()
                .map(|t| (t.clone(), Value::Str(t.clone())))
                .collect();
            out.insert("tracks".to_owned(), Value::module(tracks_map));
        }
        if !scope.buses.is_empty() && !out.contains_key("buses") {
            let buses_map: BTreeMap<String, Value> = scope
                .buses
                .iter()
                .map(|b| (b.clone(), Value::Str(b.clone())))
                .collect();
            out.insert("buses".to_owned(), Value::module(buses_map));
        }
    }
    Value::module(out)
}

/// Binds what `mod_key` imports from the modules evaluated so far. With
/// `only`, rebinds just what comes from that module.
fn bind_imports(eval: &mut Evaluator, scopes: &Scopes, mod_key: &str, only: Option<&str>) {
    let Some(scope) = scopes.modules.get(mod_key) else {
        return;
    };
    for (name, binding) in &scope.names {
        let value = match binding {
            Binding::Import { origin } if only.is_none_or(|o| o == origin) => {
                eval.modules.get(origin).and_then(|m| m.get(name)).cloned()
            }
            Binding::Own {
                kind: DeclKind::Alias,
                target: Some(target),
                ..
            } if only.is_none_or(|o| o == target) => Some(module_alias_value(eval, scopes, target)),
            _ => None,
        };
        if let Some(v) = value {
            eval.module_env_mut(mod_key).insert(name.clone(), v);
        }
    }
}

/// 0 for a declaration without `in`, 1 for `in name`, 2 for `in name#k`.
fn section_level(sr: Option<&SectionRef>) -> u8 {
    match sr {
        None => 0,
        Some(s) if s.occurrence.is_none() => 1,
        Some(_) => 2,
    }
}

/// The section occurrences `sr` names.
fn resolve_section_ref(spine: &FormSpine, sr: &SectionRef) -> Result<Vec<SectionSpine>, BindIssue> {
    let prefix = format!("{}#", sr.name);
    let all: Vec<&SectionSpine> = spine
        .sections
        .iter()
        .filter(|s| s.id == sr.name || s.id.starts_with(&prefix))
        .collect();
    if all.is_empty() {
        let names: BTreeSet<&str> = spine
            .sections
            .iter()
            .map(|s| s.id.split('#').next().unwrap_or(&s.id))
            .collect();
        return Err(BindIssue::UnknownSection {
            name: sr.name.clone(),
            candidates: nearest(&sr.name, names),
        });
    }
    let Some(k) = sr.occurrence else {
        return Ok(all.into_iter().cloned().collect());
    };
    let target = format!("{}#{k}", sr.name);
    match all.iter().find(|s| s.id == target) {
        Some(s) => Ok(vec![(*s).clone()]),
        None => Err(BindIssue::UnknownOccurrence {
            name: sr.name.clone(),
            occurrence: k,
            count: all.len() as u32,
        }),
    }
}

/// The ticks of `[bars start..end]` (end bar not included) in a bar table, or
/// `None` when the range is reversed, empty or outside the table.
pub(crate) fn bar_window(bars: &[Bar], start_bar: u32, end_bar: u32) -> Option<TickSpan> {
    if start_bar < 1 || end_bar <= start_bar || end_bar as usize - 1 > bars.len() {
        return None;
    }
    let start = bars[start_bar as usize - 1].start;
    let end = bars[end_bar as usize - 2].end;
    Some(TickSpan { start, end })
}

/// The section holding `tick` and the number of the bar of `part` it falls in
/// there, from 1. Past the end of the form, bars of the last section's final
/// meter are counted on.
fn bar_in_section(spine: &FormSpine, part: &str, tick: ScoreTick) -> Option<(String, u32)> {
    let sec = spine
        .section_at(tick)
        .or_else(|| spine.sections.iter().rev().find(|s| s.span.start <= tick))?;
    Some((sec.id.clone(), bar_counted_in(spine, part, sec, tick)))
}

/// Number of the bar of `part` holding `tick`, counted from the start of
/// `sec` (from 1) and on past its end in its last bar's meter.
fn bar_counted_in(spine: &FormSpine, part: &str, sec: &SectionSpine, tick: ScoreTick) -> u32 {
    let bars = spine.part_bars(part, sec);
    let fallback = Meter { beats: 4, unit: 4 };
    BarLines::of_place(
        spine,
        part,
        sec.span.start,
        sec.span.end,
        bars.first().map_or(fallback, |b| b.meter),
    )
    .index_of(tick)
    .max(0) as u32
        + 1
}

/// Id of the section holding `tick`; music past the end belongs to the last one.
fn section_id_at(spine: &FormSpine, tick: ScoreTick) -> Option<&str> {
    spine
        .sections
        .iter()
        .find(|s| tick >= s.span.start && tick < s.span.end)
        .or_else(|| spine.sections.last().filter(|s| tick >= s.span.end))
        .map(|s| s.id.as_str())
}

fn part_kind_name(kind: &PartKind) -> &'static str {
    match kind {
        PartKind::Poly => "Poly",
        PartKind::Mono => "Mono",
        PartKind::MonoLegato => "MonoLegato",
        PartKind::PolyLegato => "PolyLegato",
        PartKind::Drums => "Drums",
        PartKind::Vocal { .. } => "Vocal",
    }
}

/// The spine declarations seen so far, for reporting repeats.
#[derive(Default)]
struct SpineItems {
    /// Item phrase to the file of its first declaration.
    first: BTreeMap<String, String>,
}

impl SpineItems {
    /// Records a declaration of `item`; reports it and returns `false` when
    /// `item` was declared before.
    fn declare(
        &mut self,
        item: String,
        mod_key: &str,
        span: ByteSpan,
        root_dir: &Path,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> bool {
        match self.first.get(&item) {
            None => {
                self.first.insert(item, mod_key.to_owned());
                true
            }
            Some(first) => {
                let first_file =
                    (first != mod_key).then(|| display_in_root(Path::new(first), root_dir));
                let issue = BindIssue::DuplicateSpine { item, first_file };
                diagnostics.push(issue.diagnostic(mod_key, span));
                false
            }
        }
    }
}

/// Mutable state shared by every part declaration and override while lowering.
struct PartLowering {
    parts: BTreeMap<String, PartScore>,
    part_performance: BTreeMap<String, PartPerformanceData>,
    part_patterns: BTreeMap<String, PatternVal>,
    part_section_voice_modes: BTreeMap<String, Vec<SectionVoiceMode>>,
    /// Per part, voicings whose tie leads nowhere; they ring on.
    ringing: BTreeMap<String, BTreeSet<DefId>>,
    /// Where the written music ends; sizes a piece without `form`.
    written_end: ScoreTick,
    /// Per part, starts of `incoming = clip` overrides: notes held into them
    /// stop there.
    clips: BTreeMap<String, BTreeSet<ScoreTick>>,
}

/// One override applied to one section occurrence.
struct OverrideStep {
    decl: usize,
    section: SectionSpine,
    window: TickSpan,
    level: u8,
    place: String,
}

/// Exposes a part as a first-class pattern value to every module of the piece,
/// and refreshes any module aliases pointing at `home`.
fn publish_part(
    name: &str,
    home: &str,
    state: &PartLowering,
    scopes: &Scopes,
    eval: &mut Evaluator,
) {
    let Some(pv) = state.part_patterns.get(name).cloned() else {
        return;
    };
    let pat_rc = Rc::new(pv);
    eval.register_part_pattern(name, &pat_rc);
    for (key, scope) in &scopes.modules {
        let own = matches!(scope.names.get(name), Some(Binding::Own { .. }));
        if (scope.is_project || key == home) && !own {
            eval.module_env_mut(key)
                .insert(name.to_owned(), Value::Pattern(pat_rc.clone()));
        }
    }
    let importers: Vec<String> = scopes
        .modules
        .iter()
        .filter(|(_, scope)| {
            scope.names.values().any(|b| {
                matches!(
                    b,
                    Binding::Own {
                        kind: DeclKind::Alias,
                        target: Some(t),
                        ..
                    } if t == home
                )
            })
        })
        .map(|(k, _)| k.clone())
        .collect();
    for importer in importers {
        bind_imports(eval, scopes, &importer, Some(home));
    }
}

/// The end of the form; a piece without `form` has no end.
fn form_end(spine: &FormSpine) -> i64 {
    spine.sections.last().map_or(OPEN_END.0, |s| s.span.end.0)
}

/// The length of the music written for a place, from its start. A place that
/// ends where the form ends may hold its last notes on into the tail: when
/// everything written past the end is a note struck before the end and still
/// sounding, the music ends at the end of the form and the notes keep their
/// length. Anything else past the end counts, and so does a note held past the
/// end of the tail, which the render would cut off.
fn written_within_form(
    placed_notes: &[PatternNote],
    written: i64,
    span: TickSpan,
    spine: &FormSpine,
) -> i64 {
    // Rounding of uneven tuplets is not an overrun.
    const TOLERANCE: i64 = 64;
    let place_len = span.end.0 - span.start.0;
    let form_end = spine.sections.last().map(|s| s.span.end);
    let ends_the_form = span.end != OPEN_END && Some(span.end) == form_end;
    let held = placed_notes.iter().any(|n| {
        n.at_ticks < span.end.0 && n.at_ticks + n.dur_ticks >= span.start.0 + written - TOLERANCE
    });
    let tail_end = spine.tail_end_tick().0;
    let within_tail = placed_notes
        .iter()
        .all(|n| n.at_ticks + n.dur_ticks <= tail_end + TOLERANCE);
    if written > place_len && ends_the_form && held && within_tail {
        place_len
    } else {
        written
    }
}

/// Reports what did not fit when a pattern was placed: notes past the end of
/// the place, bars of rests past it, and degree notes with no chord.
#[allow(clippy::too_many_arguments)]
fn report_placement(
    placed: &Placed,
    written: i64,
    written_bars: Option<usize>,
    span: TickSpan,
    part: &str,
    place: &str,
    mod_key: &str,
    src: ByteSpan,
    spine: &FormSpine,
    diagnostics: &mut Vec<Diagnostic>,
    eval: &mut Evaluator,
) {
    // Rounding of uneven tuplets is not an overrun.
    const TOLERANCE: i64 = 64;
    let overrun = span.end != OPEN_END && span.start.0 + written > span.end.0 + TOLERANCE;
    if placed.dropped_notes || overrun {
        let fallback = spine
            .meter_at(part, span.start)
            .unwrap_or(Meter { beats: 4, unit: 4 });
        let bars = BarLines::of_place(spine, part, span.start, span.end, fallback);
        let issue = BindIssue::MusicPastSection {
            part: part.to_owned(),
            place: place.to_owned(),
            written_bars: written_bars.map_or_else(
                || bars.count_before(ScoreTick(span.start.0 + written)),
                |n| n as u32,
            ),
            place_bars: bars.count_before(span.end),
            notes_lost: placed.dropped_notes,
        };
        report(issue, mod_key, src, diagnostics, eval);
    }
    if let Some(&tick) = placed.chordless.first()
        && let Some(sec) = spine.section_at(tick)
    {
        let issue = BindIssue::DegreeWithoutChord {
            part: part.to_owned(),
            section: sec.id.clone(),
            bar: bar_counted_in(spine, part, sec, tick),
        };
        report(issue, mod_key, src, diagnostics, eval);
    }
}

/// Reports the problems collected while reading a part block's notation.
fn report_score_issues(
    issues: Vec<ScoreIssue>,
    mod_key: &str,
    diagnostics: &mut Vec<Diagnostic>,
    eval: &mut Evaluator,
) {
    for ScoreIssue { span, kind } in issues {
        match kind {
            ScoreIssueKind::Eval(error) => {
                push_unique(
                    diagnostics,
                    error.to_diagnostic(DiagCode::E0303, mod_key, span),
                );
            }
            ScoreIssueKind::Bind(issue) => report(issue, mod_key, span, diagnostics, eval),
        }
    }
}

/// Whether `p` is a part-wide defaults declaration (no `in <section>`, no pattern
/// expression, no `score` or `drums` body, carrying part-wide `with` modifiers and/or
/// `voicing` policy inherited by every `in <section>` declaration of the same part).
fn is_part_defaults_decl(p: &PartDecl) -> bool {
    p.section.is_none()
        && p.pattern_expr.is_none()
        && p.body.score.is_none()
        && p.body.drums.is_none()
        && (!p.body.modifiers.is_empty() || p.body.voicing.is_some())
}

/// Evaluates a duration expression in a `part` boundary option (`[spill = 2beats]`,
/// `[pickup = 1beats]`) to non-negative score ticks.
fn eval_part_boundary_ticks(
    label: &str,
    expr: &Expr,
    mod_key: &str,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<i64> {
    match eval.eval_in_module(mod_key, expr, &BTreeMap::new()) {
        Ok(v) => match v.as_ticks() {
            Some(t) if t >= 0 => Some(t),
            _ => {
                diagnostics.push(Diagnostic {
                    code: DiagCode::E0346,
                    severity: DiagnosticSeverity::Error,
                    file: mod_key.to_owned(),
                    span: expr.span,
                    message: format!("part `{label}` expects a non-negative duration in beats"),
                });
                None
            }
        },
        Err(msg) => {
            diagnostics.push(eval.error_diagnostic(DiagCode::E0303, mod_key, expr.span, msg));
            None
        }
    }
}

/// Computes the effective placement span for a section with optional `[pickup = ...]` and
/// `[spill]` / `[spill = ...]` boundary options.
fn apply_part_boundary(
    sec_span: TickSpan,
    boundary: &muz_syntax::ast::PartBoundary,
    pickup_ticks: i64,
    spill_max_ticks: Option<i64>,
    open_end: bool,
    spine: &FormSpine,
) -> TickSpan {
    let start = ScoreTick((sec_span.start.0 - pickup_ticks).max(0));
    let end = if open_end {
        OPEN_END
    } else if boundary.spill {
        let last_end = spine.sections.last().map(|s| s.span.end);
        let limit = if Some(sec_span.end) == last_end {
            spine.tail_end_tick()
        } else {
            ScoreTick(form_end(spine))
        };
        match spill_max_ticks {
            Some(max_t) => ScoreTick((sec_span.end.0 + max_t).min(limit.0)),
            None => limit,
        }
    } else {
        sec_span.end
    };
    TickSpan { start, end }
}

/// Lowers one part declaration. `ordinal` counts the earlier declarations of
/// the same part; with the section occurrence it names each place for ids.
#[allow(clippy::too_many_arguments)]
fn lower_part_decl(
    state: &mut PartLowering,
    mod_key: &str,
    p: &PartDecl,
    ordinal: usize,
    secs: &[SectionSpine],
    levels: &BTreeMap<String, u8>,
    default_voicing: Option<score_lower::DegreeVoicing>,
    open_end: bool,
    spine: &FormSpine,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
    bodies: &mut BodyMemo,
) {
    let vm = part_kind_to_voice_mode(&p.kind);
    let level = section_level(p.section.as_ref());
    let effective_voicing = p.body.voicing.or(default_voicing);
    let pickup_ticks = p
        .boundary
        .pickup
        .as_ref()
        .and_then(|e| eval_part_boundary_ticks("pickup", e, mod_key, eval, diagnostics))
        .unwrap_or(0);
    let spill_max_ticks = p
        .boundary
        .spill_max
        .as_ref()
        .and_then(|e| eval_part_boundary_ticks("spill", e, mod_key, eval, diagnostics));
    let crosses_boundary = p.boundary.spill || pickup_ticks > 0;
    // A more specific declaration of the same part owns its section occurrences.
    // Notes intentionally spilled or picked up across a neighbor section boundary are kept.
    let outranked = |tick: ScoreTick, home: TickSpan| {
        if crosses_boundary && (tick < home.start || tick >= home.end) {
            return false;
        }
        section_id_at(spine, tick)
            .and_then(|id| levels.get(id))
            .is_some_and(|l| *l > level)
    };
    let entry = state
        .parts
        .entry(p.name.name.clone())
        .or_insert_with(|| PartScore {
            part_id: p.name.name.clone(),
            events: Vec::new(),
            syllables: Vec::new(),
        });
    let perf_entry = state
        .part_performance
        .entry(p.name.name.clone())
        .or_default();
    let ringing = state.ringing.entry(p.name.name.clone()).or_default();

    if let Some(pat_expr) = &p.pattern_expr {
        match eval.eval_in_module(mod_key, pat_expr, &BTreeMap::new()) {
            Ok(Value::Pattern(pat)) => {
                // Where the pattern is placed: the start of every section
                // occurrence the declaration owns, or once across the form.
                let mut places: Vec<(TickSpan, TickSpan, String, String)> = Vec::new();
                if p.section.is_some() {
                    for sec in secs {
                        if !levels.get(&sec.id).is_some_and(|l| *l > level) {
                            let span = apply_part_boundary(
                                sec.span,
                                &p.boundary,
                                pickup_ticks,
                                spill_max_ticks,
                                open_end,
                                spine,
                            );
                            places.push((
                                span,
                                sec.span,
                                format!("section `{}`", sec.id),
                                format!("decl {ordinal} in {}", sec.id),
                            ));
                        }
                    }
                } else if let (Some(first), Some(last)) =
                    (spine.sections.first(), spine.sections.last())
                {
                    let home = TickSpan {
                        start: first.span.start,
                        end: if open_end { OPEN_END } else { last.span.end },
                    };
                    let span = apply_part_boundary(
                        home,
                        &p.boundary,
                        pickup_ticks,
                        spill_max_ticks,
                        open_end,
                        spine,
                    );
                    places.push((
                        span,
                        home,
                        "the form".to_owned(),
                        format!("decl {ordinal} in the form"),
                    ));
                }
                let mut sec_opts = VocalSynthOptions::default();
                for m in pat.all_modifiers() {
                    if let PerformModifier::Vibrato {
                        rate_hz,
                        depth_cents,
                        delay_s,
                    } = m
                    {
                        sec_opts.vibrato_rate_hz = Some(*rate_hz as f32);
                        sec_opts.vibrato_depth_cents = Some(*depth_cents as f32);
                        sec_opts.vibrato_delay_s = Some(*delay_s as f32);
                    }
                }
                for sec in secs {
                    record_section_voice_mode(
                        &mut state.part_section_voice_modes,
                        &p.name.name,
                        SectionVoiceMode {
                            section_id: sec.id.clone(),
                            span: sec.span,
                            voice_mode: vm.clone(),
                            synth_opts: sec_opts.clone(),
                        },
                    );
                }
                // The pattern's own modifiers came from the expression's `.with(...)`
                // calls; each placement's notes take them, and every scope of the
                // pattern, exactly once.
                let source = ModifierSource {
                    file: mod_key.to_owned(),
                    item_spans: vec![pat_expr.span; pat.modifiers.len()],
                };
                for (span, home, place, scope) in places {
                    // A notation value takes the meters of the bars it is placed in.
                    let written_bars = pat.notation.bars().map(<[_]>::len);
                    let relaid = match eval.relayout_at(&pat, spine, &p.name.name, span.start) {
                        Relayout::Relaid { pattern, overfull } => {
                            if let Some(bar) = overfull {
                                let issue = BindIssue::PatternBarOverfull {
                                    part: p.name.name.clone(),
                                    place: place.clone(),
                                    bar,
                                };
                                report(issue, mod_key, pat_expr.span, diagnostics, eval);
                            }
                            Some(pattern)
                        }
                        Relayout::Same => None,
                        Relayout::Misaligned { bar } => {
                            let issue = BindIssue::PatternBarsMisaligned {
                                part: p.name.name.clone(),
                                place: place.clone(),
                                bar,
                                written_in: eval.default_meter,
                            };
                            report(issue, mod_key, pat_expr.span, diagnostics, eval);
                            None
                        }
                    };
                    let pat: &PatternVal = relaid.as_ref().unwrap_or(&*pat);
                    let placement = Placement {
                        part: &p.name.name,
                        scope: &scope,
                        start: span.start,
                        end: span.end,
                        spine,
                        voicing: effective_voicing,
                    };
                    let placed = score_lower::place(pat, &placement);
                    let written = written_within_form(&placed.notes, pat.span_ticks, span, spine);
                    report_placement(
                        &placed,
                        written,
                        written_bars,
                        span,
                        &p.name.name,
                        &place,
                        mod_key,
                        pat_expr.span,
                        spine,
                        diagnostics,
                        eval,
                    );
                    let Placed {
                        notes,
                        gestures,
                        events,
                        metas,
                        ringing: rings,
                        tone_scopes,
                        tone_sources,
                        ..
                    } = placed;
                    let events: Vec<ScoreEvent> = events
                        .into_iter()
                        .filter(|ev| {
                            let ScoreEvent::Voicing { at, .. } = ev;
                            !outranked(*at, home)
                        })
                        .collect();
                    perf_entry.push_placed_scopes(
                        span,
                        &events,
                        &tone_scopes,
                        &pat.scopes,
                        pat.modifiers.clone(),
                        source.clone(),
                        (mod_key, pat_expr.span),
                    );
                    perf_entry.push_source(mod_key, p.name.span, &events);
                    perf_entry.tone_sources.extend(tone_sources);
                    entry.events.extend(events);
                    perf_entry.tone_meta.extend(metas);
                    perf_entry.gestures.extend(gestures.iter().cloned());
                    ringing.extend(rings);
                    let filled = (span.start.0 + written).min(span.end.0);
                    state.written_end = state.written_end.max(ScoreTick(span.start.0 + written));
                    let chunk = PatternVal {
                        notes: notes
                            .into_iter()
                            .filter(|n| !outranked(ScoreTick(n.at_ticks), home))
                            .collect(),
                        span_ticks: filled,
                        gestures,
                        modifiers: pat.modifiers.clone(),
                        scopes: pat.scopes.clone(),
                        notation: Default::default(),
                    };
                    merge_part_pattern(
                        &mut state.part_patterns,
                        &p.name.name,
                        chunk,
                        Some(source.clone()),
                        form_end(spine),
                    );
                }
            }
            Ok(other) => push_unique(
                diagnostics,
                BindIssue::NotAPattern {
                    part: p.name.name.clone(),
                    found: value_kind(&other),
                }
                .diagnostic(mod_key, pat_expr.span),
            ),
            Err(msg) => {
                diagnostics.push(eval.error_diagnostic(
                    DiagCode::E0303,
                    mod_key,
                    pat_expr.span,
                    msg,
                ));
            }
        }
        return;
    }

    // Spans this declaration is lowered into, with the sections each covers.
    let mut chunks: Vec<(TickSpan, TickSpan, Vec<&SectionSpine>, String, String)> = Vec::new();
    if p.section.is_none() {
        // A block without `in` runs through the whole form.
        if let (Some(first), Some(last)) = (spine.sections.first(), spine.sections.last()) {
            let home = TickSpan {
                start: first.span.start,
                end: last.span.end,
            };
            let span = apply_part_boundary(
                home,
                &p.boundary,
                pickup_ticks,
                spill_max_ticks,
                open_end,
                spine,
            );
            chunks.push((
                span,
                home,
                spine.sections.iter().collect(),
                "the form".to_owned(),
                format!("decl {ordinal} in the form"),
            ));
        }
    } else {
        for sec in secs {
            if levels.get(&sec.id).is_some_and(|l| *l > level) {
                continue;
            }
            let span = apply_part_boundary(
                sec.span,
                &p.boundary,
                pickup_ticks,
                spill_max_ticks,
                open_end,
                spine,
            );
            chunks.push((
                span,
                sec.span,
                vec![sec],
                format!("section `{}`", sec.id),
                format!("decl {ordinal} in {}", sec.id),
            ));
        }
    }
    let lyrics = if chunks.is_empty() {
        None
    } else {
        resolve_part_lyrics(&p.body, mod_key, eval).unwrap_or_else(|d| {
            push_unique(diagnostics, d);
            None
        })
    };
    let clause_spans = if chunks.is_empty() {
        Vec::new()
    } else {
        let (clause, clause_errors) = eval_with_clause(&p.body, mod_key, eval);
        for d in clause_errors {
            push_unique(diagnostics, d);
        }
        clause.spans
    };
    for (span, home, covered, place, scope) in chunks {
        let local_meter = spine
            .meter_at(&p.name.name, span.start)
            .or(covered.first().map(|s| s.meter))
            .unwrap_or(Meter { beats: 4, unit: 4 });
        let mut written = span.start;
        let end = if open_end { OPEN_END } else { span.end };
        let site = BodySite {
            file: mod_key,
            part: &p.name.name,
            body: &p.body,
            lyrics: lyrics.as_ref().map(|(text, _)| text.as_str()),
            start: span.start,
            end,
            meter: local_meter,
            scope: &scope,
            place: &place,
            voicing: effective_voicing,
        };
        let lowered = bodies.lower(site, eval, diagnostics, &mut written, |eval, diags, w| {
            lower_part_body(
                &p.name.name,
                &p.body,
                lyrics.as_ref(),
                effective_voicing,
                span.start,
                end,
                local_meter,
                spine,
                mod_key,
                eval,
                &scope,
                &place,
                diags,
                w,
            )
        });
        state.written_end = state.written_end.max(written);
        for sec in covered {
            record_section_voice_mode(
                &mut state.part_section_voice_modes,
                &p.name.name,
                SectionVoiceMode {
                    section_id: sec.id.clone(),
                    span: sec.span,
                    voice_mode: vm.clone(),
                    synth_opts: lowered.vocal_opts.clone(),
                },
            );
        }
        let events: Vec<ScoreEvent> = lowered
            .events
            .into_iter()
            .filter(|ev| {
                let ScoreEvent::Voicing { at, .. } = ev;
                !outranked(*at, home)
            })
            .collect();
        let clause_source = ModifierSource {
            file: mod_key.to_owned(),
            item_spans: clause_spans.clone(),
        };
        perf_entry.push_placed_scopes(
            span,
            &events,
            &lowered.tone_scopes,
            &lowered.pattern.scopes,
            lowered.perf.modifiers,
            clause_source.clone(),
            (mod_key, p.name.span),
        );
        perf_entry.push_source(mod_key, p.name.span, &events);
        perf_entry.tone_sources.extend(lowered.perf.tone_sources);
        entry.events.extend(events);
        entry.syllables.extend(
            lowered
                .syllables
                .into_iter()
                .filter(|s| !outranked(s.span.start, home)),
        );
        perf_entry.tone_meta.extend(lowered.perf.tone_meta);
        perf_entry.gestures.extend(lowered.perf.gestures);
        ringing.extend(lowered.ringing);
        let mut pat_chunk = lowered.pattern.into_pattern();
        pat_chunk
            .notes
            .retain(|n| !outranked(ScoreTick(n.at_ticks), home));
        merge_part_pattern(
            &mut state.part_patterns,
            &p.name.name,
            pat_chunk,
            Some(clause_source),
            form_end(spine),
        );
    }
}

/// Applies one override step. `ordinal` counts the earlier overrides of the
/// same part; it names the place for ids.
#[allow(clippy::too_many_arguments)]
fn apply_override(
    state: &mut PartLowering,
    mod_key: &str,
    ov: &OverrideDecl,
    step: &OverrideStep,
    ordinal: usize,
    part_voice_modes: &BTreeMap<String, VoiceMode>,
    spine: &FormSpine,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
    bodies: &mut BodyMemo,
) {
    let sec = &step.section;
    let (win_start, win_end) = (step.window.start, step.window.end);
    let entry = state
        .parts
        .entry(ov.part.name.clone())
        .or_insert_with(|| PartScore {
            part_id: ov.part.name.clone(),
            events: Vec::new(),
            syllables: Vec::new(),
        });
    let perf_entry = state
        .part_performance
        .entry(ov.part.name.clone())
        .or_default();
    entry.events.retain(|ev| match ev {
        ScoreEvent::Voicing { at, .. } => *at < win_start || *at >= win_end,
    });
    // Notes struck before the window ring on into it unless the override
    // says `incoming = clip`.
    if ov.incoming == IncomingSustains::Clip {
        score_lower::clip_incoming(&mut entry.events, win_start);
        if let Some(pattern) = state.part_patterns.get_mut(&ov.part.name) {
            score_lower::clip_incoming_notes(&mut pattern.notes, win_start);
        }
        state
            .clips
            .entry(ov.part.name.clone())
            .or_default()
            .insert(win_start);
    }
    let local_meter = spine
        .meter_at(&ov.part.name, win_start)
        .unwrap_or(sec.meter);
    let mut written = win_start;
    let scope = format!("override {ordinal} in {}", sec.id);
    let lyrics = resolve_part_lyrics(&ov.body, mod_key, eval).unwrap_or_else(|d| {
        push_unique(diagnostics, d);
        None
    });
    let (clause, clause_errors) = eval_with_clause(&ov.body, mod_key, eval);
    for d in clause_errors {
        push_unique(diagnostics, d);
    }
    let site = BodySite {
        file: mod_key,
        part: &ov.part.name,
        body: &ov.body,
        lyrics: lyrics.as_ref().map(|(text, _)| text.as_str()),
        start: win_start,
        end: win_end,
        meter: local_meter,
        scope: &scope,
        place: &step.place,
        voicing: ov.body.voicing,
    };
    let lowered = bodies.lower(site, eval, diagnostics, &mut written, |eval, diags, w| {
        lower_part_body(
            &ov.part.name,
            &ov.body,
            lyrics.as_ref(),
            ov.body.voicing,
            win_start,
            win_end,
            local_meter,
            spine,
            mod_key,
            eval,
            &scope,
            &step.place,
            diags,
            w,
        )
    });
    let ov_opts = lowered.vocal_opts;
    if !ov_opts.is_empty() {
        let enclosing = state
            .part_section_voice_modes
            .get(&ov.part.name)
            .and_then(|list| {
                list.iter()
                    .rev()
                    .find(|s| win_start >= s.span.start && win_start < s.span.end)
                    .cloned()
            });
        let mut base_vm = enclosing
            .as_ref()
            .map(|s| s.voice_mode.clone())
            .or_else(|| part_voice_modes.get(&ov.part.name).cloned())
            .unwrap_or(VoiceMode::Poly);
        if let Some(ref ov_voice) = ov_opts.voice
            && !ov_voice.is_empty()
        {
            let mode = match &base_vm {
                VoiceMode::Vocal { mode, .. } => *mode,
                _ => muz_types::VocalMode::Melody,
            };
            base_vm = VoiceMode::Vocal {
                voice: ov_voice.clone(),
                mode,
            };
        }
        let mut merged_opts = enclosing.map(|s| s.synth_opts).unwrap_or_default();
        merged_opts.merge_from(&ov_opts);
        record_section_voice_mode(
            &mut state.part_section_voice_modes,
            &ov.part.name,
            SectionVoiceMode {
                section_id: sec.id.clone(),
                span: TickSpan {
                    start: win_start,
                    end: win_end,
                },
                voice_mode: base_vm,
                synth_opts: merged_opts,
            },
        );
    }
    let clause_source = ModifierSource {
        file: mod_key.to_owned(),
        item_spans: clause.spans,
    };
    perf_entry.push_placed_scopes(
        TickSpan {
            start: win_start,
            end: win_end,
        },
        &lowered.events,
        &lowered.tone_scopes,
        &lowered.pattern.scopes,
        lowered.perf.modifiers,
        clause_source.clone(),
        (mod_key, ov.part.span),
    );
    perf_entry.push_source(mod_key, ov.part.span, &lowered.events);
    perf_entry.tone_sources.extend(lowered.perf.tone_sources);
    entry.events.extend(lowered.events);
    perf_entry.tone_meta.extend(lowered.perf.tone_meta);
    perf_entry.gestures.extend(lowered.perf.gestures);
    state
        .ringing
        .entry(ov.part.name.clone())
        .or_default()
        .extend(lowered.ringing);
    // The words sung in the window go with the notes it replaces, whether or
    // not the override brings words of its own.
    entry
        .syllables
        .retain(|s| s.span.start < win_start || s.span.start >= win_end);
    entry.syllables.extend(lowered.syllables);
    let pv_entry = state.part_patterns.entry(ov.part.name.clone()).or_default();
    pv_entry
        .notes
        .retain(|n| n.at_ticks < win_start.0 || n.at_ticks >= win_end.0);
    let pattern = lowered.pattern.into_pattern();
    let notes = pattern.notes_scoped_into(&mut pv_entry.scopes, Some(clause_source));
    pv_entry.notes.extend(notes);
    pv_entry.notes.sort_by_key(|n| n.at_ticks);
    pv_entry.gestures.extend(pattern.gestures);
    pv_entry.recompute_span_within(form_end(spine));
}

/// The piece declarations of every loaded module, each with the module that
/// declares it. Each spine declaration is kept once (the first).
struct PieceDecls {
    piece_name: String,
    pickup: Option<(String, PickupDecl)>,
    tail: Option<(String, TailDecl)>,
    meter: Option<(String, MeterDecl)>,
    tempo: Option<(String, TempoDecl)>,
    key: Option<(String, KeyDecl)>,
    form: Option<(String, FormDecl)>,
    harmonies: Vec<(String, HarmonyDecl)>,
    parts: Vec<(String, PartDecl)>,
    overrides: Vec<(String, OverrideDecl)>,
    tracks: Vec<(String, TrackDecl)>,
    buses: Vec<(String, BusDecl)>,
    automations: Vec<(String, AutomateDecl)>,
    mutes: Vec<(String, MuteDecl)>,
    checks: Vec<(String, CheckDecl)>,
}

impl PieceDecls {
    /// Collects the piece declarations of every loaded module (a pure AST
    /// scan), reporting each spine declaration written twice.
    fn scan(
        analyses: &[(PathBuf, &ModuleAnalysis)],
        root_dir: &Path,
        target_path: &Path,
        context: &LoadContext,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Self {
        let mut piece_name = target_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("untitled")
            .to_owned();
        let mut pickup_decl: Option<(String, PickupDecl)> = None;
        let mut tail_decl: Option<(String, TailDecl)> = None;
        let mut meter_decl: Option<(String, MeterDecl)> = None;
        let mut tempo_decl: Option<(String, TempoDecl)> = None;
        let mut key_decl: Option<(String, KeyDecl)> = None;
        let mut form_decl: Option<(String, FormDecl)> = None;
        let mut harmonies: Vec<(String, HarmonyDecl)> = Vec::new();
        let mut part_decls: Vec<(String, PartDecl)> = Vec::new();
        let mut override_decls: Vec<(String, OverrideDecl)> = Vec::new();
        let mut track_decls: Vec<(String, TrackDecl)> = Vec::new();
        let mut bus_decls: Vec<(String, BusDecl)> = Vec::new();
        let mut automate_decls: Vec<(String, AutomateDecl)> = Vec::new();
        let mut mute_decls: Vec<(String, MuteDecl)> = Vec::new();
        let mut check_decls: Vec<(String, CheckDecl)> = Vec::new();
        // Each spine declaration, and each section's entry in one, is written
        // once; the first is kept and every other one reported.
        let mut spine_items = SpineItems::default();
        let root_canon = canonical_or_self(root_dir);
        let root_has_spine = analyses.iter().any(|(p, analysis)| {
            let c = canonical_or_self(p);
            !context.external_spines.contains(&c)
                && !context.patch_providers.contains(&c)
                && c.starts_with(&root_canon)
                && analysis.ast.items.iter().any(|it| {
                    matches!(
                        it,
                        Item::Piece(_)
                            | Item::Form(_)
                            | Item::Meter(_)
                            | Item::Tempo(_)
                            | Item::Key(_)
                    )
                })
        });

        for (path, analysis) in analyses {
            let mod_key = path.to_string_lossy().to_string();
            let canon = canonical_or_self(path);
            let skip_all_piece_decls = context.external_spines.contains(&canon)
                || context.patch_providers.contains(&canon);
            let skip_spine_decls = root_has_spine && !canon.starts_with(&root_canon);
            let mut once = |item: String, span: ByteSpan, diags: &mut Vec<Diagnostic>| {
                spine_items.declare(item, &mod_key, span, root_dir, diags)
            };
            for item in &analysis.ast.items {
                if item_is_pub(item) {
                    diagnostics.push(BindIssue::PubRemoved.diagnostic(&mod_key, item.span()));
                }
                if skip_all_piece_decls {
                    continue;
                }
                if skip_spine_decls
                    && matches!(
                        item,
                        Item::Piece(_)
                            | Item::Pickup(_)
                            | Item::Tail(_)
                            | Item::Meter(_)
                            | Item::Tempo(_)
                            | Item::Key(_)
                            | Item::Form(_)
                            | Item::Harmony(_)
                    )
                {
                    continue;
                }
                match item {
                    Item::Piece(p) => piece_name = p.name.name.clone(),
                    Item::Pickup(p) => {
                        if once("`pickup`".into(), p.span, diagnostics) {
                            pickup_decl = Some((mod_key.clone(), p.clone()));
                        }
                    }
                    Item::Tail(t) => {
                        if once("`tail`".into(), t.span, diagnostics) {
                            tail_decl = Some((mod_key.clone(), t.clone()));
                        }
                    }
                    Item::Meter(m) => {
                        if once("`meter`".into(), m.span, diagnostics) {
                            meter_decl = Some((mod_key.clone(), m.clone()));
                        }
                        for o in &m.overrides {
                            let target = o.section.display_key();
                            let item = match (o.at_bar, &o.at_offset) {
                                (Some(bar), _) => {
                                    format!("the meter change at bar {bar} of `{target}`")
                                }
                                (None, Some(_)) => continue,
                                (None, None) => format!("the meter of `{target}`"),
                            };
                            once(item, o.span, diagnostics);
                        }
                    }
                    Item::Tempo(t) => {
                        if once("`tempo`".into(), t.span, diagnostics) {
                            tempo_decl = Some((mod_key.clone(), t.clone()));
                        }
                        for o in &t.overrides {
                            let item = format!("the tempo of `{}`", o.section.display_key());
                            once(item, o.span, diagnostics);
                        }
                    }
                    Item::Key(k) => {
                        if once("`key`".into(), k.span, diagnostics) {
                            key_decl = Some((mod_key.clone(), k.clone()));
                        }
                        for o in &k.overrides {
                            let item = format!("the key of `{}`", o.section.display_key());
                            once(item, o.span, diagnostics);
                        }
                    }
                    Item::Form(f) => {
                        if once("`form`".into(), f.span, diagnostics) {
                            form_decl = Some((mod_key.clone(), f.clone()));
                        }
                    }
                    Item::Harmony(h) => {
                        let item = format!("the `harmony` of `{}`", h.section.display_key());
                        if once(item, h.span, diagnostics) {
                            harmonies.push((mod_key.clone(), h.clone()));
                        }
                    }
                    Item::Part(p) => part_decls.push((mod_key.clone(), p.clone())),
                    Item::Override(o) => override_decls.push((mod_key.clone(), o.clone())),
                    Item::Track(tr) => track_decls.push((mod_key.clone(), tr.clone())),
                    Item::Bus(b) => bus_decls.push((mod_key.clone(), b.clone())),
                    Item::Automate(a) => automate_decls.push((mod_key.clone(), a.clone())),
                    Item::Mute(m) => mute_decls.push((mod_key.clone(), m.clone())),
                    Item::Check(c) => check_decls.push((mod_key.clone(), c.clone())),
                    _ => {}
                }
            }
        }
        PieceDecls {
            piece_name,
            pickup: pickup_decl,
            tail: tail_decl,
            meter: meter_decl,
            tempo: tempo_decl,
            key: key_decl,
            form: form_decl,
            harmonies,
            parts: part_decls,
            overrides: override_decls,
            tracks: track_decls,
            buses: bus_decls,
            automations: automate_decls,
            mutes: mute_decls,
            checks: check_decls,
        }
    }

    /// The spine as the declarations evaluate so far; with `issues`, what
    /// fails to evaluate is reported.
    fn form_spine(
        &self,
        main_bars: Option<u32>,
        eval: &mut Evaluator,
        issues: Option<&mut Vec<Diagnostic>>,
    ) -> FormSpine {
        build_form_spine(
            self.pickup.as_ref(),
            self.tail.as_ref(),
            self.meter.as_ref(),
            self.tempo.as_ref(),
            self.key.as_ref(),
            self.form.as_ref(),
            &self.harmonies,
            &self.parts,
            main_bars,
            eval,
            issues,
        )
    }
}

/// What module evaluation leaves for the later stages.
struct ModuleEval {
    eval: Evaluator,
    /// `let` bindings that read a part, evaluated once that part is lowered.
    deferred_lets: Vec<(NodeKey, LetDecl, Needs)>,
    /// `let` bindings without a value: their own error or that of one they read.
    failed_lets: BTreeSet<NodeKey>,
}

/// Module evaluation: binds every loaded module in dependency order (its
/// imports, assets, `fn`s, patches and `let`s) with qualified import
/// namespaces.
#[allow(clippy::too_many_arguments)]
fn evaluate_modules(
    root_dir: &Path,
    analyses: &[(PathBuf, &ModuleAnalysis)],
    decls: &PieceDecls,
    scopes: &Scopes,
    dep_graph: &DepGraph,
    sibling_index: &SiblingIndex,
    main_bars: Option<u32>,
    patch_memo: &mut PatchMemo,
    patches: &mut BTreeMap<String, CompiledPatch>,
    diagnostics: &mut Vec<Diagnostic>,
) -> ModuleEval {
    let mut eval = Evaluator::new(root_dir.to_path_buf());
    // `compile_loaded_sources_with_imports` runs this on a deep-stack thread.
    eval.use_deep_stack();
    // Track, bus and part ids of every loaded file (and sibling spine files in
    // single-file checks) are routing names from the start, so forward and
    // cross-file references resolve.
    for (_, analysis) in analyses {
        eval.declare_routing_symbols(&analysis.ast);
    }
    for name in sibling_index
        .tracks
        .iter()
        .chain(&sibling_index.buses)
        .chain(&sibling_index.parts)
    {
        eval.declare_routing_symbol(name);
    }
    // Pre-register every module's first-pass `PatchRef` so sibling piece files
    // can call patches regardless of alphabetical load order.
    for (path, analysis) in analyses {
        let mod_key = path.to_string_lossy().to_string();
        let mod_asset_names: BTreeSet<String> = analysis
            .ast
            .items
            .iter()
            .filter_map(|it| match it {
                Item::Asset(a) => Some(a.name.name.clone()),
                _ => None,
            })
            .collect();
        for item in &analysis.ast.items {
            if let Item::Patch(pd) = item
                && let Some(compiled) = analysis.patches.get(&pd.name.name)
            {
                eval.module_env_mut(&mod_key).insert(
                    pd.name.name.clone(),
                    Value::PatchRef {
                        name: pd.name.name.clone(),
                        compiled: Rc::new(compiled.clone()),
                        source: Some(Rc::new(PatchSource {
                            module: mod_key.clone(),
                            decl: pd.clone(),
                            asset_names: mod_asset_names.clone(),
                        })),
                    },
                );
            }
        }
    }
    // Dedicated `tracks` and `buses` routing namespaces so a track or bus
    // shadowed by a local `let` binding can always be referenced cleanly
    // (`tracks.kick`, `tracks.drums.kick`, `buses.drum_bus`).
    let tracks_ns: BTreeMap<String, Value> = decls
        .tracks
        .iter()
        .map(|(_, t)| t.name.name.clone())
        .chain(sibling_index.tracks.iter().cloned())
        .map(|n| (n.clone(), Value::Str(n)))
        .collect();
    let buses_ns: BTreeMap<String, Value> = decls
        .buses
        .iter()
        .map(|(_, b)| b.name.name.clone())
        .chain(sibling_index.buses.iter().cloned())
        .chain(std::iter::once("master".to_owned()))
        .map(|n| (n.clone(), Value::Str(n)))
        .collect();
    let tracks_val = Value::module(tracks_ns);
    let buses_val = Value::module(buses_ns);
    if let Some((_, md)) = &decls.meter {
        eval.default_meter = md.default;
    }
    // Pre-seed `eval.spine` from literal spine declarations so `section()`, `sections()`,
    // `at()`, `harmony()`, and beat-synced FX work even in `let` bindings!
    eval.spine = Some(decls.form_spine(main_bars, &mut eval, None));
    let mut declared_meters: Vec<Meter> = Vec::new();
    for m in eval
        .spine
        .iter()
        .flat_map(|spine| &spine.sections)
        .flat_map(|s| std::iter::once(s.meter).chain(s.meter_changes.iter().map(|&(_, m)| m)))
        .chain(decls.parts.iter().filter_map(|(_, p)| p.body.local_meter))
        .chain([eval.default_meter])
    {
        if !declared_meters.contains(&m) {
            declared_meters.push(m);
        }
    }
    eval.declared_bar_ticks = declared_meters.iter().map(|m| m.bar_ticks().0).collect();
    eval.declared_meters = declared_meters;
    let mut deferred_lets: Vec<(NodeKey, LetDecl, Needs)> = Vec::new();
    let mut failed_lets: BTreeSet<NodeKey> = BTreeSet::new();

    for (path, analysis) in analyses {
        let mod_key = path.to_string_lossy().to_string();
        eval.current_module = mod_key.clone();

        // Bind `use` imports and what the spine shares first
        bind_imports(&mut eval, scopes, &mod_key, None);
        if scopes.modules.get(&mod_key).is_some_and(|s| s.is_project) {
            let scope = &scopes.modules[&mod_key];
            if !scope.names.contains_key("tracks") && !scopes.parts.contains_key("tracks") {
                eval.module_env_mut(&mod_key)
                    .entry("tracks".to_owned())
                    .or_insert_with(|| tracks_val.clone());
            }
            if !scope.names.contains_key("buses") && !scopes.parts.contains_key("buses") {
                eval.module_env_mut(&mod_key)
                    .entry("buses".to_owned())
                    .or_insert_with(|| buses_val.clone());
            }
        }

        // Bind `asset` declarations
        let mut mod_asset_names = BTreeSet::new();
        for item in &analysis.ast.items {
            if let Item::Asset(a) = item {
                mod_asset_names.insert(a.name.name.clone());
                eval.module_env_mut(&mod_key)
                    .insert(a.name.name.clone(), Value::Str(a.path.clone()));
            }
        }

        // Bind all `fn` declarations upfront so mutual recursion and forward calls work within a module!
        for item in &analysis.ast.items {
            if let Item::Fn(fd) = item {
                let closure = Value::function(
                    fd.params.clone(),
                    ClosureBody::Block {
                        stmts: fd.body.clone(),
                        tail: fd.tail.clone(),
                    },
                    mod_key.clone(),
                    fd.return_ty.clone(),
                );
                eval.module_env_mut(&mod_key)
                    .insert(fd.name.name.clone(), closure);
            }
        }

        // Pre-bind every patch (with its first-pass compile) so forward references work,
        // then evaluate `let` and `patch` declarations in source order: a `patch` is
        // compiled against the `let`s declared before it, and later `let`s (like
        // `kit({ kick: kick_patch() })`) see the compiled `patch`. Each call of a patch
        // compiles its own instance from the declaration (`PatchSource`).
        let patch_source = |pd: &PatchDecl| {
            Rc::new(PatchSource {
                module: mod_key.clone(),
                decl: pd.clone(),
                asset_names: mod_asset_names.clone(),
            })
        };
        let mut deferred_patches: Vec<&PatchDecl> = Vec::new();
        for item in &analysis.ast.items {
            if let Item::Patch(pd) = item
                && let Some(compiled) = analysis.patches.get(&pd.name.name)
            {
                eval.module_env_mut(&mod_key).insert(
                    pd.name.name.clone(),
                    Value::PatchRef {
                        name: pd.name.name.clone(),
                        compiled: Rc::new(compiled.clone()),
                        source: Some(patch_source(pd)),
                    },
                );
            }
        }

        // A `let` is evaluated once every `let` of this module it reads has a
        // value, so one that reads a later one waits for it and one that
        // fails holds back only the bindings that read it.
        let mut evaluated: BTreeSet<String> = BTreeSet::new();
        let mut waiting: Vec<&LetDecl> = Vec::new();
        let eval_let = |ld: &LetDecl,
                        eval: &mut Evaluator,
                        evaluated: &mut BTreeSet<String>,
                        failed: &mut BTreeSet<NodeKey>,
                        diagnostics: &mut Vec<Diagnostic>|
         -> bool {
            let key = (mod_key.clone(), ld.name.name.clone());
            if dep_graph.lets_read_by(&key).any(|dep| failed.contains(dep)) {
                failed.insert(key);
                return true;
            }
            let ready = dep_graph
                .lets_read_by(&key)
                .filter(|(m, _)| *m == mod_key)
                .all(|(_, n)| evaluated.contains(n));
            if !ready {
                return false;
            }
            match eval.eval_let(ld) {
                Ok(v) => {
                    eval.module_env_mut(&mod_key)
                        .insert(ld.name.name.clone(), v);
                    evaluated.insert(ld.name.name.clone());
                }
                Err(msg) => {
                    failed.insert(key);
                    diagnostics.push(eval.error_diagnostic(
                        DiagCode::E0302,
                        &mod_key,
                        ld.span,
                        msg,
                    ));
                }
            }
            true
        };
        for item in &analysis.ast.items {
            match item {
                Item::Let(ld) => {
                    let key = (mod_key.clone(), ld.name.name.clone());
                    if dep_graph.is_deferred_let(&key) {
                        let needs = dep_graph.needs_of_let(&key);
                        deferred_lets.push((key, ld.clone(), needs));
                    } else if !eval_let(
                        ld,
                        &mut eval,
                        &mut evaluated,
                        &mut failed_lets,
                        diagnostics,
                    ) {
                        waiting.push(ld);
                    }
                }
                Item::Patch(pd) => {
                    // A patch that reads a `let` evaluated later (one that waits for a
                    // later binding) is compiled again once that `let` has its value.
                    if !compile_patch_template(
                        &mut eval,
                        patch_memo,
                        patch_source(pd),
                        analysis.patches.get(&pd.name.name),
                        false,
                        patches,
                        diagnostics,
                    ) {
                        deferred_patches.push(pd);
                    }
                }
                Item::Pickup(_)
                | Item::Tail(_)
                | Item::Meter(_)
                | Item::Tempo(_)
                | Item::Key(_)
                | Item::Form(_)
                | Item::Harmony(_) => {
                    // Refresh `eval.spine` so spine items referencing earlier `let`s
                    // (e.g. `let bpm = 128bpm; tempo bpm` or `#{chord}` in `harmony`)
                    // immediately reflect into subsequent `section()`/`at()`/`harmony()` calls.
                    eval.spine = Some(decls.form_spine(main_bars, &mut eval, None));
                }
                _ => {}
            }
        }
        // Bindings that read a later `let` of this module.
        while !waiting.is_empty() {
            let before = waiting.len();
            waiting.retain(|ld| {
                !eval_let(ld, &mut eval, &mut evaluated, &mut failed_lets, diagnostics)
            });
            if waiting.len() == before {
                let names = waiting.iter().map(|ld| ld.name.name.clone()).collect();
                diagnostics.push(
                    BindIssue::DependencyCycle { names }.diagnostic(&mod_key, waiting[0].name.span),
                );
                break;
            }
        }

        for pd in deferred_patches {
            compile_patch_template(
                &mut eval,
                patch_memo,
                patch_source(pd),
                analysis.patches.get(&pd.name.name),
                true,
                patches,
                diagnostics,
            );
        }

        // Export declared `track` and `bus` names as symbolic routing strings so
        // module-qualified sidechain/send targets (`d.kick`, `d.drum_bus`, `d.drums.kick`)
        // resolve without shadowing `let`/`fn`/`patch`/`asset` bindings.
        for item in &analysis.ast.items {
            match item {
                Item::Track(tr) => {
                    let name = tr.name.name.clone();
                    eval.module_env_mut(&mod_key)
                        .entry(name.clone())
                        .or_insert(Value::Str(name));
                }
                Item::Bus(b) => {
                    let name = b.name.name.clone();
                    eval.module_env_mut(&mod_key)
                        .entry(name.clone())
                        .or_insert(Value::Str(name));
                }
                _ => {}
            }
        }
    }
    // Refresh sibling `patch` imports once every module's `compile_patch_template`
    // has run with its evaluated `let` tables, so forward cross-file patch calls
    // see the finalized `CompiledPatch`.
    for (path, _) in analyses {
        let mod_key = path.to_string_lossy().to_string();
        bind_imports(&mut eval, scopes, &mod_key, None);
    }
    ModuleEval {
        eval,
        deferred_lets,
        failed_lets,
    }
}

/// What a failed `let` holds back: an item that reads one, or reads a part
/// that was not lowered.
#[derive(Clone, Copy)]
struct Holds<'a> {
    scopes: &'a Scopes,
    dep_graph: &'a DepGraph,
}

impl Holds<'_> {
    fn blocked(
        &self,
        mod_key: &str,
        item: Item,
        failed: &BTreeSet<NodeKey>,
        missing: &BTreeSet<String>,
    ) -> bool {
        let mut free = FreeVars::default();
        free.item(&item);
        self.dep_graph
            .blocked(self.scopes, mod_key, &free, failed, missing)
    }
}

/// The spine stage: the `FormSpine` once every module is evaluated. None when
/// a spine declaration reads a failed `let` (which has its own error) or the
/// spine has errors of its own: everything is placed in the spine, so without
/// one nothing else can be checked.
fn settle_spine(
    decls: &PieceDecls,
    held_by: &Holds<'_>,
    failed_lets: &BTreeSet<NodeKey>,
    main_bars: Option<u32>,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<FormSpine> {
    let spine_decls = (decls.pickup.iter())
        .map(|(m, d)| (m, Item::Pickup(d.clone())))
        .chain(decls.tail.iter().map(|(m, d)| (m, Item::Tail(d.clone()))))
        .chain(decls.meter.iter().map(|(m, d)| (m, Item::Meter(d.clone()))))
        .chain(decls.tempo.iter().map(|(m, d)| (m, Item::Tempo(d.clone()))))
        .chain(
            decls
                .harmonies
                .iter()
                .map(|(m, d)| (m, Item::Harmony(d.clone()))),
        );
    let no_parts = BTreeSet::new();
    if !failed_lets.is_empty() && { spine_decls }
        .any(|(m, item)| held_by.blocked(m, item, failed_lets, &no_parts))
    {
        return None;
    }
    let errors_before = diagnostics.len();
    let spine = decls.form_spine(main_bars, eval, Some(&mut *diagnostics));
    eval.spine = Some(spine.clone());
    (diagnostics.len() == errors_before).then_some(spine)
}

/// What part lowering leaves for routing and checks.
struct LoweredParts {
    parts: BTreeMap<String, PartScore>,
    part_performance: BTreeMap<String, PartPerformanceData>,
    part_voice_modes: BTreeMap<String, VoiceMode>,
    part_section_voice_modes: BTreeMap<String, Vec<SectionVoiceMode>>,
    /// Every declared part, in first-declaration order.
    part_order: Vec<String>,
    /// Parts not lowered because they read a failed `let`, a part that was
    /// not lowered, or wait on themselves.
    missing_parts: BTreeSet<String>,
    /// The end of the last written bar of any part.
    written_end: ScoreTick,
}

/// Part lowering: places every part declaration (registering part-local
/// polymetric and polychordal overrides), resolves each override to the bars
/// it replaces, then lowers every part and evaluates each `let` that reads
/// parts as soon as what it reads is ready. A deferred `let` left without a
/// value joins `failed_lets`.
#[allow(clippy::too_many_arguments)]
fn lower_parts(
    part_decls: &[(String, PartDecl)],
    override_decls: &[(String, OverrideDecl)],
    mut deferred_lets: Vec<(NodeKey, LetDecl, Needs)>,
    failed_lets: &mut BTreeSet<NodeKey>,
    held_by: &Holds<'_>,
    module_keys: &[String],
    partial_project: bool,
    sibling_index: &SiblingIndex,
    open_end: bool,
    spine: &mut FormSpine,
    eval: &mut Evaluator,
    body_memo: &mut BodyMemo,
    diagnostics: &mut Vec<Diagnostic>,
) -> LoweredParts {
    let Holds { scopes, dep_graph } = *held_by;
    // Phase 4: Resolve where each part declaration goes and register part-local
    // polymetric / polychordal overrides
    let mut part_voice_modes: BTreeMap<String, VoiceMode> = BTreeMap::new();
    let mut part_order: Vec<String> = Vec::new();
    let mut decl_sections: Vec<Vec<SectionSpine>> = Vec::with_capacity(part_decls.len());
    let mut part_levels: BTreeMap<String, BTreeMap<String, u8>> = BTreeMap::new();
    let mut first_kind: BTreeMap<String, PartKind> = BTreeMap::new();
    let mut placed_at: BTreeSet<(String, String, u8)> = BTreeSet::new();
    for (mod_key, p) in part_decls {
        let secs = match &p.section {
            None => spine.sections.clone(),
            Some(sr) => resolve_section_ref(spine, sr).unwrap_or_else(|issue| {
                diagnostics.push(issue.diagnostic(mod_key, sr.span));
                Vec::new()
            }),
        };
        if !part_order.contains(&p.name.name) {
            part_order.push(p.name.name.clone());
        }
        let vm = part_kind_to_voice_mode(&p.kind);
        let first = first_kind
            .entry(p.name.name.clone())
            .or_insert_with(|| p.kind.clone());
        let both_vocal = matches!(
            (&*first, &p.kind),
            (PartKind::Vocal { .. }, PartKind::Vocal { .. })
        );
        if !both_vocal && part_kind_to_voice_mode(first) != vm {
            diagnostics.push(
                BindIssue::ConflictingVoiceModes {
                    part: p.name.name.clone(),
                    first: part_kind_name(first).to_owned(),
                    second: part_kind_name(&p.kind).to_owned(),
                }
                .diagnostic(mod_key, p.name.span),
            );
        }
        part_voice_modes.insert(p.name.name.clone(), vm);
        if !is_part_defaults_decl(p) {
            let level = section_level(p.section.as_ref());
            let levels = part_levels.entry(p.name.name.clone()).or_default();
            for sec in &secs {
                let l = levels.entry(sec.id.clone()).or_insert(level);
                *l = (*l).max(level);
                // Two declarations at one level in one place both sound.
                if !placed_at.insert((p.name.name.clone(), sec.id.clone(), level)) {
                    let issue = BindIssue::DuplicatePartPlacement {
                        part: p.name.name.clone(),
                        section: sec.id.clone(),
                    };
                    report(issue, mod_key, p.name.span, diagnostics, eval);
                }
            }
        }
        if p.body.local_meter.is_some() || p.body.local_harmony.is_some() {
            for sec in &secs {
                let local_meter = p.body.local_meter;
                let local_harmony = if let Some((bars, rep)) = &p.body.local_harmony {
                    lower_harmony_for_bars(
                        bars,
                        *rep,
                        &sec.bars_in(local_meter),
                        mod_key,
                        eval,
                        Some(&mut *diagnostics),
                    )
                } else {
                    Vec::new()
                };
                spine.part_overrides.insert(
                    (sec.id.clone(), p.name.name.clone()),
                    LocalTonalScope {
                        local_meter,
                        local_harmony,
                    },
                );
            }
        }
        decl_sections.push(secs);
    }

    // Resolve each override to the bars it replaces, most general first so a
    // `section#k` override lands on top of a `section` one.
    let mut override_steps: BTreeMap<String, Vec<OverrideStep>> = BTreeMap::new();
    for (j, (mod_key, ov)) in override_decls.iter().enumerate() {
        let secs = match resolve_section_ref(spine, &ov.section) {
            Ok(secs) => secs,
            Err(issue) => {
                diagnostics.push(issue.diagnostic(mod_key, ov.section.span));
                continue;
            }
        };
        if !part_voice_modes.contains_key(&ov.part.name) {
            if partial_project && sibling_index.parts.contains(&ov.part.name) {
                continue;
            }
            let issue = BindIssue::UnknownPart {
                name: ov.part.name.clone(),
                role: PartRole::OverrideTarget,
                candidates: nearest(&ov.part.name, part_order.iter().map(String::as_str)),
                partial_project,
            };
            report(issue, mod_key, ov.part.span, diagnostics, eval);
            continue;
        }
        let level = section_level(Some(&ov.section));
        for sec in secs {
            let (window, place) = match &ov.bars {
                Some(r) => {
                    let bars = spine.part_bars(&ov.part.name, &sec);
                    let Some(window) = bar_window(&bars, r.start_bar, r.end_bar) else {
                        push_unique(
                            diagnostics,
                            BindIssue::BadBarRange {
                                start_bar: r.start_bar,
                                end_bar: r.end_bar,
                                section: sec.id.clone(),
                                section_bars: bars.len() as u32,
                            }
                            .diagnostic(mod_key, r.span),
                        );
                        continue;
                    };
                    (
                        window,
                        format!(
                            "bars {}..{} of section `{}`",
                            r.start_bar, r.end_bar, sec.id
                        ),
                    )
                }
                None => (sec.span, format!("section `{}`", sec.id)),
            };
            let steps = override_steps.entry(ov.part.name.clone()).or_default();
            let clash = steps.iter().any(|s| {
                s.level == level
                    && s.section.id == sec.id
                    && s.window.start < window.end
                    && window.start < s.window.end
            });
            if clash {
                push_unique(
                    diagnostics,
                    BindIssue::OverlappingOverrides {
                        part: ov.part.name.clone(),
                        section: sec.id.clone(),
                    }
                    .diagnostic(mod_key, ov.span),
                );
                continue;
            }
            steps.push(OverrideStep {
                decl: j,
                section: sec,
                window,
                level,
                place,
            });
        }
    }
    for steps in override_steps.values_mut() {
        steps.sort_by_key(|s| (s.level, s.decl, s.window.start));
    }

    // Phase 5: Lower every part (its `PartDecl`s, block body or `part x = expr`,
    // then its `OverrideDecl`s) and evaluate the `let` bindings that read parts,
    // each as soon as what it reads is ready.
    let mut part_needs: BTreeMap<String, Needs> = BTreeMap::new();
    for (mod_key, p) in part_decls {
        let mut free = FreeVars::default();
        free.part_decl(p);
        let needs = dep_graph.needs_of(scopes, mod_key, &free);
        let entry = part_needs.entry(p.name.name.clone()).or_default();
        entry.parts.extend(needs.parts);
        entry.lets.extend(needs.lets);
    }
    for (mod_key, ov) in override_decls {
        let mut free = FreeVars::default();
        free.part_body(&ov.body);
        let needs = dep_graph.needs_of(scopes, mod_key, &free);
        if let Some(entry) = part_needs.get_mut(&ov.part.name) {
            entry.parts.extend(needs.parts);
            entry.lets.extend(needs.lets);
        }
    }
    // A later declaration of a part may read what the part holds so far.
    for (name, needs) in &mut part_needs {
        needs.parts.remove(name);
    }

    let mut state = PartLowering {
        parts: BTreeMap::new(),
        part_performance: BTreeMap::new(),
        part_patterns: BTreeMap::new(),
        part_section_voice_modes: BTreeMap::new(),
        ringing: BTreeMap::new(),
        written_end: ScoreTick::ZERO,
        clips: BTreeMap::new(),
    };
    body_memo.set_env(spine, eval);
    let mut pending_parts: Vec<String> = part_order.clone();
    let mut lowered_parts: BTreeSet<String> = BTreeSet::new();
    let mut done_lets: BTreeSet<NodeKey> = BTreeSet::new();
    // Parts that read a failed `let` are not lowered; neither is what reads them.
    let mut missing_parts: BTreeSet<String> = BTreeSet::new();
    loop {
        let mut progressed = false;
        let mut i = 0;
        while i < deferred_lets.len() {
            let (_, _, needs) = &deferred_lets[i];
            let ready = needs.parts.iter().all(|p| lowered_parts.contains(p))
                && needs.lets.iter().all(|l| done_lets.contains(l));
            if !ready {
                i += 1;
                continue;
            }
            let (key, ld, _) = deferred_lets.remove(i);
            progressed = true;
            if dep_graph
                .lets_read_by(&key)
                .any(|dep| failed_lets.contains(dep))
            {
                failed_lets.insert(key);
                continue;
            }
            match eval.eval_let_in_module(&key.0, &ld) {
                Ok(v) => {
                    eval.module_env_mut(&key.0).insert(ld.name.name.clone(), v);
                    for importer in module_keys {
                        bind_imports(eval, scopes, importer, Some(&key.0));
                    }
                    done_lets.insert(key);
                }
                Err(msg) => {
                    failed_lets.insert(key.clone());
                    diagnostics.push(eval.error_diagnostic(DiagCode::E0302, &key.0, ld.span, msg));
                }
            }
        }
        let mut i = 0;
        while i < pending_parts.len() {
            let name = &pending_parts[i];
            let ready = part_needs.get(name).is_none_or(|needs| {
                needs.parts.iter().all(|p| lowered_parts.contains(p))
                    && needs.lets.iter().all(|l| done_lets.contains(l))
            });
            if !ready {
                i += 1;
                continue;
            }
            let name = pending_parts.remove(i);
            progressed = true;
            let reads_failed = part_decls
                .iter()
                .map(|(m, p)| (m, Item::Part(p.clone())))
                .chain(
                    override_decls
                        .iter()
                        .map(|(m, o)| (m, Item::Override(o.clone()))),
                )
                .filter(|(_, item)| match item {
                    Item::Part(p) => p.name.name == name,
                    Item::Override(o) => o.part.name == name,
                    _ => false,
                })
                .any(|(m, item)| held_by.blocked(m, item, failed_lets, &missing_parts));
            if reads_failed {
                missing_parts.insert(name);
                continue;
            }
            let no_levels = BTreeMap::new();
            let levels = part_levels.get(&name).unwrap_or(&no_levels);
            // Collect part-wide defaults (`part x : Poly with ...` or `part x : Poly { with ... }`).
            let mut default_voicing: Option<score_lower::DegreeVoicing> = None;
            let mut part_defaults: Vec<(
                String,
                Vec<PerformModifier>,
                ModifierSource,
                VocalSynthOptions,
            )> = Vec::new();
            for (mod_key, p) in part_decls.iter() {
                if p.name.name != name || !is_part_defaults_decl(p) {
                    continue;
                }
                if let Some(v) = p.body.voicing {
                    default_voicing = Some(v);
                }
                if !p.body.modifiers.is_empty() {
                    let (clause, clause_errors) = eval_with_clause(&p.body, mod_key, eval);
                    for d in clause_errors {
                        push_unique(diagnostics, d);
                    }
                    let source = ModifierSource {
                        file: mod_key.clone(),
                        item_spans: clause.spans,
                    };
                    part_defaults.push((
                        mod_key.clone(),
                        clause.modifiers,
                        source,
                        clause.vocal_opts,
                    ));
                }
            }
            let mut ordinal = 0;
            for (idx, (mod_key, p)) in part_decls.iter().enumerate() {
                if p.name.name != name || is_part_defaults_decl(p) {
                    continue;
                }
                lower_part_decl(
                    &mut state,
                    mod_key,
                    p,
                    ordinal,
                    &decl_sections[idx],
                    levels,
                    default_voicing,
                    open_end,
                    spine,
                    eval,
                    diagnostics,
                    body_memo,
                );
                publish_part(&name, mod_key, &state, scopes, eval);
                ordinal += 1;
            }
            for step in override_steps.get(&name).map(Vec::as_slice).unwrap_or(&[]) {
                let (mod_key, ov) = &override_decls[step.decl];
                let ordinal = override_decls[..step.decl]
                    .iter()
                    .filter(|(_, o)| o.part.name == name)
                    .count();
                apply_override(
                    &mut state,
                    mod_key,
                    ov,
                    step,
                    ordinal,
                    &part_voice_modes,
                    spine,
                    eval,
                    diagnostics,
                    body_memo,
                );
                publish_part(&name, mod_key, &state, scopes, eval);
            }
            // Apply collected part-wide default `with` clauses across all placed tones of `name`.
            if !part_defaults.is_empty() {
                let whole_span = TickSpan {
                    start: spine
                        .sections
                        .first()
                        .map_or(ScoreTick::ZERO, |s| s.span.start),
                    end: ScoreTick(form_end(spine)),
                };
                for (mod_key, mods, source, vopts) in part_defaults {
                    if let Some(entry) = state.parts.get(&name) {
                        let perf_entry = state.part_performance.entry(name.clone()).or_default();
                        perf_entry.push_part_wide_scope(
                            whole_span,
                            &entry.events,
                            mods.clone(),
                            source,
                        );
                    }
                    if !vopts.is_empty()
                        && let Some(sec_vms) = state.part_section_voice_modes.get_mut(&name)
                    {
                        for svm in sec_vms.iter_mut() {
                            let mut merged = vopts.clone();
                            merged.merge_from(&svm.synth_opts);
                            svm.synth_opts = merged;
                        }
                    }
                    if let Some(pat) = state.part_patterns.get_mut(&name) {
                        pat.modifiers.extend(mods);
                    }
                    publish_part(&name, &mod_key, &state, scopes, eval);
                }
            }
            lowered_parts.insert(name);
        }
        if !progressed {
            break;
        }
    }
    // What is left waits on itself, or on a failed `let` that has its own error.
    let held_back = !failed_lets.is_empty() || !missing_parts.is_empty();
    if !held_back && (!pending_parts.is_empty() || !deferred_lets.is_empty()) {
        let mut names: Vec<String> = pending_parts.clone();
        names.extend(deferred_lets.iter().map(|(k, _, _)| k.1.clone()));
        let (file, span) = match pending_parts.first() {
            Some(name) => part_decls
                .iter()
                .find(|(_, p)| &p.name.name == name)
                .map(|(m, p)| (m.clone(), p.name.span))
                .unwrap_or_default(),
            None => deferred_lets
                .first()
                .map(|(k, ld, _)| (k.0.clone(), ld.name.span))
                .unwrap_or_default(),
        };
        diagnostics.push(BindIssue::DependencyCycle { names }.diagnostic(&file, span));
    }
    missing_parts.extend(pending_parts);
    failed_lets.extend(deferred_lets.into_iter().map(|(key, _, _)| key));

    let PartLowering {
        mut parts,
        part_performance,
        part_section_voice_modes,
        written_end,
        ringing,
        clips,
        ..
    } = state;
    for part in parts.values_mut() {
        part.events.sort_by_key(|ev| match ev {
            ScoreEvent::Voicing { at, .. } => *at,
        });
        part.syllables.sort_by_key(|s| s.span.start);
    }
    // A tie that leads nowhere rings on: into the next place of its part, or
    // through the tail after the last bar.
    if !open_end {
        let ring_end = spine.tail_end_tick();
        for part in parts.values_mut() {
            if let Some(rings) = ringing.get(&part.part_id) {
                score_lower::let_ring(&mut part.events, rings, ring_end);
            }
        }
    }
    // A note rung on into an `incoming = clip` override still stops at its start.
    for part in parts.values_mut() {
        for &start in clips.get(&part.part_id).into_iter().flatten() {
            score_lower::clip_incoming(&mut part.events, start);
        }
    }
    // A fermata holds its note in every part at once: the tempo slows under it.
    let holds: Vec<score_lower::Hold> = parts
        .iter()
        .flat_map(|(name, part)| {
            let metas = part_performance.get(name).map(|p| &p.tone_meta);
            metas
                .map(|m| score_lower::fermata_holds(&part.events, m))
                .unwrap_or_default()
        })
        .collect();
    if !holds.is_empty() {
        score_lower::apply_holds(spine, &holds);
        eval.spine = Some(spine.clone());
    }
    LoweredParts {
        parts,
        part_performance,
        part_voice_modes,
        part_section_voice_modes,
        part_order,
        missing_parts,
        written_end,
    }
}

/// Annotates any error diagnostic referencing a builtin shadowed by `spine.mz`
/// so failures in part files immediately point to the shadowing spine helper.
fn annotate_spine_shadowed_errors(
    diagnostics: &mut [Diagnostic],
    scopes: &Scopes,
    root_dir: &Path,
) {
    if scopes.spine_shadowed_builtins.is_empty() {
        return;
    }
    for diag in diagnostics.iter_mut() {
        if diag.severity != DiagnosticSeverity::Error {
            continue;
        }
        for (name, spine_key) in &scopes.spine_shadowed_builtins {
            let needle = format!("`{name}`");
            if diag.message.contains(&needle) && !diag.message.contains("shadowed by") {
                let spine_display = display_in_root(Path::new(spine_key), root_dir);
                diag.message.push_str(&format!(
                    "; note: `{name}` is shadowed by a declaration in `{spine_display}`"
                ));
                break;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn compile_pass(
    root_dir: &Path,
    target_path: &Path,
    loaded_files: &[PathBuf],
    sources: &BTreeMap<PathBuf, String>,
    import_map: &BTreeMap<(PathBuf, String), PathBuf>,
    context: &LoadContext,
    main_bars: Option<u32>,
    memo: &mut CompileMemo,
) -> Result<PassOutcome, Vec<Diagnostic>> {
    let analysis_start = Instant::now();
    let CompileMemo {
        costs,
        query_db,
        patches: patch_memo,
        bodies: body_memo,
    } = memo;
    let mut diagnostics = Vec::new();
    let mut scope_warnings: Vec<Diagnostic> = Vec::new();
    let mut analyses: Vec<(PathBuf, &ModuleAnalysis)> = Vec::with_capacity(loaded_files.len());
    let mut patches: BTreeMap<String, CompiledPatch> = BTreeMap::new();
    let mut assets: BTreeMap<String, String> = BTreeMap::new();

    let parse_before = query_db.parse_time();
    for path in loaded_files {
        let src = sources.get(path).map(String::as_str).unwrap_or("");
        query_db.set_source(path.to_string_lossy(), src);
    }
    for path in loaded_files {
        let key = path.to_string_lossy();
        let analysis = query_db.get_analysis(&key).expect("analysed above");
        diagnostics.extend(analysis.diagnostics.iter().cloned());
        for (k, v) in &analysis.patches {
            patches.insert(k.clone(), v.clone());
        }
        for (k, v) in &analysis.assets {
            assets.insert(k.clone(), v.clone());
        }
        analyses.push((path.clone(), analysis));
    }

    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }
    body_memo.start_pass(&analyses);

    // Pre-scan top-level piece declarations (pure AST scan, no evaluation yet) so
    // `FormSpine` (`section()`, `sections()`, `at()`, `harmony()`) and piece tempo
    // (for beat-synced `fx.delay`/`fx.stutter`) are available to pure `let`/`fn`
    // expressions across single-file and multi-file projects!
    let decls = PieceDecls::scan(&analyses, root_dir, target_path, context, &mut diagnostics);

    // Resolve every `use` to a loaded module, tell project modules from
    // library ones, and work out what each name means in each module.
    let module_keys: Vec<String> = analyses
        .iter()
        .map(|(p, _)| p.to_string_lossy().to_string())
        .collect();
    let module_canons: Vec<PathBuf> = analyses.iter().map(|(p, _)| canonical_or_self(p)).collect();
    let mut canonical_to_key: BTreeMap<PathBuf, String> = BTreeMap::new();
    for (canon, key) in module_canons.iter().zip(&module_keys) {
        canonical_to_key.insert(canon.clone(), key.clone());
    }
    let key_index: BTreeMap<&str, usize> = module_keys
        .iter()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i))
        .collect();
    let mut module_uses: Vec<Vec<(UseEdge, bool, String, ByteSpan)>> =
        Vec::with_capacity(analyses.len());
    for (i, (path, analysis)) in analyses.iter().enumerate() {
        let mod_key = &module_keys[i];
        let importer_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(root_dir);
        let mut edges = Vec::new();
        for item in &analysis.ast.items {
            let Item::Use(u) = item else { continue };
            let mut reason = None;
            let target = import_map
                .get(&(path.clone(), u.path.clone()))
                .cloned()
                .or_else(
                    || match resolve_import_path(&u.path, importer_dir, root_dir) {
                        Ok(found) => found,
                        Err(why) => {
                            reason = Some(why);
                            None
                        }
                    },
                )
                .map(|p| {
                    let c = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
                    canonical_to_key
                        .get(&c)
                        .cloned()
                        .unwrap_or_else(|| p.to_string_lossy().to_string())
                });
            match target.as_deref().and_then(|t| key_index.get(t).copied()) {
                Some(ti) if ti < i => edges.push((
                    UseEdge {
                        alias: u.alias.clone(),
                        target: module_keys[ti].clone(),
                    },
                    is_library_import(&u.path),
                    u.path.clone(),
                    u.span,
                )),
                Some(ti) => {
                    let name = |k: &str| display_in_root(Path::new(k), root_dir);
                    let chain = vec![name(mod_key), name(&module_keys[ti]), name(mod_key)];
                    diagnostics.push(BindIssue::ImportCycle { chain }.diagnostic(mod_key, u.span));
                }
                None => diagnostics.push(
                    BindIssue::ModuleNotLoaded {
                        import: u.path.clone(),
                        reason,
                    }
                    .diagnostic(mod_key, u.span),
                ),
            }
        }
        module_uses.push(edges);
    }
    // Imports are loaded before their importers, so walking backwards sees
    // every importer of a module before the module itself.
    let mut library: BTreeSet<String> = BTreeSet::new();
    for i in (0..analyses.len()).rev() {
        let from_library = library.contains(&module_keys[i]);
        for (edge, library_path, _, _) in &module_uses[i] {
            if from_library || *library_path {
                library.insert(edge.target.clone());
            }
        }
    }
    // Track how each module is imported: modules only imported under an alias
    // (and declaring no piece items, or living outside `root_dir`) keep their
    // own isolated namespace so their bindings/patches/tables never collide
    // with `spine.mz` or piece `part`s (`E0367`).
    let mut aliased_importers: BTreeSet<String> = BTreeSet::new();
    let mut bare_importers: BTreeSet<String> = BTreeSet::new();
    for edges in &module_uses {
        for (edge, _, _, _) in edges {
            if edge.alias.is_some() {
                aliased_importers.insert(edge.target.clone());
            } else {
                bare_importers.insert(edge.target.clone());
            }
        }
    }

    let spine_path = root_dir.join("spine.mz");
    let spine_canon = canonical_or_self(&spine_path);
    let spine_index = module_canons.iter().position(|c| *c == spine_canon);
    let mut spine_deps: BTreeSet<usize> = BTreeSet::new();
    let mut stack: Vec<usize> = spine_index.into_iter().collect();
    while let Some(i) = stack.pop() {
        for (edge, _, _, _) in &module_uses[i] {
            if let Some(&ti) = key_index.get(edge.target.as_str())
                && spine_deps.insert(ti)
            {
                stack.push(ti);
            }
        }
    }
    let root_canon = canonical_or_self(root_dir);
    let target_canon = canonical_or_self(target_path);
    // Only part of the project is loaded when one file is compiled beside its
    // `spine.mz`; a sibling file may declare what this one refers to.
    let partial_project =
        spine_index.is_some() && !target_path.is_dir() && target_canon != spine_canon;

    let module_inputs: Vec<ModuleInput<'_>> = analyses
        .iter()
        .enumerate()
        .map(|(i, (_, analysis))| {
            let key = &module_keys[i];
            let canon = &module_canons[i];
            let is_lib = library.contains(key);
            let is_ext_spine = context.external_spines.contains(canon);
            let is_patch_prov = context.patch_providers.contains(canon);
            let is_spine = spine_index == Some(i);
            let in_root = canon.starts_with(&root_canon);
            let is_target_file = !target_path.is_dir() && *canon == target_canon;
            let is_aliased_only = aliased_importers.contains(key) && !bare_importers.contains(key);
            let is_aliased_helper = is_aliased_only
                && !is_spine
                && !is_target_file
                && (!has_piece_items(&analysis.ast) || !in_root);
            let is_project = !is_lib && !is_ext_spine && !is_patch_prov && !is_aliased_helper;

            let external_spine_key = context
                .external_spine_for
                .get(canon)
                .and_then(|sp| canonical_to_key.get(sp))
                .cloned();
            let sees_active_spine = spine_index.is_some_and(|si| {
                !is_lib
                    && !is_ext_spine
                    && in_root
                    && si < i
                    && !spine_deps.contains(&i)
                    && !declares_own_piece_or_form(&analysis.ast)
            });
            let implicit_spine = if sees_active_spine {
                spine_index.map(|si| module_keys[si].clone())
            } else {
                external_spine_key
            };
            let sees_piece_patches = is_project && !is_spine && spine_index.is_some();
            let exports_piece_patches = (is_project || is_patch_prov) && !is_spine && in_root;

            ModuleInput {
                key: key.clone(),
                items: &analysis.ast.items,
                uses: module_uses[i]
                    .iter()
                    .map(|(e, _, _, _)| e.clone())
                    .collect(),
                is_project,
                is_spine,
                sees_piece_patches,
                exports_piece_patches,
                implicit_spine,
            }
        })
        .collect();

    // Warn on redundant explicit `use "./spine.mz"` when implicit spine binding
    // is already active for a file beside `spine.mz`.
    for (i, input) in module_inputs.iter().enumerate() {
        let Some(ref spine_key) = input.implicit_spine else {
            continue;
        };
        if spine_index.is_none_or(|si| module_keys[si] != *spine_key) {
            continue;
        }
        for (edge, _, raw_path, span) in &module_uses[i] {
            if edge.target == *spine_key {
                scope_warnings.push(
                    BindIssue::RedundantSpineImport {
                        import: raw_path.clone(),
                        alias: edge.alias.as_ref().map(|a| a.name.clone()),
                    }
                    .diagnostic(&input.key, *span),
                );
            }
        }
    }

    let scopes = Scopes::build(&module_inputs, &mut diagnostics, &mut scope_warnings);
    // Parts read as values anywhere: by other parts, `let`s, checks or routing.
    let mut parts_read: BTreeSet<String> = BTreeSet::new();
    let mut patch_modules_used: BTreeSet<String> = BTreeSet::new();
    for input in &module_inputs {
        for item in input.items {
            let mut free = FreeVars::default();
            free.item(item);
            scopes.check_uses(&input.key, &free, &mut diagnostics);
            let self_part = match item {
                Item::Part(p) => Some(p.name.name.as_str()),
                _ => None,
            };
            parts_read.extend(
                free.names
                    .keys()
                    .filter(|n| Some(n.as_str()) != self_part && scopes.reads_part(&input.key, n))
                    .cloned(),
            );
            parts_read.extend(
                scopes
                    .qualified_parts_read(&input.key, &free)
                    .filter(|n| Some(n.as_str()) != self_part),
            );
            if let Some(scope) = scopes.modules.get(&input.key) {
                for name in free.names.keys() {
                    if let Some(Binding::Import { origin }) = scope.names.get(name)
                        && scopes
                            .piece_patches
                            .get(name)
                            .is_some_and(|origins| origins.iter().any(|o| o == origin))
                    {
                        patch_modules_used.insert(origin.clone());
                    }
                }
            }
        }
    }

    // Warn on unreferenced sibling `.mz` files pulled into directory compiles
    // that declare no piece items and are never imported by any file in the piece.
    if target_path.is_dir() && spine_index.is_some() {
        let mut all_imported: BTreeSet<&str> = BTreeSet::new();
        for edges in &module_uses {
            for (edge, _, _, _) in edges {
                all_imported.insert(edge.target.as_str());
            }
        }
        for seed in &context.dir_sibling_seeds {
            let seed_canon = canonical_or_self(seed);
            let Some(i) = module_canons.iter().position(|c| *c == seed_canon) else {
                continue;
            };
            let key = &module_keys[i];
            if !has_piece_items(&analyses[i].1.ast)
                && !all_imported.contains(key.as_str())
                && !patch_modules_used.contains(key)
            {
                scope_warnings.push(
                    BindIssue::UnreferencedSiblingFile {
                        file_name: display_in_root(&analyses[i].0, root_dir),
                    }
                    .diagnostic(key, ByteSpan { start: 0, end: 0 }),
                );
            }
        }
    }

    let dep_graph = DepGraph::build(&scopes, &module_inputs);

    if !diagnostics.is_empty() {
        annotate_spine_shadowed_errors(&mut diagnostics, &scopes, root_dir);
        return Err(diagnostics);
    }

    let parsed = query_db.parse_time() - parse_before;
    costs.parse += parsed;
    costs.analysis += analysis_start.elapsed().saturating_sub(parsed);
    let evaluation_start = Instant::now();
    let ModuleEval {
        mut eval,
        deferred_lets,
        mut failed_lets,
    } = evaluate_modules(
        root_dir,
        &analyses,
        &decls,
        &scopes,
        &dep_graph,
        &context.sibling_index,
        main_bars,
        patch_memo,
        &mut patches,
        &mut diagnostics,
    );
    for w in scope_warnings {
        push_unique(&mut eval.warnings, w);
    }

    // A failed `let` holds back only what reads it: every independent part,
    // track and check is still evaluated, so all errors show in one run.
    let held_by = Holds {
        scopes: &scopes,
        dep_graph: &dep_graph,
    };
    let blocked =
        |mod_key: &str, item: Item, failed: &BTreeSet<NodeKey>, missing: &BTreeSet<String>| {
            held_by.blocked(mod_key, item, failed, missing)
        };
    let Some(mut spine) = settle_spine(
        &decls,
        &held_by,
        &failed_lets,
        main_bars,
        &mut eval,
        &mut diagnostics,
    ) else {
        annotate_spine_shadowed_errors(&mut diagnostics, &scopes, root_dir);
        return Err(diagnostics);
    };
    // A piece without `form` is first lowered open-ended to measure it.
    let open_end = decls.form.is_none() && main_bars.is_none();
    let PieceDecls {
        piece_name,
        parts: part_decls,
        overrides: override_decls,
        tracks: track_decls,
        buses: bus_decls,
        automations: automate_decls,
        mutes: mute_decls,
        checks: check_decls,
        ..
    } = decls;

    let LoweredParts {
        mut parts,
        mut part_performance,
        mut part_voice_modes,
        part_section_voice_modes,
        part_order,
        missing_parts,
        written_end,
    } = lower_parts(
        &part_decls,
        &override_decls,
        deferred_lets,
        &mut failed_lets,
        &held_by,
        &module_keys,
        partial_project,
        &context.sibling_index,
        open_end,
        &mut spine,
        &mut eval,
        body_memo,
        &mut diagnostics,
    );

    if open_end {
        // Whole bars up to the end of the longest part; an empty piece keeps
        // the placeholder length.
        // The one section after any pickup.
        let main = spine.sections.last().expect("a piece has a section");
        let bar = main.meter.bar_ticks().0.max(1);
        let mut end = written_end.0;
        for part in parts.values() {
            for ScoreEvent::Voicing { at, dur, .. } in &part.events {
                end = end.max(at.0 + dur.0);
            }
        }
        let end = end - main.span.start.0;
        let placeholder = main.bars().len() as u32;
        let bars = if end > 0 {
            ((end + bar - 1) / bar) as u32
        } else {
            placeholder
        };
        return Ok(PassOutcome::Measured(bars.max(1)));
    }

    // Phase 6: Evaluate programmatic `check <bool_expr>` assertions.
    // A false assertion is recorded, not raised: it fails `mz check` without
    // blocking evaluation or rendering.
    let mut check_assertions: Vec<CheckAssertionResult> = Vec::new();
    let mut check_errors = Vec::new();
    for (mod_key, chk) in &check_decls {
        let CheckKind::Assert { expr, message } = &chk.kind else {
            continue;
        };
        if blocked(
            mod_key,
            Item::Check(chk.clone()),
            &failed_lets,
            &missing_parts,
        ) {
            continue;
        }
        let mut eval_arg = |expr: &Expr| {
            eval.eval_in_module(mod_key, expr, &BTreeMap::new())
                .map_err(|err| err.to_string())
        };
        let line = sources.get(Path::new(mod_key)).map_or(0, |src| {
            let end = (chk.span.start as usize).min(src.len());
            1 + src.as_bytes()[..end]
                .iter()
                .filter(|b| **b == b'\n')
                .count() as u32
        });
        let location = SourceLocation {
            file: mod_key.clone(),
            span: chk.span,
        };
        match evaluate_assertion(expr, message.as_ref(), location, line, &mut eval_arg) {
            Ok(result) => check_assertions.push(result),
            Err(mut err) => {
                // An evaluation failure keeps the evaluator's code.
                if let crate::check_rules::CheckErrorKind::AssertionEval { message, code } =
                    &mut err.kind
                    && let Some(failure) = eval.take_error()
                    && failure.message == *message
                {
                    *code = failure.kind.code();
                }
                check_errors.push(err);
            }
        }
    }
    diagnostics.extend(check_errors.drain(..).map(CheckError::into_diagnostic));
    // `mz eval <file> <expr>`: the expression sees what the target file sees.
    crate::eval_probe::run_pending(&mut eval, target_path, loaded_files, sources);

    costs.evaluation += evaluation_start.elapsed();
    let routing_start = Instant::now();

    // Tracks and buses are named once, and a track plays a declared part.
    let errors_before_routes = diagnostics.len();
    let mut routes_seen: BTreeSet<(&'static str, &str)> = BTreeSet::new();
    let track_names = track_decls.iter().map(|(m, t)| ("track", m, &t.name));
    let bus_names = bus_decls.iter().map(|(m, b)| ("bus", m, &b.name));
    for (kind, mod_key, name) in track_names.chain(bus_names) {
        if !routes_seen.insert((kind, name.name.as_str())) {
            let issue = BindIssue::DuplicateRoute {
                kind,
                name: name.name.clone(),
            };
            diagnostics.push(issue.diagnostic(mod_key, name.span));
        }
    }
    for (mod_key, tr) in &track_decls {
        if let Some(part) = &tr.part
            && !parts.contains_key(&part.name)
            && !missing_parts.contains(&part.name)
            && !(partial_project && context.sibling_index.parts.contains(&part.name))
        {
            let issue = BindIssue::UnknownPart {
                name: part.name.clone(),
                role: PartRole::TrackSource,
                candidates: nearest(&part.name, part_order.iter().map(String::as_str)),
                partial_project,
            };
            report(issue, mod_key, part.span, &mut diagnostics, &mut eval);
        }
    }
    if diagnostics.len() > errors_before_routes {
        annotate_spine_shadowed_errors(&mut diagnostics, &scopes, root_dir);
        return Err(diagnostics);
    }

    // Routing that reads a failed `let` or plays a part that was not lowered is
    // left out, and so is what routes into it.
    let mut held_routes: BTreeSet<String> = BTreeSet::new();
    let bus_decls: Vec<(String, BusDecl)> = bus_decls
        .into_iter()
        .filter(|(m, b)| {
            let held = blocked(m, Item::Bus(b.clone()), &failed_lets, &missing_parts);
            if held {
                held_routes.insert(b.name.name.clone());
            }
            !held
        })
        .collect();
    let track_decls: Vec<(String, TrackDecl)> = track_decls
        .into_iter()
        .filter(|(m, t)| {
            let held = blocked(m, Item::Track(t.clone()), &failed_lets, &missing_parts)
                || t.part
                    .as_ref()
                    .is_some_and(|p| missing_parts.contains(&p.name))
                || held_routes.contains(&t.output_bus.name);
            if held {
                held_routes.insert(t.name.name.clone());
            }
            !held
        })
        .collect();
    let routed_held = |path: &[Ident]| {
        path.first()
            .is_some_and(|id| held_routes.contains(&id.name))
    };
    let automate_decls: Vec<(String, AutomateDecl)> = automate_decls
        .into_iter()
        .filter(|(m, a)| {
            !routed_held(&a.target_path)
                && !blocked(m, Item::Automate(a.clone()), &failed_lets, &missing_parts)
        })
        .collect();
    let mute_decls: Vec<(String, MuteDecl)> = mute_decls
        .into_iter()
        .filter(|(m, d)| {
            !d.targets.iter().any(|t| routed_held(t))
                && !blocked(m, Item::Mute(d.clone()), &failed_lets, &missing_parts)
        })
        .collect();

    // Phase 7: Build `SessionTopology` (devices, tracks, buses, chains, sends, pan, automations)
    let crate::topology::BuiltTopology {
        mut topology,
        kit_parts,
        device_vocal_opts,
    } = crate::topology::build_session_topology(
        piece_name,
        spine,
        crate::topology::RoutingDecls {
            tracks: &track_decls,
            buses: &bus_decls,
            automations: &automate_decls,
            mutes: &mute_decls,
        },
        Vec::new(),
        &parts,
        &part_performance,
        &part_voice_modes,
        &context.sibling_index,
        &mut eval,
        &mut diagnostics,
    );
    for kit in kit_parts {
        let id = kit.part.part_id.clone();
        if let Some(perf) = kit.performance {
            part_performance.insert(id.clone(), perf);
        }
        part_voice_modes.insert(id.clone(), kit.voice_mode);
        parts.insert(id, kit.part);
    }
    crate::part_lanes::lower_part_lanes(
        &mut topology,
        &part_performance,
        &track_decls,
        &patches,
        &mut eval,
        &mut diagnostics,
    );

    // A part nothing plays and nothing reads is probably a slip. Parts consumed
    // by derived parts or checks, `_`-prefixed source-only parts, and parts in
    // partial single-file checks do not trigger `W0312`.
    if !partial_project && !track_decls.is_empty() {
        for name in &part_order {
            let played = track_decls
                .iter()
                .any(|(_, t)| t.part.as_ref().is_some_and(|p| &p.name == name));
            if played || parts_read.contains(name) || name.starts_with('_') {
                continue;
            }
            if let Some((file, span)) = scopes.parts.get(name) {
                let issue = BindIssue::UnroutedPart { part: name.clone() };
                push_unique(&mut eval.warnings, issue.diagnostic(file, *span));
            }
        }
    }

    // Phase 8: Lower declarative `check <target>:` rules. Targets resolve
    // against the built topology (and sibling spine targets during single-file
    // checks), so buses that exist only because something routes or sends to
    // them are targets too.
    let loaded_check_targets: BTreeSet<String> = part_decls
        .iter()
        .map(|(_, p)| p.name.name.clone())
        .chain(parts.keys().cloned())
        .chain(topology.tracks.iter().map(|t| t.track_id.clone()))
        .chain(topology.buses.iter().map(|b| b.bus_id.clone()))
        .chain(std::iter::once("master".to_owned()))
        .collect();
    let check_targets = CheckTargets {
        parts: part_decls
            .iter()
            .map(|(_, p)| p.name.name.clone())
            .chain(parts.keys().cloned())
            .chain(context.sibling_index.parts.iter().cloned())
            .collect(),
        tracks: (topology.tracks.iter().map(|t| t.track_id.clone()))
            .chain(held_routes.iter().cloned())
            .chain(context.sibling_index.tracks.iter().cloned())
            .collect(),
        buses: topology
            .buses
            .iter()
            .map(|b| b.bus_id.clone())
            .chain(context.sibling_index.buses.iter().cloned())
            .collect(),
        sections: topology
            .spine
            .sections
            .iter()
            .map(|s| s.id.clone())
            .collect(),
    };
    for (mod_key, chk) in &check_decls {
        let CheckKind::Rules { target, rules } = &chk.kind else {
            continue;
        };
        if blocked(
            mod_key,
            Item::Check(chk.clone()),
            &failed_lets,
            &missing_parts,
        ) || held_routes.contains(&target.name)
        {
            continue;
        }
        let mut eval_arg = |expr: &Expr| {
            eval.eval_in_module(mod_key, expr, &BTreeMap::new())
                .map_err(|err| err.to_string())
        };
        let gate = lower_check_rules_decl(
            target,
            rules,
            chk.span,
            &check_targets,
            mod_key,
            &mut eval_arg,
            &mut check_errors,
        );
        // Only attach gates whose target is loaded in this compile; sibling-only
        // targets were validated statically above and are evaluated on full
        // directory checks.
        if !partial_project || loaded_check_targets.contains(&target.name) {
            topology.gates.push(gate);
        }
    }
    diagnostics.extend(check_errors.into_iter().map(CheckError::into_diagnostic));
    if !diagnostics.is_empty() {
        annotate_spine_shadowed_errors(&mut diagnostics, &scopes, root_dir);
        return Err(diagnostics);
    }

    costs.routing += routing_start.elapsed();
    Ok(PassOutcome::Done(Box::new(CompiledWorkspace {
        root_dir: root_dir.to_path_buf(),
        target_path: target_path.to_path_buf(),
        loaded_files: loaded_files.to_vec(),
        topology,
        parts,
        part_voice_modes,
        part_section_voice_modes,
        device_vocal_opts,
        part_performance,
        check_assertions,
        warnings: std::mem::take(&mut eval.warnings),
        patches,
        assets,
        sources: sources.clone(),
    })))
}

/// Compiles the patch of `source` with its declared defaults (the value its bare name
/// stands for) and binds it in its module. Returns false when the compile failed; its
/// diagnostics are reported only when `report` is set (the last attempt). A failed patch
/// stays bound to its first-pass compile `first_pass`, without a source, so later uses do
/// not cascade into further errors; the compile has failed in any case.
#[allow(clippy::too_many_arguments)]
fn compile_patch_template(
    eval: &mut Evaluator,
    patch_memo: &mut PatchMemo,
    source: Rc<PatchSource>,
    first_pass: Option<&CompiledPatch>,
    report: bool,
    patches: &mut BTreeMap<String, CompiledPatch>,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    let name = source.decl.name.clone();
    let module = source.module.clone();
    // The tables are evaluated afresh; the lowering against them is memoised.
    let lowered = eval.patch_compile_inputs(&source, &[]).map(|inputs| {
        let mut patch_diags = Vec::new();
        let compiled = patch_memo.compile(
            &source.module,
            &source.decl,
            &source.asset_names,
            &inputs.consts,
            &inputs.extern_data,
            &inputs.instance,
            &mut patch_diags,
        );
        (compiled, patch_diags)
    });
    let compiled = match lowered {
        Ok((compiled, patch_diags)) if patch_diags.is_empty() => Some(compiled),
        Ok((_, patch_diags)) => {
            if report {
                diagnostics.extend(patch_diags);
            }
            None
        }
        Err(msg) => {
            if report {
                diagnostics.push(eval.error_diagnostic(
                    DiagCode::E0302,
                    &source.module,
                    name.span,
                    msg,
                ));
            }
            None
        }
    };
    let ok = compiled.is_some();
    if !ok && !report {
        // Leave the forward binding in place until the last attempt.
        return false;
    }
    let (compiled, source) = match compiled {
        Some(c) => (c, Some(source)),
        None => match first_pass {
            Some(c) => (c.clone(), None),
            None => return false,
        },
    };
    patches.insert(name.name.clone(), compiled.clone());
    eval.module_env_mut(&module).insert(
        name.name.clone(),
        Value::PatchRef {
            name: name.name,
            compiled: Rc::new(compiled),
            source,
        },
    );
    ok
}

/// Module constants and tables a patch reads, from its module environment `mod_env`.
/// Only the bindings named in `roots` (see `muz_sema::referenced_roots`) are read, with
/// everything below them: an imported module's bindings (`alias.name`) and record fields
/// (`alias.record.field`). A list is recorded as a constant of type `List` as well as each
/// table kind it is a valid form of, so the patch compiler can tell a module table that is
/// not a valid table from an undefined name.
pub(crate) fn extract_patch_extern_data(
    mod_env: Option<&BTreeMap<String, Value>>,
    roots: &BTreeSet<String>,
) -> (BTreeMap<String, (f64, DimType)>, PatchExternData) {
    let mut consts = BTreeMap::new();
    let mut extern_data = PatchExternData::default();
    let Some(env) = mod_env else {
        return (consts, extern_data);
    };
    for root in roots {
        if let Some(v) = env.get(root) {
            collect_extern_value(root, v, 0, &mut consts, &mut extern_data);
        }
    }
    (consts, extern_data)
}

/// Records `v`, bound at the dotted path `full`, and everything below it.
fn collect_extern_value(
    full: &str,
    v: &Value,
    depth: usize,
    consts: &mut BTreeMap<String, (f64, DimType)>,
    extern_data: &mut PatchExternData,
) {
    // Imported modules and records nest; a bound keeps a pathological value finite.
    const MAX_DEPTH: usize = 8;
    match v {
        Value::Num { value, dim } => {
            consts.insert(full.to_owned(), (*value, dim_type_of(*dim)));
        }
        Value::List(xs) => {
            consts.insert(full.to_owned(), (f64::NAN, DimType::List));
            let table = table_value_of_list(xs);
            if let Some(pts) = table.shape {
                extern_data.shape_tables.insert(full.to_owned(), pts);
            }
            if let Some(frames) = table.frames {
                extern_data.wavetables.insert(full.to_owned(), frames);
            }
            if let Some(zones) = table.zones {
                extern_data.sample_zones.insert(full.to_owned(), zones);
            }
        }
        Value::Module(sub) if depth < MAX_DEPTH => {
            collect_extern_map(full, sub, depth + 1, consts, extern_data);
        }
        Value::Record(fields) if depth < MAX_DEPTH => {
            collect_extern_map(full, fields, depth + 1, consts, extern_data);
        }
        _ => {}
    }
}

/// Records every binding of `env` (a module or record) below the dotted path `prefix`.
fn collect_extern_map(
    prefix: &str,
    env: &BTreeMap<String, Value>,
    depth: usize,
    consts: &mut BTreeMap<String, (f64, DimType)>,
    extern_data: &mut PatchExternData,
) {
    for (k, v) in env {
        collect_extern_value(&format!("{prefix}.{k}"), v, depth, consts, extern_data);
    }
}

/// The patch-compiler dimension of an evaluator value's dimension.
pub(crate) fn dim_type_of(dim: DimHint) -> DimType {
    match dim {
        DimHint::None => DimType::Scalar,
        DimHint::Ticks => DimType::ScoreTick,
        DimHint::Seconds => DimType::Seconds,
        DimHint::Hz => DimType::Hz,
        DimHint::Db => DimType::Db,
        DimHint::Ratio => DimType::Ratio,
        DimHint::Bpm => DimType::Bpm,
        DimHint::Semitones => DimType::Semitones,
        DimHint::Pitch => DimType::Pitch,
    }
}

/// An evaluated table value read as each table kind it is a valid form of.
pub(crate) fn table_value_of(v: &Value) -> PatchTableValue {
    match v {
        Value::List(xs) => table_value_of_list(xs),
        _ => PatchTableValue::default(),
    }
}

fn table_value_of_list(xs: &[Value]) -> PatchTableValue {
    PatchTableValue {
        shape: try_as_shape_points(xs),
        frames: try_as_wavetable(xs),
        zones: try_as_sample_zones(xs),
    }
}

fn try_as_shape_points(xs: &[Value]) -> Option<Vec<[f32; 2]>> {
    if xs.len() < 2 {
        return None;
    }
    let mut pts = Vec::with_capacity(xs.len());
    for x in xs {
        if let Value::List(pair) = x {
            if pair.len() == 2 {
                pts.push([pair[0].as_f64()? as f32, pair[1].as_f64()? as f32]);
            } else {
                return None;
            }
        } else {
            return None;
        }
    }
    Some(pts)
}

fn try_as_wavetable(xs: &[Value]) -> Option<Vec<Vec<f32>>> {
    if xs.is_empty() {
        return None;
    }
    let mut frames = Vec::with_capacity(xs.len());
    for x in xs {
        if let Value::List(row) = x {
            if row.len() >= 4 {
                let mut f = Vec::with_capacity(row.len());
                for s in row.iter() {
                    f.push(s.as_f64()? as f32);
                }
                frames.push(f);
            } else {
                return None;
            }
        } else {
            return None;
        }
    }
    Some(frames)
}

fn try_as_sample_zones(xs: &[Value]) -> Option<Vec<muz_types::SampleZoneSpec>> {
    if xs.is_empty() {
        return None;
    }
    let mut zones = Vec::new();
    for x in xs {
        if let Value::Record(r) = x {
            if r.contains_key("path") {
                zones.push(record_to_sample_zone(r));
            } else {
                return None;
            }
        } else {
            return None;
        }
    }
    if zones.is_empty() { None } else { Some(zones) }
}

/// Adds one declaration's notes in one place to the part's pattern value. The chunk's
/// modifiers (written at `source`) stay a scope of their own, reaching only its notes, so
/// a part used as a pattern performs each declaration's clause on that declaration's notes
/// once per place, as the part itself does. A note held past `form_end` (into the tail)
/// does not lengthen the part.
fn merge_part_pattern(
    map: &mut BTreeMap<String, PatternVal>,
    name: &str,
    chunk: PatternVal,
    source: Option<ModifierSource>,
    form_end: i64,
) {
    let entry = map.entry(name.to_owned()).or_default();
    let notes = chunk.notes_scoped_into(&mut entry.scopes, source);
    entry.notes.extend(notes);
    entry.gestures.extend(chunk.gestures);
    entry.span_ticks = entry.span_ticks.max(chunk.span_ticks);
    entry.recompute_span_within(form_end);
}

/// Evaluates an expression of a spine declaration. A failure is reported
/// through `issues` when the caller collects them; the early passes that only
/// pre-seed the spine, before every `let` is bound, do not.
fn spine_eval(
    item: &'static str,
    mod_key: &str,
    expr: &Expr,
    eval: &mut Evaluator,
    issues: &mut Option<&mut Vec<Diagnostic>>,
) -> Option<Value> {
    match eval.eval_in_module(mod_key, expr, &BTreeMap::new()) {
        Ok(v) => Some(v),
        Err(message) => {
            if let Some(sink) = issues {
                let issue = BindIssue::SpineEval { item, message };
                push_unique(sink, issue.diagnostic(mod_key, expr.span));
            }
            None
        }
    }
}

fn spine_type_issue(
    item: &'static str,
    expected: &'static str,
    found: &Value,
    mod_key: &str,
    span: ByteSpan,
    issues: &mut Option<&mut Vec<Diagnostic>>,
) {
    if let Some(sink) = issues {
        let issue = BindIssue::SpineType {
            item,
            expected,
            found: value_kind(found),
        };
        push_unique(sink, issue.diagnostic(mod_key, span));
    }
}

/// A length written in beats (or as a bare beat count), in ticks.
fn spine_length_ticks(
    item: &'static str,
    mod_key: &str,
    expr: &Expr,
    eval: &mut Evaluator,
    issues: &mut Option<&mut Vec<Diagnostic>>,
) -> Option<i64> {
    let v = spine_eval(item, mod_key, expr, eval, issues)?;
    match &v {
        Value::Num {
            value,
            dim: DimHint::Ticks | DimHint::None,
        } if value.is_finite() => v.as_ticks(),
        _ => {
            spine_type_issue(item, "a length in beats", &v, mod_key, expr.span, issues);
            None
        }
    }
}

/// The entry of a spine declaration that applies to one section occurrence:
/// one written for `id` itself (`verse#2`) first, then one for every
/// occurrence of `name` (`verse`).
fn entry_for_section<'a, T>(
    items: &'a [T],
    section: impl Fn(&T) -> &SectionRef,
    id: &str,
    name: &str,
) -> Option<&'a T> {
    items
        .iter()
        .find(|x| section(x).occurrence.is_some() && section(x).display_key() == id)
        .or_else(|| {
            items
                .iter()
                .find(|x| section(x).occurrence.is_none() && section(x).name == name)
        })
}

/// Name of a section occurrence id (`verse` for `verse#2`).
fn section_name(id: &str) -> &str {
    id.split('#').next().unwrap_or(id)
}

/// Meter written for the whole of one section occurrence, if any.
fn section_wide_meter(
    meter_decl: Option<&(String, MeterDecl)>,
    id: &str,
    name: &str,
) -> Option<Meter> {
    let (_, m) = meter_decl?;
    let section_wide: Vec<&MeterOverride> = m
        .overrides
        .iter()
        .filter(|o| o.at_bar.is_none() && o.at_offset.is_none())
        .collect();
    entry_for_section(&section_wide, |o| &o.section, id, name).map(|o| o.meter)
}

/// Where a mid-section meter change is written.
enum ChangeAt {
    Bar(u32),
    Offset(i64),
}

/// Lays out the bar table of one section occurrence: `count` bars from
/// `start`, the first in `meter`, then each in the meter of the latest change
/// declared at or before it. Returns the meter of the first bar, the changes
/// at the bars where they take effect, and where the section ends.
#[allow(clippy::too_many_arguments)]
fn layout_section_bars(
    id: &str,
    name: &str,
    start: ScoreTick,
    count: u32,
    meter: Meter,
    meter_decl: Option<&(String, MeterDecl)>,
    eval: &mut Evaluator,
    issues: &mut Option<&mut Vec<Diagnostic>>,
) -> (Meter, Vec<(ScoreTick, Meter)>, ScoreTick) {
    // (where, meter, written for this occurrence, span)
    let mut changes: Vec<(ChangeAt, Meter, bool, ByteSpan)> = Vec::new();
    let mut decl_file = "";
    if let Some((mk, m)) = meter_decl {
        decl_file = mk;
        for ov in &m.overrides {
            let specific = ov.section.occurrence.is_some() && ov.section.display_key() == id;
            let generic = ov.section.occurrence.is_none() && ov.section.name == name;
            if !(specific || generic) {
                continue;
            }
            let at = if let Some(b) = ov.at_bar {
                ChangeAt::Bar(b)
            } else if let Some(expr) = &ov.at_offset {
                match spine_length_ticks("meter change offset", mk, expr, eval, issues) {
                    Some(t) => ChangeAt::Offset(t),
                    None => continue,
                }
            } else {
                continue;
            };
            changes.push((at, ov.meter, specific, ov.span));
        }
    }
    let mut used = vec![false; changes.len()];
    let mut first = meter;
    let mut current = meter;
    let mut out = Vec::new();
    let mut bar_starts = Vec::with_capacity(count as usize);
    let mut cursor = start;
    for bar in 1..=count {
        let offset = cursor.0 - start.0;
        // A change written for this occurrence wins over one for every occurrence.
        let mut chosen: Option<(usize, bool)> = None;
        for (k, (at, _, specific, _)) in changes.iter().enumerate() {
            let here = match at {
                ChangeAt::Bar(b) => *b == bar,
                ChangeAt::Offset(o) => *o == offset,
            };
            if here {
                used[k] = true;
                if chosen.is_none_or(|(_, s)| *specific >= s) {
                    chosen = Some((k, *specific));
                }
            }
        }
        if let Some((k, _)) = chosen {
            current = changes[k].1;
            if bar == 1 {
                first = current;
            } else {
                out.push((cursor, current));
            }
        }
        bar_starts.push(offset);
        cursor = ScoreTick(cursor.0 + current.bar_ticks().0);
    }
    let total = cursor.0 - start.0;
    if let Some(sink) = issues {
        for ((at, _, _, span), used) in changes.iter().zip(&used) {
            if *used {
                continue;
            }
            let issue = match *at {
                ChangeAt::Bar(bar) => BindIssue::MeterChangePastSection {
                    section: id.to_owned(),
                    bar,
                    section_bars: count,
                },
                ChangeAt::Offset(o) if (0..total).contains(&o) => BindIssue::MeterChangeInsideBar {
                    section: id.to_owned(),
                    offset_beats: o as f64 / CANONICAL_PPQ as f64,
                    bar: bar_starts.partition_point(|&s| s <= o) as u32,
                },
                ChangeAt::Offset(_) => BindIssue::MeterChangePastSection {
                    section: id.to_owned(),
                    bar: count + 1,
                    section_bars: count,
                },
            };
            push_unique(sink, issue.diagnostic(decl_file, *span));
        }
    }
    (first, out, cursor)
}

/// Tempo in force at `tick` under `curve`.
fn tempo_bpm_at(curve: &TempoCurve, tick: ScoreTick) -> f64 {
    match curve {
        TempoCurve::ConstantBpm(b) => *b,
        TempoCurve::LinearRamp { start_bpm, .. } => *start_bpm,
        TempoCurve::PiecewisePoints(pts) => {
            let idx = pts.partition_point(|p| p.0 <= tick);
            match (idx.checked_sub(1).map(|i| pts[i]), pts.get(idx).copied()) {
                (None, Some(next)) => next.1,
                (Some(prev), None) => prev.1,
                (Some((t0, b0, true)), Some((t1, b1, _))) if t1 > t0 => {
                    b0 + (b1 - b0) * (tick.0 - t0.0) as f64 / (t1.0 - t0.0) as f64
                }
                (Some(prev), Some(_)) => prev.1,
                (None, None) => 120.0,
            }
        }
    }
}

/// Evaluates a tempo ramp curve law at normalized beat progress `u` in `[0.0, 1.0]`.
fn eval_tempo_ramp(
    start_bpm: f64,
    end_bpm: f64,
    curve: muz_syntax::ast::TempoRampCurve,
    u: f64,
) -> f64 {
    use muz_syntax::ast::TempoRampCurve;
    let u = u.clamp(0.0, 1.0);
    match curve {
        TempoRampCurve::Linear => start_bpm + (end_bpm - start_bpm) * u,
        TempoRampCurve::Exp => {
            if start_bpm > 0.0 && end_bpm > 0.0 {
                start_bpm * (end_bpm / start_bpm).powf(u)
            } else {
                start_bpm + (end_bpm - start_bpm) * u
            }
        }
        TempoRampCurve::EaseIn => start_bpm + (end_bpm - start_bpm) * (u * u),
        TempoRampCurve::EaseOut => {
            let inv = 1.0 - u;
            start_bpm + (end_bpm - start_bpm) * (1.0 - inv * inv)
        }
        TempoRampCurve::EaseInOut => start_bpm + (end_bpm - start_bpm) * (u * u * (3.0 - 2.0 * u)),
        TempoRampCurve::Log => {
            let shaped = (1.0 + (std::f64::consts::E - 1.0) * u).ln();
            start_bpm + (end_bpm - start_bpm) * shaped
        }
    }
}

/// Lowers a tempo ramp spanning `full_span` over the slice `sub_span`. Linear ramps keep
/// exact 2-point `PiecewisePoints`; non-linear laws sample a dense smooth piecewise curve.
fn sample_tempo_ramp(
    start_bpm: f64,
    end_bpm: f64,
    curve: muz_syntax::ast::TempoRampCurve,
    full_span: TickSpan,
    sub_span: TickSpan,
) -> TempoCurve {
    let total_ticks = (full_span.end.0 - full_span.start.0).max(1) as f64;
    let bpm_at = |t: ScoreTick| {
        let u = (t.0 - full_span.start.0) as f64 / total_ticks;
        eval_tempo_ramp(start_bpm, end_bpm, curve, u)
    };
    if curve == muz_syntax::ast::TempoRampCurve::Linear || sub_span.end <= sub_span.start {
        return TempoCurve::PiecewisePoints(vec![
            (sub_span.start, bpm_at(sub_span.start), true),
            (sub_span.end, bpm_at(sub_span.end), true),
        ]);
    }
    let sub_ticks = sub_span.end.0 - sub_span.start.0;
    let beats = sub_ticks as f64 / CANONICAL_PPQ as f64;
    let steps = ((beats * 4.0).ceil() as usize).clamp(32, 256);
    let mut pts = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let t = if i == steps {
            sub_span.end
        } else {
            ScoreTick(sub_span.start.0 + (sub_ticks as i128 * i as i128 / steps as i128) as i64)
        };
        pts.push((t, bpm_at(t), true));
    }
    TempoCurve::PiecewisePoints(pts)
}

/// The piece's default tempo before it is laid over the sections.
enum DefaultTempo {
    Curve(TempoCurve),
    /// `tempo ramp(a -> b[, curve])`: one ramp from the start of the form to
    /// its end, not one per section.
    Ramp {
        start_bpm: f64,
        end_bpm: f64,
        curve: muz_syntax::ast::TempoRampCurve,
    },
}

#[allow(clippy::too_many_arguments)]
fn build_form_spine(
    pickup_decl: Option<&(String, PickupDecl)>,
    tail_decl: Option<&(String, TailDecl)>,
    meter_decl: Option<&(String, MeterDecl)>,
    tempo_decl: Option<&(String, TempoDecl)>,
    key_decl: Option<&(String, KeyDecl)>,
    form_decl: Option<&(String, FormDecl)>,
    harmonies: &[(String, HarmonyDecl)],
    part_decls: &[(String, PartDecl)],
    main_bars: Option<u32>,
    eval: &mut Evaluator,
    mut issues: Option<&mut Vec<Diagnostic>>,
) -> FormSpine {
    let default_meter = meter_decl.map_or(Meter { beats: 4, unit: 4 }, |(_, m)| m.default);
    let key = key_decl.map(|(_, k)| KeySignature {
        root: k.root,
        mode: k.mode,
    });

    // The sections of the form, in order, with how many bars each has.
    let entries: Vec<(String, u32)> = match form_decl {
        Some((_, form)) => form
            .entries
            .iter()
            .map(|e| (e.section.name.clone(), e.bars))
            .collect(),
        None => {
            // Without `form` the piece is one section as long as its longest
            // part: `main_bars` once the parts are measured, a guess before that.
            let bars = main_bars.unwrap_or_else(|| {
                part_decls
                    .iter()
                    .map(|(_, p)| estimate_part_bars(p))
                    .max()
                    .unwrap_or(4)
                    .max(1)
            });
            vec![("main".to_owned(), bars)]
        }
    };
    let ids: Vec<String> = {
        let mut occ_counts: BTreeMap<&str, u32> = BTreeMap::new();
        entries
            .iter()
            .map(|(name, _)| {
                let occ = occ_counts.entry(name).or_insert(0);
                *occ += 1;
                format!("{name}#{occ}")
            })
            .collect()
    };

    // The pickup bar comes before bar 1 of the form, in its own section.
    let mut pickup: Option<(ScoreTick, Meter)> = None;
    if let Some((mk, pd)) = pickup_decl
        && let Some(ticks) = spine_length_ticks("pickup", mk, &pd.duration, eval, &mut issues)
    {
        let first_meter = ids.first().map_or(default_meter, |id| {
            section_wide_meter(meter_decl, id, section_name(id)).unwrap_or(default_meter)
        });
        let meter = section_wide_meter(meter_decl, PICKUP_SECTION_ID, PICKUP_SECTION)
            .unwrap_or(first_meter);
        let bar = meter.bar_ticks().0;
        if ticks > 0 && ticks <= bar {
            pickup = Some((ScoreTick(ticks), meter));
        } else if let Some(sink) = &mut issues {
            let issue = BindIssue::BadPickup {
                pickup_beats: ticks as f64 / CANONICAL_PPQ as f64,
                bar_beats: bar as f64 / CANONICAL_PPQ as f64,
            };
            push_unique(sink, issue.diagnostic(mk, pd.duration.span));
        }
        if pickup.is_some()
            && let Some(sink) = &mut issues
            && let Some((form_file, form)) = form_decl
            && let Some(entry) = form
                .entries
                .iter()
                .find(|e| e.section.name == PICKUP_SECTION)
        {
            push_unique(
                sink,
                BindIssue::PickupSectionClash.diagnostic(form_file, entry.span),
            );
        }
    }

    // Bar tables first: section spans do not depend on tempo or harmony.
    let placeholder = TempoCurve::ConstantBpm(120.0);
    let mut sections: Vec<SectionSpine> = Vec::with_capacity(entries.len() + 1);
    if let Some((ticks, meter)) = pickup {
        sections.push(SectionSpine {
            id: PICKUP_SECTION_ID.to_owned(),
            span: TickSpan {
                start: ScoreTick::ZERO,
                end: ticks,
            },
            meter,
            tempo: placeholder.clone(),
            harmony: Vec::new(),
            meter_changes: Vec::new(),
        });
    }
    let mut cursor = pickup.map_or(ScoreTick::ZERO, |(t, _)| t);
    for ((name, count), id) in entries.iter().zip(ids) {
        let meter = section_wide_meter(meter_decl, &id, name).unwrap_or(default_meter);
        let (meter, meter_changes, end) = layout_section_bars(
            &id,
            name,
            cursor,
            *count,
            meter,
            meter_decl,
            eval,
            &mut issues,
        );
        sections.push(SectionSpine {
            id,
            span: TickSpan { start: cursor, end },
            meter,
            tempo: placeholder.clone(),
            harmony: Vec::new(),
            meter_changes,
        });
        cursor = end;
    }
    let form_end = cursor;

    // Tempo of each section: its own override, else the piece's tempo.
    let default_tempo = match tempo_decl.map(|(mk, t)| (mk, &t.default)) {
        None => DefaultTempo::Curve(TempoCurve::ConstantBpm(120.0)),
        Some((
            _,
            &TempoSpec::Ramp {
                start_bpm,
                end_bpm,
                curve,
            },
        )) => DefaultTempo::Ramp {
            start_bpm,
            end_bpm,
            curve,
        },
        Some((mk, spec)) => {
            let whole = TickSpan {
                start: ScoreTick::ZERO,
                end: form_end,
            };
            DefaultTempo::Curve(tempo_spec_to_curve(spec, mk, whole, eval, &mut issues))
        }
    };
    let mut overridden: Vec<bool> = Vec::with_capacity(sections.len());
    for sec in &mut sections {
        let name = section_name(&sec.id).to_owned();
        let own = tempo_decl.and_then(|(mk, t)| {
            entry_for_section(&t.overrides, |o| &o.section, &sec.id, &name).map(|o| (mk, o))
        });
        overridden.push(own.is_some());
        sec.tempo = match (own, &default_tempo) {
            (Some((mk, o)), _) => tempo_spec_to_curve(&o.tempo, mk, sec.span, eval, &mut issues),
            (None, DefaultTempo::Curve(c)) => c.clone(),
            (
                None,
                DefaultTempo::Ramp {
                    start_bpm,
                    end_bpm,
                    curve,
                },
            ) => sample_tempo_ramp(
                *start_bpm,
                *end_bpm,
                *curve,
                TickSpan {
                    start: ScoreTick::ZERO,
                    end: form_end,
                },
                sec.span,
            ),
        };
    }
    // A pickup without its own tempo leads into the first section at its tempo.
    if pickup.is_some() && !overridden[0] && overridden.get(1) == Some(&true) {
        let bpm = tempo_bpm_at(&sections[1].tempo, sections[1].span.start);
        sections[0].tempo = TempoCurve::ConstantBpm(bpm);
    }

    // Harmony, one written bar to each bar of the section's table.
    for sec in &mut sections {
        let name = section_name(&sec.id).to_owned();
        let mut decl = entry_for_section(harmonies, |(_, h)| &h.section, &sec.id, &name);
        if form_decl.is_none() && sec.id != PICKUP_SECTION_ID && decl.is_none() {
            // Without `form` any harmony that is not the pickup's is the piece's.
            decl = harmonies
                .iter()
                .find(|(_, h)| h.section.name != PICKUP_SECTION);
        }
        if let Some((mk, h)) = decl {
            let bars = sec.bars();
            let issues = issues.as_deref_mut();
            sec.harmony = lower_harmony_for_bars(&h.bars, h.repeat, &bars, mk, eval, issues);
        }
    }

    let tail_s = tail_decl.and_then(|(mk, td)| {
        let val = spine_eval("tail", mk, &td.duration, eval, &mut issues)?;
        match val {
            Value::Num {
                value,
                dim: DimHint::Seconds | DimHint::None,
            } if value.is_finite() => Some(value.max(0.0)),
            Value::Num {
                value,
                dim: DimHint::Ticks,
            } if value.is_finite() => {
                let end_bpm = sections
                    .last()
                    .map_or(120.0, |s| tempo_bpm_at(&s.tempo, s.span.end))
                    .max(1.0);
                let beats = value.max(0.0) / CANONICAL_PPQ as f64;
                Some(beats * 60.0 / end_bpm)
            }
            other => {
                let expected = "a duration in seconds or beats";
                spine_type_issue("tail", expected, &other, mk, td.duration.span, &mut issues);
                None
            }
        }
    });

    // Sections declared in a key of their own.
    let mut section_keys = BTreeMap::new();
    if let Some((_, k)) = key_decl {
        for sec in &sections {
            let name = section_name(&sec.id);
            if let Some(ov) = entry_for_section(&k.overrides, |o| &o.section, &sec.id, name) {
                let key = KeySignature {
                    root: ov.root,
                    mode: ov.mode,
                };
                section_keys.insert(sec.id.clone(), key);
            }
        }
    }

    let spine = FormSpine {
        key,
        section_keys,
        sections,
        part_overrides: BTreeMap::new(),
        pickup_ticks: pickup.map_or(ScoreTick::ZERO, |(t, _)| t),
        tail_s,
    };

    // Every section a spine declaration names is in the form.
    if let Some(sink) = issues {
        let mut refs: Vec<(&str, &SectionRef)> = Vec::new();
        if let Some((mk, m)) = meter_decl {
            refs.extend(m.overrides.iter().map(|o| (mk.as_str(), &o.section)));
        }
        if let Some((mk, t)) = tempo_decl {
            refs.extend(t.overrides.iter().map(|o| (mk.as_str(), &o.section)));
        }
        if let Some((mk, k)) = key_decl {
            refs.extend(k.overrides.iter().map(|o| (mk.as_str(), &o.section)));
        }
        if form_decl.is_some() {
            refs.extend(harmonies.iter().map(|(mk, h)| (mk.as_str(), &h.section)));
        }
        for (mk, sr) in refs {
            if let Err(issue) = resolve_section_ref(&spine, sr) {
                push_unique(sink, issue.diagnostic(mk, sr.span));
            }
        }
    }
    spine
}

fn estimate_part_bars(p: &PartDecl) -> u32 {
    if let Some(sc) = &p.body.score {
        // Bars of a repeat ending count only on the passes that play them.
        let total: u32 = sc
            .segments
            .iter()
            .map(|s| {
                (1..=s.repeat.max(1))
                    .map(|pass| {
                        let mut ending = None;
                        s.bars
                            .iter()
                            .filter(|b| {
                                if let Some(e) = &b.ending {
                                    ending = Some(e);
                                }
                                ending.is_none_or(|e| e.passes.contains(&pass))
                            })
                            .count() as u32
                    })
                    .sum::<u32>()
            })
            .sum();
        return total.max(1);
    }
    if let Some(dr) = &p.body.drums {
        let total: u32 = dr
            .groups
            .iter()
            .map(|g| g.bar_count() as u32 * g.repeat.max(1))
            .sum();
        return total.max(1);
    }
    4
}

/// Lays `harmony` bars over a bar table: each written bar takes the next bar
/// of the table, and the chords in it share that bar evenly. The written bars
/// repeat `repeat` times or until the table runs out. An `NC` / `-` atom is a
/// `None` change: no chord is active from there until the next chord, and `%`
/// after it repeats the silence. A part-local harmony replaces the section's
/// from its first bar, so its leading `NC` is a change too.
fn lower_harmony_for_bars(
    bars: &[HarmonyBar],
    repeat: u32,
    table: &[Bar],
    mod_key: &str,
    eval: &mut Evaluator,
    mut issues: Option<&mut Vec<Diagnostic>>,
) -> Vec<(ScoreTick, Option<ChordSpec>)> {
    if bars.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<(ScoreTick, Option<ChordSpec>)> = Vec::new();
    let mut slots = table.iter();
    let mut last_chord: Option<ChordSpec> = None;

    'written: for _ in 0..repeat.max(1) {
        for bar in bars {
            let Some(slot) = slots.next() else {
                break 'written;
            };
            // Expand any `#{expr}` interpolation atoms in this bar
            let mut expanded: Vec<Option<ChordSpec>> = Vec::new();
            for atom in &bar.atoms {
                match atom {
                    HarmonyAtom::Chord(spec, _) => {
                        last_chord = Some(spec.clone());
                        expanded.push(Some(spec.clone()));
                    }
                    HarmonyAtom::RepeatPrev(_) => {
                        expanded.push(last_chord.clone());
                    }
                    HarmonyAtom::NoChord(_) => {
                        last_chord = None;
                        expanded.push(None);
                    }
                    HarmonyAtom::Interpolation(expr) => {
                        let Some(val) = spine_eval("harmony", mod_key, expr, eval, &mut issues)
                        else {
                            continue;
                        };
                        let symbols: Vec<String> = match &val {
                            Value::Str(s) => vec![s.clone()],
                            Value::List(xs) if xs.iter().all(|x| x.as_str().is_some()) => xs
                                .iter()
                                .filter_map(|x| x.as_str().map(str::to_owned))
                                .collect(),
                            other => {
                                let expected = "a chord symbol or a list of chord symbols";
                                spine_type_issue(
                                    "harmony",
                                    expected,
                                    other,
                                    mod_key,
                                    expr.span,
                                    &mut issues,
                                );
                                continue;
                            }
                        };
                        for text in symbols {
                            match parse_chord_spec(&text) {
                                Ok(spec) => {
                                    last_chord = Some(spec.clone());
                                    expanded.push(Some(spec));
                                }
                                Err(_) => {
                                    if let Some(sink) = &mut issues {
                                        let issue = BindIssue::BadChord { text };
                                        push_unique(sink, issue.diagnostic(mod_key, expr.span));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let count = expanded.len().max(1) as i64;
            let step = slot.ticks() / count;
            for (i, ch) in expanded.into_iter().enumerate() {
                // `NC` right after `NC` changes nothing. A leading `NC` is kept:
                // in a part's own `harmony` it covers the section's chord.
                if ch.is_none() && out.last().is_some_and(|(_, prev)| prev.is_none()) {
                    continue;
                }
                out.push((ScoreTick(slot.start.0 + i as i64 * step), ch));
            }
        }
    }
    out
}

/// Reports a `lyrics` string whose syllables do not match the part's notes.
/// `lowered` is the span the part was lowered into: a section, or an override's
/// window within one.
#[allow(clippy::too_many_arguments)]
fn warn_lyric_mismatch(
    part_id: &str,
    mismatch: LyricMismatch,
    span: ByteSpan,
    lowered: TickSpan,
    spine: &FormSpine,
    mod_key: &str,
    eval: &mut Evaluator,
) {
    // Barlines in the lyric can count past the place: count on from its last section.
    let last_of_place = ScoreTick(lowered.end.0.saturating_sub(1).max(lowered.start.0));
    let found = if mismatch.at >= lowered.end
        && let Some(sec) = spine.section_at(last_of_place)
    {
        Some((
            sec.id.clone(),
            bar_counted_in(spine, part_id, sec, mismatch.at),
        ))
    } else {
        bar_in_section(spine, part_id, mismatch.at)
    };
    let Some((id, bar)) = found else {
        return;
    };
    let id = &id;
    // Barlines in the lyric can count past the bars the part has.
    let place_in_form = if mismatch.at >= lowered.end {
        format!("past the end of the part in section `{id}` (bar {bar})")
    } else {
        format!("bar {bar} of section `{id}`")
    };
    let LyricMismatch {
        notes, syllables, ..
    } = mismatch;
    let message = if mismatch.per_bar {
        let effect = if mismatch.unsung_note {
            "a note gets no word"
        } else {
            "a syllable is dropped"
        };
        format!(
            "part `{part_id}`: {place_in_form} has {notes} notes for {syllables} lyric syllables (`~` counts as one), so {effect}"
        )
    } else {
        let place = if mismatch.unsung_note {
            "the first note left without one is"
        } else {
            "the syllables run out of notes"
        };
        format!(
            "part `{part_id}`: {notes} notes but {syllables} lyric syllables (`~` counts as one) in section `{id}`; {place} in bar {bar}. Words are handed out in order, so the slip may be earlier: add `|` barlines to the lyrics to find its bar"
        )
    };
    let warning = Diagnostic {
        code: DiagCode::W0302,
        severity: DiagnosticSeverity::Warning,
        file: mod_key.to_owned(),
        span,
        message,
    };
    if !eval.warnings.contains(&warning) {
        eval.warnings.push(warning);
    }
}

/// The lyric text of a part body: the literal of `lyrics "..."`, or the value of a
/// `lyrics <expr>` evaluated in the module. A value that is not a string is an error.
fn resolve_part_lyrics(
    body: &PartBody,
    mod_key: &str,
    eval: &mut Evaluator,
) -> Result<Option<(String, ByteSpan)>, Diagnostic> {
    if let Some(lit) = &body.lyrics {
        return Ok(Some(lit.clone()));
    }
    let Some(expr) = &body.lyrics_expr else {
        return Ok(None);
    };
    let error = |message: String| Diagnostic {
        code: DiagCode::E0303,
        severity: DiagnosticSeverity::Error,
        file: mod_key.to_owned(),
        span: expr.span,
        message,
    };
    // A track, bus or part id is not text: a misspelled or wrong name anywhere in the
    // expression is reported instead of being sung as the word it spells.
    match eval.eval_text_in_module(mod_key, expr) {
        Ok(Value::Str(s)) => Ok(Some((s, expr.span))),
        Ok(other) => {
            let found = match other {
                Value::Null => "null",
                Value::Bool(_) => "a boolean",
                Value::Num { .. } => "a number",
                Value::List(_) => "a list",
                Value::Record(_) => "a record",
                Value::Pattern(_) => "a pattern",
                _ => "a non-string value",
            };
            Err(error(format!("`lyrics` expects a string, found {found}")))
        }
        Err(msg) => Err(eval.error_diagnostic(DiagCode::E0303, mod_key, expr.span, msg)),
    }
}

/// What lowering one part body into one place produced.
#[derive(Clone, Debug)]
pub(crate) struct BodyLowering {
    events: Vec<ScoreEvent>,
    syllables: Vec<crate::SyllableSpan>,
    pub(crate) perf: PartPerformanceData,
    /// The placed notes, published as the part's pattern value.
    pub(crate) pattern: PlacedPattern,
    /// The innermost scope of `pattern` that reaches each tone, for tones a spliced
    /// pattern with modifiers of its own brought.
    tone_scopes: BTreeMap<DefId, u32>,
    vocal_opts: VocalSynthOptions,
    /// Voicings that ring on past their written length.
    ringing: Vec<DefId>,
}

/// The pattern value of one lowered part body: a [`PatternVal`] read from no
/// `drums { }` value, so a [`crate::CompileSession`] can keep it (and move it to the
/// compile thread) with the rest of the lowering.
#[derive(Clone, Debug)]
pub(crate) struct PlacedPattern {
    pub(crate) notes: Vec<PatternNote>,
    span_ticks: i64,
    gestures: Vec<crate::perf_meta::ScoreGesture>,
    modifiers: Vec<PerformModifier>,
    scopes: Vec<crate::eval::PatternScope>,
}

impl PlacedPattern {
    fn into_pattern(self) -> PatternVal {
        PatternVal {
            notes: self.notes,
            span_ticks: self.span_ticks,
            gestures: self.gestures,
            modifiers: self.modifiers,
            scopes: self.scopes,
            notation: Default::default(),
        }
    }
}

/// Lowers a part body (its `score`, `drums`, `lyrics` and `with`) into the
/// place `section_start..section_end`. `scope` names the place for ids and
/// `place` describes it in diagnostics.
#[allow(clippy::too_many_arguments)]
fn lower_part_body(
    part_id: &str,
    body: &PartBody,
    lyrics: Option<&(String, ByteSpan)>,
    voicing: Option<score_lower::DegreeVoicing>,
    section_start: ScoreTick,
    section_end: ScoreTick,
    meter: Meter,
    spine: &FormSpine,
    mod_key: &str,
    eval: &mut Evaluator,
    scope: &str,
    place: &str,
    diagnostics: &mut Vec<Diagnostic>,
    written_end: &mut ScoreTick,
) -> BodyLowering {
    let mut events = Vec::new();
    let mut perf = PartPerformanceData::default();
    let mut pat_notes: Vec<PatternNote> = Vec::new();
    let mut scopes = Vec::new();
    let mut tone_scopes = BTreeMap::new();
    let mut vocal_opts = VocalSynthOptions::default();
    let mut ringing = Vec::new();

    // The caller reports the clause's errors once per declaration; a section that recurs
    // would otherwise repeat them for every occurrence.
    let (with, _) = eval_with_clause(body, mod_key, eval);
    perf.modifiers = with.modifiers;
    vocal_opts.merge_from(&with.vocal_opts);

    // Where the written bars end, whether or not they fit.
    let mut body_end = section_start;
    let span = TickSpan {
        start: section_start,
        end: section_end,
    };
    let grid = BarGrid::Placed {
        spine,
        part: part_id,
        start: section_start,
        fallback: meter,
    };
    let prev_module = std::mem::replace(&mut eval.current_module, mod_key.to_owned());
    // The score and the drums of one body are read by the same lowering as a
    // pattern value and placed side by side.
    let blocks = (body.score.iter().map(Ok)).chain(body.drums.iter().map(Err));
    for block in blocks {
        let mut frame = ScoreFrame::placed(grid);
        let (read, src, kind) = match block {
            Ok(score) => (
                eval.eval_score_block_framed(score, &BTreeMap::new(), &mut frame),
                score.span,
                "score",
            ),
            Err(drums) => (
                eval.eval_drums_block_framed(drums, &BTreeMap::new(), &mut frame),
                drums.span,
                "drums",
            ),
        };
        let issues = std::mem::take(&mut frame.issues);
        let written_bars = Some(frame.bars.len());
        report_score_issues(issues, mod_key, diagnostics, eval);
        let pat = match read {
            Ok(pat) => pat,
            Err(message) => {
                let diag = eval.error_diagnostic(DiagCode::E0303, mod_key, src, message);
                push_unique(diagnostics, diag);
                continue;
            }
        };
        let block_scope = format!("{scope} {kind}");
        let placement = Placement {
            part: part_id,
            scope: &block_scope,
            start: section_start,
            end: section_end,
            spine,
            voicing,
        };
        let placed = score_lower::place(&pat, &placement);
        let written = written_within_form(&placed.notes, pat.span_ticks, span, spine);
        report_placement(
            &placed,
            written,
            written_bars,
            span,
            part_id,
            place,
            mod_key,
            src,
            spine,
            diagnostics,
            eval,
        );
        body_end = body_end.max(ScoreTick(section_start.0 + written));
        events.extend(placed.events);
        perf.tone_meta.extend(placed.metas);
        perf.tone_sources.extend(placed.tone_sources);
        perf.gestures.extend(placed.gestures);
        // Each block's scopes (from spliced patterns) join the body's.
        let base = scopes.len() as u32;
        tone_scopes.extend(placed.tone_scopes.iter().map(|(t, s)| (*t, s + base)));
        let block = PatternVal {
            notes: placed.notes,
            scopes: pat.scopes,
            ..PatternVal::default()
        };
        pat_notes.extend(block.notes_scoped_into(&mut scopes, None));
        ringing.extend(placed.ringing);
    }
    eval.current_module = prev_module;
    events.sort_by_key(|ev| match ev {
        ScoreEvent::Voicing { at, .. } => *at,
    });
    *written_end = (*written_end).max(body_end);

    let syllables = if let Some((lyr, span)) = lyrics {
        for (word, kept) in foreign_lyric_words(lyr) {
            let issue = BindIssue::LyricNotEnglish { word, kept };
            report(issue, mod_key, *span, diagnostics, eval);
        }
        let bars = BarLines::of_place(spine, part_id, section_start, section_end, meter);
        // A grace note takes no syllable of its own: it sings the syllable of
        // the note it leads into.
        let is_grace = |ev: &ScoreEvent| {
            let ScoreEvent::Voicing { tones, .. } = ev;
            !tones.is_empty()
                && tones.iter().all(|t| {
                    perf.tone_meta
                        .get(&t.id)
                        .is_some_and(|m| m.tags.iter().any(|g| g == crate::eval::GRACE_TAG))
                })
        };
        let sung: Vec<ScoreEvent> = events.iter().filter(|e| !is_grace(e)).cloned().collect();
        let (mut syllables, mismatch) = align_lyrics(lyr, &sung, &bars);
        for grace in events.iter().filter(|e| is_grace(e)) {
            let ScoreEvent::Voicing { at, .. } = grace;
            let led = sung.iter().find_map(|e| {
                let ScoreEvent::Voicing { at: m, .. } = e;
                (m >= at).then_some(*m)
            });
            if let Some(led) = led
                && let Some(syl) = syllables.iter_mut().find(|s| s.span.start == led)
            {
                syl.text_at = Some(led);
                syl.span.start = syl.span.start.min(*at);
            }
        }
        if let Some(mismatch) = mismatch {
            let lowered = TickSpan {
                start: section_start,
                end: section_end,
            };
            warn_lyric_mismatch(part_id, mismatch, *span, lowered, spine, mod_key, eval);
        }
        syllables
    } else {
        Vec::new()
    };

    // Stamp aligned `lyrics "..."` syllables onto `pat_notes` so `part_lyrics(part)` works
    // identically for declarative `lyrics "..."` blocks and `vocals.sing(...)` patterns.
    if !syllables.is_empty() {
        for syl in &syllables {
            // A grace note sings into the syllable but never takes it.
            let mut covered: Vec<usize> = pat_notes
                .iter()
                .enumerate()
                .filter(|(_, n)| n.at_ticks >= syl.span.start.0 && n.at_ticks < syl.span.end.0)
                .filter(|(_, n)| !n.tags.iter().any(|t| t == crate::eval::GRACE_TAG))
                .map(|(i, _)| i)
                .collect();
            covered.sort_by_key(|&i| (pat_notes[i].at_ticks, i));
            let mut last_onset: Option<(i64, u64)> = None;
            let mut onset_rank = 0usize;
            for i in covered {
                let key = (pat_notes[i].at_ticks, pat_notes[i].voicing_group);
                if pat_notes[i].voicing_group != 0 && last_onset == Some(key) {
                    continue;
                }
                if pat_notes[i].voicing_group != 0 {
                    last_onset = Some(key);
                }
                if pat_notes[i].vocal.lyric.is_none() {
                    pat_notes[i].vocal.lyric = Some(if onset_rank == 0 {
                        syl.text.clone()
                    } else {
                        "~".to_owned()
                    });
                }
                onset_rank += 1;
            }
        }
    }

    let mut pattern = PatternVal {
        notes: pat_notes,
        // An open-ended block is as long as what was written into it.
        span_ticks: if section_end == OPEN_END {
            body_end.0
        } else {
            section_end.0
        },
        gestures: perf.gestures.clone(),
        modifiers: perf.modifiers.clone(),
        scopes,
        notation: Default::default(),
    };
    pattern.recompute_span_within(form_end(spine));
    let pattern = PlacedPattern {
        notes: pattern.notes,
        span_ticks: pattern.span_ticks,
        gestures: pattern.gestures,
        modifiers: pattern.modifiers,
        scopes: pattern.scopes,
    };

    BodyLowering {
        events,
        syllables,
        perf,
        pattern,
        tone_scopes,
        vocal_opts,
        ringing,
    }
}

/// The evaluated `with` clause of one part or override body.
#[derive(Default)]
struct WithClause {
    modifiers: Vec<PerformModifier>,
    /// Source span of the item each modifier came from, parallel to `modifiers`.
    spans: Vec<ByteSpan>,
    vocal_opts: VocalSynthOptions,
}

/// Evaluates the `with` items of `body`, returning the clause and one error per bad item.
fn eval_with_clause(
    body: &PartBody,
    mod_key: &str,
    eval: &mut Evaluator,
) -> (WithClause, Vec<Diagnostic>) {
    let mut clause = WithClause::default();
    let mut errors = Vec::new();
    for item in &body.modifiers {
        let collected = eval_with_item(item, mod_key, eval).and_then(|val| {
            collect_modifier_value(val, &mut clause).map_err(|e| Diagnostic {
                code: e.code().to_owned(),
                severity: DiagnosticSeverity::Error,
                file: mod_key.to_owned(),
                span: item.span,
                message: e.to_string(),
            })
        });
        // A list item contributes several modifiers, all written at the item.
        clause.spans.resize(clause.modifiers.len(), item.span);
        if let Err(diagnostic) = collected {
            errors.push(diagnostic);
        }
    }
    (clause, errors)
}

/// Evaluates one `with` item. A call whose name is a built-in modifier resolves to that
/// constructor even when the module binds the same name, so importing a library that
/// defines `flam` or `roll` for patterns cannot change what `with flam(...)` means. The
/// error carries the evaluator's code and the innermost span it knows.
fn eval_with_item(item: &Expr, mod_key: &str, eval: &mut Evaluator) -> Result<Value, Diagnostic> {
    eval.eval_with_item(mod_key, item)
        .map_err(|msg| eval.error_diagnostic(DiagCode::E0359, mod_key, item.span, msg))
}

/// Adds one evaluated `with` item to `clause`. Anything that is not a modifier, a list of
/// modifiers or a record of vocal synthesis options is an error.
fn collect_modifier_value(val: Value, clause: &mut WithClause) -> Result<(), ModifierError> {
    match val {
        Value::Modifier(m) => {
            m.check()?;
            if let PerformModifier::Vibrato {
                rate_hz,
                depth_cents,
                delay_s,
            } = &m
            {
                clause.vocal_opts.vibrato_rate_hz = Some(*rate_hz as f32);
                clause.vocal_opts.vibrato_depth_cents = Some(*depth_cents as f32);
                clause.vocal_opts.vibrato_delay_s = Some(*delay_s as f32);
            }
            clause.modifiers.push(m);
        }
        Value::Record(rec) => {
            for (k, v) in rec.iter() {
                if !apply_vocal_synth_kv(&mut clause.vocal_opts, k, v) {
                    return Err(ModifierError::UnknownSynthOption { name: k.clone() });
                }
            }
        }
        Value::List(xs) => {
            for x in xs.iter() {
                collect_modifier_value(x.clone(), clause)?;
            }
        }
        other => {
            return Err(ModifierError::NotAModifier {
                found: value_kind(&other),
            });
        }
    }
    Ok(())
}

fn record_section_voice_mode(
    map: &mut BTreeMap<String, Vec<SectionVoiceMode>>,
    part_id: &str,
    entry: SectionVoiceMode,
) {
    let list = map.entry(part_id.to_owned()).or_default();
    if let Some(existing) = list
        .iter_mut()
        .find(|e| e.section_id == entry.section_id && e.span == entry.span)
    {
        existing.voice_mode = entry.voice_mode;
        existing.synth_opts.merge_from(&entry.synth_opts);
    } else {
        list.push(entry);
        // Sort wider enclosing spans before narrower sub-spans starting at the same tick
        // so `.rev().find(...)` resolves sub-span overrides first.
        list.sort_by_key(|e| (e.span.start.0, std::cmp::Reverse(e.span.end.0)));
    }
}

fn value_to_cents(v: &Value) -> Option<f32> {
    match v {
        Value::Num {
            value,
            dim: DimHint::Semitones,
        } => Some((value * 100.0) as f32),
        other => other.as_f64().map(|f| f as f32),
    }
}

pub(crate) fn apply_vocal_synth_kv(opts: &mut VocalSynthOptions, key: &str, v: &Value) -> bool {
    match key {
        "voice" | "voice_id" => {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                opts.voice = Some(s.to_owned());
            }
            true
        }
        "prompt_wav" | "prompt" => {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                opts.prompt_wav = Some(s.to_owned());
            }
            true
        }
        "prompt_text" => {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                opts.prompt_text = Some(s.to_owned());
            }
            true
        }
        "control_mode" | "control" => {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                opts.control_mode = Some(s.to_owned());
            }
            true
        }
        "cfg" => {
            if let Some(f) = v.as_f64()
                && f.is_finite()
            {
                opts.cfg = Some(f as f32);
            }
            true
        }
        "steps" => {
            if let Some(f) = v.as_f64()
                && f.is_finite()
                && f >= 1.0
            {
                opts.steps = Some(f.round() as u32);
            }
            true
        }
        "seed" => {
            if let Some(f) = v.as_f64()
                && f.is_finite()
                && f >= 0.0
            {
                opts.seed = Some(f.round() as u64);
            }
            true
        }
        "phrase_gap_s" | "phrase_gap" => {
            if let Some(f) = v.as_f64()
                && f.is_finite()
                && f >= 0.0
            {
                opts.phrase_gap_s = Some(f);
            }
            true
        }
        "scoop_cents" | "scoop" => {
            if let Some(c) = value_to_cents(v)
                && c.is_finite()
            {
                opts.scoop_cents = Some(c);
            }
            true
        }
        "fall_cents" | "fall" => {
            if let Some(c) = value_to_cents(v)
                && c.is_finite()
            {
                opts.fall_cents = Some(c);
            }
            true
        }
        "vibrato_rate_hz" | "vibrato_rate" => {
            if let Some(f) = v.as_f64()
                && f.is_finite()
                && f >= 0.0
            {
                opts.vibrato_rate_hz = Some(f as f32);
            }
            true
        }
        "vibrato_depth_cents" | "vibrato_depth" => {
            if let Some(c) = value_to_cents(v)
                && c.is_finite()
                && c >= 0.0
            {
                opts.vibrato_depth_cents = Some(c);
            }
            true
        }
        "vibrato_delay_s" | "vibrato_delay" => {
            if let Some(f) = v.as_f64()
                && f.is_finite()
                && f >= 0.0
            {
                opts.vibrato_delay_s = Some(f as f32);
            }
            true
        }
        "vibrato_delay_ms" => {
            if let Some(f) = v.as_f64()
                && f.is_finite()
                && f >= 0.0
            {
                opts.vibrato_delay_s = Some((f / 1000.0) as f32);
            }
            true
        }
        _ => false,
    }
}

fn part_kind_to_voice_mode(kind: &PartKind) -> VoiceMode {
    match kind {
        PartKind::Poly | PartKind::Drums => VoiceMode::Poly,
        PartKind::Mono => VoiceMode::Mono,
        PartKind::MonoLegato => VoiceMode::MonoLegato,
        PartKind::PolyLegato => VoiceMode::PolyLegato,
        PartKind::Vocal { voice, mode } => VoiceMode::Vocal {
            voice: voice.clone(),
            mode: *mode,
        },
    }
}

/// The tempo `spec` describes over `span`. A ramp is a straight line in beats
/// from its start tempo at the start of `span` to its end tempo at the end,
/// the same as the two-point `curve` it equals; curve points count from the
/// start of `span`.
fn tempo_spec_to_curve(
    spec: &TempoSpec,
    mod_key: &str,
    span: TickSpan,
    eval: &mut Evaluator,
    issues: &mut Option<&mut Vec<Diagnostic>>,
) -> TempoCurve {
    let section_start = span.start;
    match spec {
        TempoSpec::Constant(bpm) => TempoCurve::ConstantBpm(*bpm),
        TempoSpec::Ramp {
            start_bpm,
            end_bpm,
            curve,
        } => sample_tempo_ramp(*start_bpm, *end_bpm, *curve, span, span),
        TempoSpec::Curve(expr) => {
            // The value used when the expression cannot be read yet; the
            // final spine build reports the failure instead of using it.
            let unknown = TempoCurve::ConstantBpm(120.0);
            match spine_eval("tempo", mod_key, expr, eval, issues) {
                Some(Value::Curve(c)) => {
                    let smooth = !matches!(c.interp, CurveInterp::Step | CurveInterp::SmoothStep);
                    let pts = c
                        .points
                        .iter()
                        .map(|&(x, bpm)| {
                            let ticks = if c.x_dim == DimHint::Ticks {
                                x.round() as i64
                            } else {
                                (x * CANONICAL_PPQ as f64).round() as i64
                            };
                            (ScoreTick(section_start.0 + ticks), bpm, smooth)
                        })
                        .collect();
                    TempoCurve::PiecewisePoints(pts)
                }
                Some(Value::Num {
                    value,
                    dim: DimHint::Bpm | DimHint::None,
                }) if value.is_finite() && value > 0.0 => TempoCurve::ConstantBpm(value),
                Some(other) => {
                    let expected = "a tempo in bpm or a curve";
                    spine_type_issue("tempo", expected, &other, mod_key, expr.span, issues);
                    unknown
                }
                None => unknown,
            }
        }
    }
}

fn io_diag(path: &Path, message: String) -> Diagnostic {
    Diagnostic {
        code: DiagCode::E0300,
        severity: DiagnosticSeverity::Error,
        file: path.to_string_lossy().to_string(),
        span: ByteSpan { start: 0, end: 0 },
        message,
    }
}

#[cfg(test)]
mod vocal_wiring_tests {
    use super::*;
    use muz_types::AudioEdge;

    #[test]
    fn per_section_vocal_voice_modes_do_not_collapse() {
        let src = r#"piece multi_voice_test
meter 4/4
tempo 120bpm
key C major
form verse:1 chorus:1
harmony verse = | Cmaj7 |
harmony chorus = | G7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:h d5:h | }
  lyrics "hold on"
  with vibrato(rate = 4.9Hz, depth = 22c, delay = 250ms)
}

part lead_vox in chorus : Vocal(voice = "tenor_bright", mode = Melody) {
  score { | g5:h a5:h | }
  lyrics "fly high"
  with vibrato(rate = 6.0Hz, depth = 40c, delay = 140ms)
}

track vocal = lead_vox -> vocal.synth(
  prompt_wav = "prompts/custom.wav",
  control_mode = "melody",
  cfg = 4.2,
  steps = 50,
  seed = 77,
  scoop_cents = -45c,
  fall_cents = -30c
) -> master
"#;
        let ws = compile_source_str("multi_voice_test.mz", src).expect("should compile");
        assert_eq!(
            ws.distinct_vocal_voices("lead_vox"),
            vec!["alto_warm".to_owned(), "tenor_bright".to_owned()]
        );

        let verse_span = ws.topology.spine.sections[0].span;
        let chorus_span = ws.topology.spine.sections[1].span;
        let verse_vm = ws
            .section_voice_mode_at("lead_vox", verse_span.start)
            .unwrap();
        let chorus_vm = ws
            .section_voice_mode_at("lead_vox", chorus_span.start)
            .unwrap();
        assert_eq!(
            verse_vm.voice_mode,
            VoiceMode::Vocal {
                voice: "alto_warm".to_owned(),
                mode: muz_types::VocalMode::Melody,
            }
        );
        assert_eq!(
            chorus_vm.voice_mode,
            VoiceMode::Vocal {
                voice: "tenor_bright".to_owned(),
                mode: muz_types::VocalMode::Melody,
            }
        );
        assert!((verse_vm.synth_opts.vibrato_rate_hz.unwrap() - 4.9).abs() < 1e-4);
        assert!((verse_vm.synth_opts.vibrato_depth_cents.unwrap() - 22.0).abs() < 1e-4);
        assert!((chorus_vm.synth_opts.vibrato_rate_hz.unwrap() - 6.0).abs() < 1e-4);
        assert!((chorus_vm.synth_opts.vibrato_depth_cents.unwrap() - 40.0).abs() < 1e-4);

        let inst_node = ws.topology.tracks[0].instrument_node.unwrap();
        let dev_opts = ws
            .device_vocal_opts
            .get(&inst_node)
            .expect("device vocal opts");
        assert_eq!(dev_opts.prompt_wav.as_deref(), Some("prompts/custom.wav"));
        assert_eq!(dev_opts.control_mode.as_deref(), Some("melody"));
        assert!((dev_opts.cfg.unwrap() - 4.2).abs() < 1e-4);
        assert_eq!(dev_opts.steps, Some(50));
        assert_eq!(dev_opts.seed, Some(77));
        assert!((dev_opts.scoop_cents.unwrap() + 45.0).abs() < 1e-3);
        assert!((dev_opts.fall_cents.unwrap() + 30.0).abs() < 1e-3);
    }

    #[test]
    fn vocal_synth_accepts_synth_opts_record_and_with_clause() {
        let src = r#"piece synth_opts_test
meter 4/4
tempo 120bpm
key C major
form verse:1
harmony verse = | Cmaj7 |

let my_opts = {
  prompt_wav: "prompts/record.wav",
  prompt_text: "ah oh",
  control_mode: "melody",
  cfg: 3.8,
  steps: 44,
  seed: 123,
  phrase_gap_s: 0.7
}

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:w | }
  lyrics "home"
  with { seed: 456, control_mode: "score" }
}

track vocal = lead_vox -> vocal.synth(my_opts) -> master
"#;
        let ws = compile_source_str("synth_opts_test.mz", src).expect("should compile");
        let inst_node = ws.topology.tracks[0].instrument_node.unwrap();
        let dev_opts = ws
            .device_vocal_opts
            .get(&inst_node)
            .expect("device vocal opts");
        assert_eq!(dev_opts.prompt_wav.as_deref(), Some("prompts/record.wav"));
        assert_eq!(dev_opts.prompt_text.as_deref(), Some("ah oh"));
        assert_eq!(dev_opts.control_mode.as_deref(), Some("melody"));
        assert!((dev_opts.cfg.unwrap() - 3.8).abs() < 1e-4);
        assert_eq!(dev_opts.steps, Some(44));
        assert_eq!(dev_opts.seed, Some(123));
        assert!((dev_opts.phrase_gap_s.unwrap() - 0.7).abs() < 1e-6);

        let sec_vm = ws
            .section_voice_mode_at("lead_vox", ScoreTick::ZERO)
            .unwrap();
        assert_eq!(sec_vm.synth_opts.seed, Some(456));
        assert_eq!(sec_vm.synth_opts.control_mode.as_deref(), Some("score"));
    }

    #[test]
    fn sub_span_override_inherits_enclosing_section_synth_opts() {
        let src = r#"piece override_opts_test
meter 4/4
tempo 120bpm
key C major
form verse:4
harmony verse = | Cmaj7 | Fmaj7 | G7 | Cmaj7 |

part lead_vox in verse : Vocal(voice = "alto_warm", mode = Melody) {
  score { | c5:w | d5:w | e5:w | c5:w | }
  lyrics "one two three four"
  with vibrato(rate = 5.2Hz, depth = 28c, delay = 200ms)
  with { cfg: 3.9, steps: 45, control_mode: "melody", seed: 11 }
}

override verse / lead_vox [bars 1..2] {
  score { | c5:w | }
  lyrics "first"
  with { seed: 77 }
}

override verse / lead_vox [bars 2..3] {
  score { | d5:w | }
  lyrics "second"
  with { seed: 99, control_mode: "score" }
}

track vocal = lead_vox -> vocal.synth() -> master
"#;
        let ws = compile_source_str("override_opts_test.mz", src).expect("should compile");
        let bar = ws.topology.spine.sections[0].meter.bar_ticks().0;

        // Bar 1 (bars 1..2 override starting at the exact same tick as verse)
        let bar1 = ws.section_voice_mode_at("lead_vox", ScoreTick(0)).unwrap();
        assert_eq!(
            bar1.voice_mode,
            VoiceMode::Vocal {
                voice: "alto_warm".to_owned(),
                mode: muz_types::VocalMode::Melody,
            }
        );
        assert_eq!(bar1.synth_opts.seed, Some(77));
        assert!((bar1.synth_opts.cfg.unwrap() - 3.9).abs() < 1e-4);
        assert_eq!(bar1.synth_opts.steps, Some(45));
        assert_eq!(bar1.synth_opts.control_mode.as_deref(), Some("melody"));
        assert!((bar1.synth_opts.vibrato_rate_hz.unwrap() - 5.2).abs() < 1e-4);
        assert!((bar1.synth_opts.vibrato_depth_cents.unwrap() - 28.0).abs() < 1e-4);

        // Bar 2 (bars 2..3 override)
        let bar2 = ws
            .section_voice_mode_at("lead_vox", ScoreTick(bar))
            .unwrap();
        assert_eq!(bar2.voice_mode, bar1.voice_mode);
        assert_eq!(bar2.synth_opts.seed, Some(99));
        assert_eq!(bar2.synth_opts.control_mode.as_deref(), Some("score"));
        assert!((bar2.synth_opts.cfg.unwrap() - 3.9).abs() < 1e-4);
        assert_eq!(bar2.synth_opts.steps, Some(45));
        assert!((bar2.synth_opts.vibrato_rate_hz.unwrap() - 5.2).abs() < 1e-4);
        assert!((bar2.synth_opts.vibrato_depth_cents.unwrap() - 28.0).abs() < 1e-4);

        // Bar 3 (un-overridden enclosing section keeps original seed/control_mode)
        let bar3 = ws
            .section_voice_mode_at("lead_vox", ScoreTick(2 * bar))
            .unwrap();
        assert_eq!(bar3.synth_opts.seed, Some(11));
        assert_eq!(bar3.synth_opts.control_mode.as_deref(), Some("melody"));
        assert!((bar3.synth_opts.vibrato_rate_hz.unwrap() - 5.2).abs() < 1e-4);
    }

    #[test]
    fn let_bound_vocal_synth_preserves_options() {
        let src = r#"piece let_vocal_test
meter 4/4
tempo 120bpm
key C major
form verse:1
harmony verse = | Cmaj7 |

let vox_dev = vocal.synth(
  voice = "alto_warm",
  prompt_wav = "prompts/let.wav",
  prompt_text = "hold on",
  control_mode = "melody",
  cfg = 4.0,
  steps = 48,
  seed = 88,
  phrase_gap_s = 0.65,
  scoop_cents = -35c,
  fall_cents = -20c
)

let vox_tweaked = vox_dev.with(seed = 99)

part lead_vox in verse : Vocal(mode = Melody) {
  score { | c5:w | }
  lyrics "home"
}

part bg_vox in verse : Vocal(mode = Melody) {
  score { | e5:w | }
  lyrics "home"
}

track lead = lead_vox -> vox_dev -> master
track bg = bg_vox -> vox_tweaked -> master
"#;
        let ws = compile_source_str("let_vocal_test.mz", src).expect("should compile");
        let lead_node = ws.topology.tracks[0].instrument_node.unwrap();
        let lead_opts = ws
            .device_vocal_opts
            .get(&lead_node)
            .expect("lead device vocal opts");
        assert_eq!(lead_opts.voice.as_deref(), Some("alto_warm"));
        assert_eq!(lead_opts.prompt_wav.as_deref(), Some("prompts/let.wav"));
        assert_eq!(lead_opts.prompt_text.as_deref(), Some("hold on"));
        assert_eq!(lead_opts.control_mode.as_deref(), Some("melody"));
        assert!((lead_opts.cfg.unwrap() - 4.0).abs() < 1e-4);
        assert_eq!(lead_opts.steps, Some(48));
        assert_eq!(lead_opts.seed, Some(88));
        assert!((lead_opts.phrase_gap_s.unwrap() - 0.65).abs() < 1e-6);
        assert!((lead_opts.scoop_cents.unwrap() + 35.0).abs() < 1e-3);
        assert!((lead_opts.fall_cents.unwrap() + 20.0).abs() < 1e-3);

        let bg_node = ws.topology.tracks[1].instrument_node.unwrap();
        let bg_opts = ws
            .device_vocal_opts
            .get(&bg_node)
            .expect("bg device vocal opts");
        assert_eq!(bg_opts.seed, Some(99));
        assert!((bg_opts.cfg.unwrap() - 4.0).abs() < 1e-4);
        assert_eq!(bg_opts.prompt_wav.as_deref(), Some("prompts/let.wav"));
    }

    #[test]
    fn module_qualified_sidechain_keys_and_same_name_part_track() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("spine.mz"),
            r#"piece sc_mod_test
meter 4/4
tempo 120bpm
key C major
form verse:1
harmony verse = | Cmaj7 |
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("drums.mz"),
            r#"part kick in verse {
  score { | c2:q r:q c2:q r:q | }
}

part drum_kit in verse {
  drums {
    | kick: x . . . x . . . |
  }
}

bus drum_bus = [fx.gain(gain_db = 0dB)] -> master
track kick = kick -> synth.studio() -> drum_bus
track drums = drum_kit -> kit({ kick: synth.studio() }) -> drum_bus
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("piece.mz"),
            r#"use "std/mix.mz" as mix
use "./drums.mz" as d

part bass in verse {
  score { | c2:w | }
}

part pad in verse {
  score { | c4:w | }
}

track bass = bass -> synth.studio()
  -> mix.duck(key = d.kick)
  -> mix.dyn_eq(freq = 90Hz, key = d.drums.kick)
  -> master

track pad = pad -> synth.studio()
  -> mix.duck(key = d.kick @ -6dB)
  -> mix.duck(key = d.drum_bus)
  -> mix.duck(key = kick)
  -> master
"#,
        )
        .unwrap();

        let ws = compile_target(&dir.path().join("piece.mz")).expect("should compile");
        let sc_edges: Vec<&AudioEdge> = ws
            .topology
            .edges
            .iter()
            .filter(|e| e.is_sidechain)
            .collect();
        assert_eq!(
            sc_edges.len(),
            5,
            "expected 5 sidechain edges (d.kick, d.drums.kick, d.kick @ -6dB, d.drum_bus, bare kick), got {sc_edges:?}"
        );
        assert!(
            sc_edges.iter().any(|e| (e.gain_db - (-6.0)).abs() < 1e-4),
            "expected -6 dB sidechain edge from `d.kick @ -6dB`"
        );

        // Nonexistent module member must still fail with E0302.
        std::fs::write(
            dir.path().join("bad.mz"),
            r#"use "std/mix.mz" as mix
use "./drums.mz" as d

part bass in verse {
  score { | c2:w | }
}

track bass = bass -> synth.studio() -> mix.duck(key = d.nonexistent) -> master
"#,
        )
        .unwrap();
        let err = compile_target(&dir.path().join("bad.mz"))
            .expect_err("d.nonexistent should fail with E0302");
        assert!(
            err.iter()
                .any(|d| d.code == DiagCode::E0302 && d.message.contains("nonexistent")),
            "expected E0302 mentioning `nonexistent`, got {err:?}"
        );
    }
}
