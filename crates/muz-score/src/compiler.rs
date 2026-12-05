//! Spine-first workspace loader and Layer `S` (`FormSpine`, `PartScore`, `SessionTopology`) compiler
//! backed by the pure functional `.mz` evaluator and qualified module loader.

use crate::binding::{
    BindIssue, Binding, DeclKind, DepGraph, FreeVars, ModuleInput, Needs, NodeKey, PartRole,
    Scopes, UseEdge, nearest, value_kind,
};
use crate::check_rules::{CheckError, CheckTargets, evaluate_assertion, lower_check_rules_decl};
use crate::eval::{
    ClosureBody, CurveInterp, DEEP_EVAL_STACK_BYTES, DeviceVal, DimHint, Evaluator,
    KitPadSourceVal, KitPadVal, ModifierSource, PatchSource, PatternNote, PatternVal, Relayout,
    Value, record_to_sample_zone, resolve_param_idx,
};
use crate::lyrics::{LyricMismatch, align_lyrics, foreign_lyric_words};
use crate::memo::{BodyMemo, BodySite, CompileMemo, PatchMemo};
use crate::perf_meta::{CheckAssertionResult, ModifierError, PartPerformanceData, PerformModifier};
use crate::score_lower::{
    self, BarGrid, BarLines, Placed, Placement, ScoreFrame, ScoreIssue, ScoreIssueKind,
};
use crate::{PartScore, PitchSpec, ScoreEvent, ToneAtom};
use muz_sema::{
    CompiledPatch, DimType, ModuleAnalysis, PatchExternData, PatchTableValue, builtin_device_specs,
};
use muz_syntax::*;
use muz_types::{
    AudioEdge, AutomationSegment, Bar, BusBinding, ByteSpan, CANONICAL_PPQ, ChordSpec, DefId,
    DeviceCategory, DeviceInstanceSpec, DeviceSpec, Diagnostic, DiagnosticSeverity, FormSpine,
    GateDecl as TypeGateDecl, KeySignature, LocalTonalScope, Meter, NodeId, PICKUP_SECTION,
    PICKUP_SECTION_ID, ParamIdx, ScoreTick, Seconds, SectionSpine, SendRoute, SessionTopology,
    SourceLocation, StrumDirection, TempoCurve, TickSpan, TrackBinding, VoiceMode,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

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

/// [`compile_target`] reading and filling `memo` (see [`crate::CompileSession`]).
pub(crate) fn compile_target_with(
    path: &Path,
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let mut diagnostics = Vec::new();
    let canonical_target = path.to_path_buf();

    let (root_dir, seed_files): (PathBuf, Vec<PathBuf>) = if path.is_dir() {
        let mut files = Vec::new();
        let spine = path.join("spine.mz");
        let piece = path.join("piece.mz");
        if spine.is_file() {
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
        if file_name != "spine.mz" {
            let spine = parent.join("spine.mz");
            if spine.is_file() {
                files.push(spine);
            }
        }
        files.push(path.to_path_buf());
        (parent, files)
    };

    let mut loaded_files = Vec::new();
    let mut sources = BTreeMap::new();
    let mut import_map: BTreeMap<(PathBuf, String), PathBuf> = BTreeMap::new();
    let mut visited = BTreeSet::new();
    let mut import_stack = Vec::new();

    for seed in seed_files {
        load_file_recursive(
            &seed,
            &root_dir,
            &mut visited,
            &mut import_stack,
            &mut loaded_files,
            &mut sources,
            &mut import_map,
            &mut diagnostics,
        );
    }

    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }

    compile_loaded_sources_with_imports(
        root_dir,
        canonical_target,
        loaded_files,
        sources,
        import_map,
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
    path: &Path,
    root_dir: &Path,
    visited: &mut BTreeSet<PathBuf>,
    import_stack: &mut Vec<PathBuf>,
    loaded_files: &mut Vec<PathBuf>,
    sources: &mut BTreeMap<PathBuf, String>,
    import_map: &mut BTreeMap<(PathBuf, String), PathBuf>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let norm = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(norm.clone()) {
        return;
    }
    let src = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            diagnostics.push(io_diag(path, format!("failed to read source file: {e}")));
            return;
        }
    };
    let parsed = parse(&path.to_string_lossy(), &src);
    let importer_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(root_dir);
    let file = path.to_string_lossy().to_string();

    import_stack.push(norm);
    for item in &parsed.file.items {
        if let Item::Use(u) = item {
            let Some(found) = resolve_import(&u.path, importer_dir, root_dir) else {
                diagnostics.push(
                    BindIssue::ModuleNotLoaded {
                        import: u.path.clone(),
                    }
                    .diagnostic(&file, u.span),
                );
                continue;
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
            import_map.insert((path.to_path_buf(), u.path.clone()), resolved.clone());
            load_file_recursive(
                &resolved,
                root_dir,
                visited,
                import_stack,
                loaded_files,
                sources,
                import_map,
                diagnostics,
            );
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

fn resolve_import(rel: &str, importer_dir: &Path, root_dir: &Path) -> Option<ResolvedImport> {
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
    resolve_import_with_env(
        rel,
        importer_dir,
        root_dir,
        mz_std_dir.as_deref(),
        current_exe.as_deref(),
        cwd.as_deref(),
        xdg_data_root.as_deref(),
    )
}

fn resolve_import_path(rel: &str, importer_dir: &Path, root_dir: &Path) -> Option<PathBuf> {
    resolve_import(rel, importer_dir, root_dir).map(|r| r.path)
}

#[cfg(test)]
pub(crate) fn resolve_import_path_with_env(
    rel: &str,
    importer_dir: &Path,
    root_dir: &Path,
    mz_std_dir: Option<&Path>,
    current_exe: Option<&Path>,
    cwd: Option<&Path>,
    xdg_data_root: Option<&Path>,
) -> Option<PathBuf> {
    resolve_import_with_env(
        rel,
        importer_dir,
        root_dir,
        mz_std_dir,
        current_exe,
        cwd,
        xdg_data_root,
    )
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
    mz_std_dir: Option<&Path>,
    current_exe: Option<&Path>,
    cwd: Option<&Path>,
    xdg_data_root: Option<&Path>,
) -> Option<ResolvedImport> {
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
        // path is reported instead of replacing it.
        if let Some(path) = probe_std_dir().or_else(probe_exe).or_else(probe_xdg) {
            let same =
                |a: &Path, b: &Path| std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok();
            let shadowed_by = probe_project().filter(|local| !same(local, &path));
            return Some(ResolvedImport { path, shadowed_by });
        }
        return probe_project()
            .or_else(probe_root_ancestors)
            .or_else(probe_cwd)
            .map(plain);
    }

    probe_project()
        .or_else(probe_root_ancestors)
        .or_else(probe_std_dir)
        .or_else(probe_exe)
        .or_else(probe_cwd)
        .or_else(probe_xdg)
        .map(plain)
}

pub(crate) fn compile_loaded_sources(
    root_dir: PathBuf,
    target_path: PathBuf,
    loaded_files: Vec<PathBuf>,
    sources: BTreeMap<PathBuf, String>,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_loaded_sources_with(
        root_dir,
        target_path,
        loaded_files,
        sources,
        &mut CompileMemo::default(),
    )
}

/// [`compile_loaded_sources`] reading and filling `memo`.
pub(crate) fn compile_loaded_sources_with(
    root_dir: PathBuf,
    target_path: PathBuf,
    loaded_files: Vec<PathBuf>,
    sources: BTreeMap<PathBuf, String>,
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    compile_loaded_sources_with_imports(
        root_dir,
        target_path,
        loaded_files,
        sources,
        BTreeMap::new(),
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
    memo: &mut CompileMemo,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let mut pass = |main_bars: Option<u32>| {
        compile_pass(
            &root_dir,
            &target_path,
            &loaded_files,
            &sources,
            &import_map,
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

/// The value a module alias evaluates to: the module's own declarations and
/// its track and bus names.
fn module_alias_value(eval: &Evaluator, scopes: &Scopes, target: &str) -> Value {
    let mut out = BTreeMap::new();
    if let (Some(scope), Some(env)) = (scopes.modules.get(target), eval.modules.get(target)) {
        let names = scope.exports().map(|(n, _)| n).chain(scope.routing.iter());
        for name in names {
            if let Some(v) = env.get(name) {
                out.insert(name.clone(), v.clone());
            }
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
fn bar_window(bars: &[Bar], start_bar: u32, end_bar: u32) -> Option<TickSpan> {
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

/// Exposes a part as a first-class pattern value to every module of the piece.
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
                push_unique(diagnostics, error.to_diagnostic("E0303", mod_key, span));
            }
            ScoreIssueKind::Bind(issue) => report(issue, mod_key, span, diagnostics, eval),
        }
    }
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
    open_end: bool,
    spine: &FormSpine,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
    bodies: &mut BodyMemo,
) {
    let vm = part_kind_to_voice_mode(&p.kind);
    let level = section_level(p.section.as_ref());
    // A more specific declaration of the same part owns its section occurrences.
    let outranked = |tick: ScoreTick| {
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
                let mut places: Vec<(TickSpan, String, String)> = Vec::new();
                if p.section.is_some() {
                    for sec in secs {
                        if !levels.get(&sec.id).is_some_and(|l| *l > level) {
                            places.push((
                                sec.span,
                                format!("section `{}`", sec.id),
                                format!("decl {ordinal} in {}", sec.id),
                            ));
                        }
                    }
                } else if let (Some(first), Some(last)) =
                    (spine.sections.first(), spine.sections.last())
                {
                    let end = if open_end { OPEN_END } else { last.span.end };
                    places.push((
                        TickSpan {
                            start: first.span.start,
                            end,
                        },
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
                for (span, place, scope) in places {
                    // A notation value takes the meters of the bars it is placed in.
                    let written_bars = pat.notation.bars().map(<[_]>::len);
                    let relaid = match eval.relayout_at(&pat, spine, &p.name.name, span.start) {
                        Relayout::Relaid(relaid) => Some(relaid),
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
                        ..
                    } = placed;
                    let events: Vec<ScoreEvent> = events
                        .into_iter()
                        .filter(|ev| {
                            let ScoreEvent::Voicing { at, .. } = ev;
                            !outranked(*at)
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
                    entry.events.extend(events);
                    perf_entry.tone_meta.extend(metas);
                    perf_entry.gestures.extend(gestures.iter().cloned());
                    ringing.extend(rings);
                    let filled = (span.start.0 + written).min(span.end.0);
                    state.written_end = state.written_end.max(ScoreTick(span.start.0 + written));
                    let chunk = PatternVal {
                        notes: notes
                            .into_iter()
                            .filter(|n| !outranked(ScoreTick(n.at_ticks)))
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
                diagnostics.push(eval.error_diagnostic("E0303", mod_key, pat_expr.span, msg));
            }
        }
        return;
    }

    // Spans this declaration is lowered into, with the sections each covers.
    let mut chunks: Vec<(TickSpan, Vec<&SectionSpine>, String, String)> = Vec::new();
    if p.section.is_none() {
        // A block without `in` runs through the whole form.
        if let (Some(first), Some(last)) = (spine.sections.first(), spine.sections.last()) {
            let span = TickSpan {
                start: first.span.start,
                end: last.span.end,
            };
            chunks.push((
                span,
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
            chunks.push((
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
    for (span, covered, place, scope) in chunks {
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
        };
        let lowered = bodies.lower(site, eval, diagnostics, &mut written, |eval, diags, w| {
            lower_part_body(
                &p.name.name,
                &p.body,
                lyrics.as_ref(),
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
                !outranked(*at)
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
        entry.events.extend(events);
        entry.syllables.extend(
            lowered
                .syllables
                .into_iter()
                .filter(|s| !outranked(s.span.start)),
        );
        perf_entry.tone_meta.extend(lowered.perf.tone_meta);
        perf_entry.gestures.extend(lowered.perf.gestures);
        ringing.extend(lowered.ringing);
        let mut pat_chunk = lowered.pattern.into_pattern();
        pat_chunk
            .notes
            .retain(|n| !outranked(ScoreTick(n.at_ticks)));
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
    };
    let lowered = bodies.lower(site, eval, diagnostics, &mut written, |eval, diags, w| {
        lower_part_body(
            &ov.part.name,
            &ov.body,
            lyrics.as_ref(),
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

fn compile_pass(
    root_dir: &Path,
    target_path: &Path,
    loaded_files: &[PathBuf],
    sources: &BTreeMap<PathBuf, String>,
    import_map: &BTreeMap<(PathBuf, String), PathBuf>,
    main_bars: Option<u32>,
    memo: &mut CompileMemo,
) -> Result<PassOutcome, Vec<Diagnostic>> {
    let CompileMemo {
        query_db,
        patches: patch_memo,
        bodies: body_memo,
    } = memo;
    let mut diagnostics = Vec::new();
    let mut analyses: Vec<(PathBuf, &ModuleAnalysis)> = Vec::with_capacity(loaded_files.len());
    let mut patches: BTreeMap<String, CompiledPatch> = BTreeMap::new();
    let mut assets: BTreeMap<String, String> = BTreeMap::new();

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

    for (path, analysis) in &analyses {
        let mod_key = path.to_string_lossy().to_string();
        let mut once = |item: String, span: ByteSpan, diags: &mut Vec<Diagnostic>| {
            spine_items.declare(item, &mod_key, span, root_dir, diags)
        };
        for item in &analysis.ast.items {
            if item_is_pub(item) {
                diagnostics.push(BindIssue::PubRemoved.diagnostic(&mod_key, item.span()));
            }
            match item {
                Item::Piece(p) => piece_name = p.name.name.clone(),
                Item::Pickup(p) => {
                    if once("`pickup`".into(), p.span, &mut diagnostics) {
                        pickup_decl = Some((mod_key.clone(), p.clone()));
                    }
                }
                Item::Tail(t) => {
                    if once("`tail`".into(), t.span, &mut diagnostics) {
                        tail_decl = Some((mod_key.clone(), t.clone()));
                    }
                }
                Item::Meter(m) => {
                    if once("`meter`".into(), m.span, &mut diagnostics) {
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
                        once(item, o.span, &mut diagnostics);
                    }
                }
                Item::Tempo(t) => {
                    if once("`tempo`".into(), t.span, &mut diagnostics) {
                        tempo_decl = Some((mod_key.clone(), t.clone()));
                    }
                    for o in &t.overrides {
                        let item = format!("the tempo of `{}`", o.section.display_key());
                        once(item, o.span, &mut diagnostics);
                    }
                }
                Item::Key(k) => {
                    if once("`key`".into(), k.span, &mut diagnostics) {
                        key_decl = Some((mod_key.clone(), k.clone()));
                    }
                    for o in &k.overrides {
                        let item = format!("the key of `{}`", o.section.display_key());
                        once(item, o.span, &mut diagnostics);
                    }
                }
                Item::Form(f) => {
                    if once("`form`".into(), f.span, &mut diagnostics) {
                        form_decl = Some((mod_key.clone(), f.clone()));
                    }
                }
                Item::Harmony(h) => {
                    let item = format!("the `harmony` of `{}`", h.section.display_key());
                    if once(item, h.span, &mut diagnostics) {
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

    // Resolve every `use` to a loaded module, tell project modules from
    // library ones, and work out what each name means in each module.
    let module_keys: Vec<String> = analyses
        .iter()
        .map(|(p, _)| p.to_string_lossy().to_string())
        .collect();
    let mut canonical_to_key: BTreeMap<PathBuf, String> = BTreeMap::new();
    for ((path, _), key) in analyses.iter().zip(&module_keys) {
        let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        canonical_to_key.insert(canon, key.clone());
    }
    let key_index: BTreeMap<&str, usize> = module_keys
        .iter()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i))
        .collect();
    let mut module_uses: Vec<Vec<(UseEdge, bool)>> = Vec::with_capacity(analyses.len());
    for (i, (path, analysis)) in analyses.iter().enumerate() {
        let mod_key = &module_keys[i];
        let importer_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(root_dir);
        let mut edges = Vec::new();
        for item in &analysis.ast.items {
            let Item::Use(u) = item else { continue };
            let target = import_map
                .get(&(path.clone(), u.path.clone()))
                .cloned()
                .or_else(|| resolve_import_path(&u.path, importer_dir, root_dir))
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
                )),
                Some(ti) => {
                    let name = |k: &str| display_in_root(Path::new(k), root_dir);
                    let chain = vec![name(mod_key), name(&module_keys[ti]), name(mod_key)];
                    diagnostics.push(BindIssue::ImportCycle { chain }.diagnostic(mod_key, u.span));
                }
                None => diagnostics.push(
                    BindIssue::ModuleNotLoaded {
                        import: u.path.clone(),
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
        for (edge, library_path) in &module_uses[i] {
            if from_library || *library_path {
                library.insert(edge.target.clone());
            }
        }
    }
    let spine_path = root_dir.join("spine.mz");
    let spine_index = analyses.iter().position(|(p, _)| *p == spine_path);
    let mut spine_deps: BTreeSet<usize> = BTreeSet::new();
    let mut stack: Vec<usize> = spine_index.into_iter().collect();
    while let Some(i) = stack.pop() {
        for (edge, _) in &module_uses[i] {
            if let Some(&ti) = key_index.get(edge.target.as_str())
                && spine_deps.insert(ti)
            {
                stack.push(ti);
            }
        }
    }
    // Only part of the project is loaded when one file is compiled beside its
    // `spine.mz`; a sibling file may declare what this one refers to.
    let partial_project =
        spine_index.is_some() && !target_path.is_dir() && target_path != spine_path;
    let module_inputs: Vec<ModuleInput<'_>> = analyses
        .iter()
        .enumerate()
        .map(|(i, (_, analysis))| {
            let is_project = !library.contains(&module_keys[i]);
            let sees_spine =
                spine_index.is_some_and(|si| is_project && si < i && !spine_deps.contains(&i));
            ModuleInput {
                key: module_keys[i].clone(),
                items: &analysis.ast.items,
                uses: module_uses[i].iter().map(|(e, _)| e.clone()).collect(),
                is_project,
                implicit_spine: spine_index
                    .filter(|_| sees_spine)
                    .map(|si| module_keys[si].clone()),
            }
        })
        .collect();
    let scopes = Scopes::build(&module_inputs, &mut diagnostics);
    // Parts read as values anywhere: by other parts, `let`s, checks or routing.
    let mut parts_read: BTreeSet<String> = BTreeSet::new();
    for input in &module_inputs {
        for item in input.items {
            let mut free = FreeVars::default();
            free.item(item);
            scopes.check_uses(&input.key, &free, &mut diagnostics);
            parts_read.extend(
                free.names
                    .keys()
                    .filter(|n| scopes.reads_part(&input.key, n))
                    .cloned(),
            );
        }
    }
    let dep_graph = DepGraph::build(&scopes, &module_inputs);

    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }

    // Phase 1: Evaluate all loaded modules in dependency order with qualified import namespaces!
    let mut eval = Evaluator::new(root_dir.to_path_buf());
    // `compile_loaded_sources_with_imports` runs this on a deep-stack thread.
    eval.use_deep_stack();
    // Track, bus and part ids of every loaded file are routing names from the
    // start, so forward and cross-file references resolve.
    for (_, analysis) in &analyses {
        eval.declare_routing_symbols(&analysis.ast);
    }
    if let Some((_, ref md)) = meter_decl {
        eval.default_meter = md.default;
    }
    // Pre-seed `eval.spine` from literal spine declarations so `section()`, `sections()`,
    // `at()`, `harmony()`, and beat-synced FX work even in `let` bindings!
    eval.spine = Some(build_form_spine(
        pickup_decl.as_ref(),
        tail_decl.as_ref(),
        meter_decl.as_ref(),
        tempo_decl.as_ref(),
        key_decl.as_ref(),
        form_decl.as_ref(),
        &harmonies,
        &part_decls,
        main_bars,
        &mut eval,
        None,
    ));
    let mut declared_meters: Vec<Meter> = Vec::new();
    for m in eval
        .spine
        .iter()
        .flat_map(|spine| &spine.sections)
        .flat_map(|s| std::iter::once(s.meter).chain(s.meter_changes.iter().map(|&(_, m)| m)))
        .chain(part_decls.iter().filter_map(|(_, p)| p.body.local_meter))
        .chain([eval.default_meter])
    {
        if !declared_meters.contains(&m) {
            declared_meters.push(m);
        }
    }
    eval.declared_bar_ticks = declared_meters.iter().map(|m| m.bar_ticks().0).collect();
    eval.declared_meters = declared_meters;
    // `let` bindings that read a part wait until that part is lowered.
    let mut deferred_lets: Vec<(NodeKey, LetDecl, Needs)> = Vec::new();
    // `let` bindings without a value: their own error or that of one they read.
    let mut failed_lets: BTreeSet<NodeKey> = BTreeSet::new();

    for (path, analysis) in &analyses {
        let mod_key = path.to_string_lossy().to_string();
        eval.current_module = mod_key.clone();

        // Bind `use` imports and what the spine shares first
        bind_imports(&mut eval, &scopes, &mod_key, None);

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
                    diagnostics.push(eval.error_diagnostic("E0302", &mod_key, ld.span, msg));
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
                        &mut diagnostics,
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
                        &mut patches,
                        &mut diagnostics,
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
                    eval.spine = Some(build_form_spine(
                        pickup_decl.as_ref(),
                        tail_decl.as_ref(),
                        meter_decl.as_ref(),
                        tempo_decl.as_ref(),
                        key_decl.as_ref(),
                        form_decl.as_ref(),
                        &harmonies,
                        &part_decls,
                        main_bars,
                        &mut eval,
                        None,
                    ));
                }
                _ => {}
            }
        }
        // Bindings that read a later `let` of this module.
        while !waiting.is_empty() {
            let before = waiting.len();
            waiting.retain(|ld| {
                !eval_let(
                    ld,
                    &mut eval,
                    &mut evaluated,
                    &mut failed_lets,
                    &mut diagnostics,
                )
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
                &mut patches,
                &mut diagnostics,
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

    // A failed `let` holds back only what reads it: every independent part,
    // track and check is still evaluated, so all errors show in one run. The
    // spine holds everything, so a spine that reads a failed `let` stops here.
    let blocked =
        |mod_key: &str, item: Item, failed: &BTreeSet<NodeKey>, missing: &BTreeSet<String>| {
            let mut free = FreeVars::default();
            free.item(&item);
            dep_graph.blocked(&scopes, mod_key, &free, failed, missing)
        };
    let spine_decls = (pickup_decl
        .iter()
        .map(|(m, d)| (m, Item::Pickup(d.clone()))))
    .chain(tail_decl.iter().map(|(m, d)| (m, Item::Tail(d.clone()))))
    .chain(meter_decl.iter().map(|(m, d)| (m, Item::Meter(d.clone()))))
    .chain(tempo_decl.iter().map(|(m, d)| (m, Item::Tempo(d.clone()))))
    .chain(harmonies.iter().map(|(m, d)| (m, Item::Harmony(d.clone()))));
    if !failed_lets.is_empty()
        && spine_decls
            .into_iter()
            .any(|(m, item)| blocked(m, item, &failed_lets, &BTreeSet::new()))
    {
        return Err(diagnostics);
    }

    // Phase 3: Finalize `FormSpine` now that all module `let`/`fn` declarations are bound
    let errors_before_spine = diagnostics.len();
    let mut spine = build_form_spine(
        pickup_decl.as_ref(),
        tail_decl.as_ref(),
        meter_decl.as_ref(),
        tempo_decl.as_ref(),
        key_decl.as_ref(),
        form_decl.as_ref(),
        &harmonies,
        &part_decls,
        main_bars,
        &mut eval,
        Some(&mut diagnostics),
    );
    eval.spine = Some(spine.clone());
    // Everything is placed in the spine: without one nothing else can be checked.
    if diagnostics.len() > errors_before_spine {
        return Err(diagnostics);
    }
    // A piece without `form` is first lowered open-ended to measure it.
    let open_end = form_decl.is_none() && main_bars.is_none();

    // Phase 4: Resolve where each part declaration goes and register part-local
    // polymetric / polychordal overrides
    let mut part_voice_modes: BTreeMap<String, VoiceMode> = BTreeMap::new();
    let mut part_order: Vec<String> = Vec::new();
    let mut decl_sections: Vec<Vec<SectionSpine>> = Vec::with_capacity(part_decls.len());
    let mut part_levels: BTreeMap<String, BTreeMap<String, u8>> = BTreeMap::new();
    let mut first_kind: BTreeMap<String, PartKind> = BTreeMap::new();
    let mut placed_at: BTreeSet<(String, String, u8)> = BTreeSet::new();
    for (mod_key, p) in &part_decls {
        let secs = match &p.section {
            None => spine.sections.clone(),
            Some(sr) => resolve_section_ref(&spine, sr).unwrap_or_else(|issue| {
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
                report(issue, mod_key, p.name.span, &mut diagnostics, &mut eval);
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
                        &mut eval,
                        Some(&mut diagnostics),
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
        let secs = match resolve_section_ref(&spine, &ov.section) {
            Ok(secs) => secs,
            Err(issue) => {
                diagnostics.push(issue.diagnostic(mod_key, ov.section.span));
                continue;
            }
        };
        if !part_voice_modes.contains_key(&ov.part.name) {
            let issue = BindIssue::UnknownPart {
                name: ov.part.name.clone(),
                role: PartRole::OverrideTarget,
                candidates: nearest(&ov.part.name, part_order.iter().map(String::as_str)),
                partial_project,
            };
            report(issue, mod_key, ov.part.span, &mut diagnostics, &mut eval);
            continue;
        }
        let level = section_level(Some(&ov.section));
        for sec in secs {
            let (window, place) = match &ov.bars {
                Some(r) => {
                    let bars = spine.part_bars(&ov.part.name, &sec);
                    let Some(window) = bar_window(&bars, r.start_bar, r.end_bar) else {
                        push_unique(
                            &mut diagnostics,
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
                    &mut diagnostics,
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
    for (mod_key, p) in &part_decls {
        let mut free = FreeVars::default();
        free.part_decl(p);
        let needs = dep_graph.needs_of(&scopes, mod_key, &free);
        let entry = part_needs.entry(p.name.name.clone()).or_default();
        entry.parts.extend(needs.parts);
        entry.lets.extend(needs.lets);
    }
    for (mod_key, ov) in &override_decls {
        let mut free = FreeVars::default();
        free.part_body(&ov.body);
        let needs = dep_graph.needs_of(&scopes, mod_key, &free);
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
    body_memo.set_env(&spine, &eval);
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
                    for importer in &module_keys {
                        bind_imports(&mut eval, &scopes, importer, Some(&key.0));
                    }
                    done_lets.insert(key);
                }
                Err(msg) => {
                    failed_lets.insert(key.clone());
                    diagnostics.push(eval.error_diagnostic("E0302", &key.0, ld.span, msg));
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
                .any(|(m, item)| blocked(m, item, &failed_lets, &missing_parts));
            if reads_failed {
                missing_parts.insert(name);
                continue;
            }
            let no_levels = BTreeMap::new();
            let levels = part_levels.get(&name).unwrap_or(&no_levels);
            let mut ordinal = 0;
            for (idx, (mod_key, p)) in part_decls.iter().enumerate() {
                if p.name.name != name {
                    continue;
                }
                lower_part_decl(
                    &mut state,
                    mod_key,
                    p,
                    ordinal,
                    &decl_sections[idx],
                    levels,
                    open_end,
                    &spine,
                    &mut eval,
                    &mut diagnostics,
                    body_memo,
                );
                publish_part(&name, mod_key, &state, &scopes, &mut eval);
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
                    &spine,
                    &mut eval,
                    &mut diagnostics,
                    body_memo,
                );
                publish_part(&name, mod_key, &state, &scopes, &mut eval);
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
        mut part_performance,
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
        score_lower::apply_holds(&mut spine, &holds);
        eval.spine = Some(spine.clone());
    }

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
        match evaluate_assertion(expr, message.as_deref(), location, line, &mut eval_arg) {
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
    crate::eval_probe::run_pending(&mut eval, target_path, loaded_files);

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
    let mut device_vocal_opts: BTreeMap<NodeId, VocalSynthOptions> = BTreeMap::new();
    let mut topology = build_session_topology(
        piece_name,
        spine,
        &track_decls,
        &bus_decls,
        &automate_decls,
        &mute_decls,
        Vec::new(),
        &mut parts,
        &mut part_performance,
        &mut part_voice_modes,
        &mut device_vocal_opts,
        &mut eval,
        &mut diagnostics,
    );
    crate::part_lanes::lower_part_lanes(
        &mut topology,
        &part_performance,
        &track_decls,
        &patches,
        &mut eval,
        &mut diagnostics,
    );

    // A part nothing plays and nothing reads is probably a slip. With only
    // part of the project loaded its track may live in a sibling file.
    if !partial_project && !track_decls.is_empty() {
        for name in &part_order {
            let played = track_decls
                .iter()
                .any(|(_, t)| t.part.as_ref().is_some_and(|p| &p.name == name));
            if played || parts_read.contains(name) {
                continue;
            }
            if let Some((file, span)) = scopes.parts.get(name) {
                let issue = BindIssue::UnroutedPart { part: name.clone() };
                push_unique(&mut eval.warnings, issue.diagnostic(file, *span));
            }
        }
    }

    // Phase 8: Lower declarative `check <target>:` rules. Targets resolve
    // against the built topology, so buses that exist only because something
    // routes or sends to them are targets too.
    let check_targets = CheckTargets {
        parts: part_decls
            .iter()
            .map(|(_, p)| p.name.name.clone())
            .chain(parts.keys().cloned())
            .collect(),
        tracks: (topology.tracks.iter().map(|t| t.track_id.clone()))
            .chain(held_routes.iter().cloned())
            .collect(),
        buses: topology.buses.iter().map(|b| b.bus_id.clone()).collect(),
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
        topology.gates.push(lower_check_rules_decl(
            target,
            rules,
            chk.span,
            &check_targets,
            mod_key,
            &mut eval_arg,
            &mut check_errors,
        ));
    }
    diagnostics.extend(check_errors.into_iter().map(CheckError::into_diagnostic));
    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }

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
                diagnostics.push(eval.error_diagnostic("E0302", &source.module, name.span, msg));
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

/// The piece's default tempo before it is laid over the sections.
enum DefaultTempo {
    Curve(TempoCurve),
    /// `tempo ramp(a -> b)`: one straight ramp from the start of the form to
    /// its end, not one per section.
    Ramp {
        start_bpm: f64,
        end_bpm: f64,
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
        Some((_, &TempoSpec::Ramp { start_bpm, end_bpm })) => {
            DefaultTempo::Ramp { start_bpm, end_bpm }
        }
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
            (None, DefaultTempo::Ramp { start_bpm, end_bpm }) => {
                let at = |t: ScoreTick| {
                    let frac = t.0 as f64 / form_end.0.max(1) as f64;
                    start_bpm + (end_bpm - start_bpm) * frac
                };
                TempoCurve::PiecewisePoints(vec![
                    (sec.span.start, at(sec.span.start), true),
                    (sec.span.end, at(sec.span.end), true),
                ])
            }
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
/// after it repeats the silence.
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
                // `NC` where no chord is active already changes nothing.
                if ch.is_none() && out.last().is_none_or(|(_, prev)| prev.is_none()) {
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
        code: "W0302".to_owned(),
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
        code: "E0303".to_owned(),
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
        Err(msg) => Err(eval.error_diagnostic("E0303", mod_key, expr.span, msg)),
    }
}

/// What lowering one part body into one place produced.
#[derive(Clone, Debug)]
pub(crate) struct BodyLowering {
    events: Vec<ScoreEvent>,
    syllables: Vec<crate::SyllableSpan>,
    perf: PartPerformanceData,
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
    let strum = with.strum;
    let default_gate = with.gate.unwrap_or(0.92);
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
        let mut frame = ScoreFrame::placed(grid, default_gate, strum);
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
                let diag = eval.error_diagnostic("E0303", mod_key, src, message);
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
    strum: Option<(StrumDirection, Seconds)>,
    gate: Option<f32>,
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
        .map_err(|msg| eval.error_diagnostic("E0359", mod_key, item.span, msg))
}

/// Adds one evaluated `with` item to `clause`. Anything that is not a modifier, a list of
/// modifiers or a record of vocal synthesis options is an error.
fn collect_modifier_value(val: Value, clause: &mut WithClause) -> Result<(), ModifierError> {
    match val {
        Value::Modifier(m) => {
            m.check()?;
            match &m {
                PerformModifier::Strum { direction, step_s } => {
                    clause.strum = Some((*direction, Seconds(*step_s)));
                }
                PerformModifier::Gate { ratio } => {
                    // A block's notes are lowered within their written length.
                    if !(0.05..=1.0).contains(ratio) {
                        return Err(ModifierError::OutOfRange {
                            modifier: "gate",
                            arg: "ratio",
                            value: *ratio,
                            min: 0.05,
                            max: 1.0,
                        });
                    }
                    clause.gate = Some(*ratio as f32);
                }
                PerformModifier::Vibrato {
                    rate_hz,
                    depth_cents,
                    delay_s,
                } => {
                    clause.vocal_opts.vibrato_rate_hz = Some(*rate_hz as f32);
                    clause.vocal_opts.vibrato_depth_cents = Some(*depth_cents as f32);
                    clause.vocal_opts.vibrato_delay_s = Some(*delay_s as f32);
                }
                _ => {}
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
        TempoSpec::Ramp { start_bpm, end_bpm } => TempoCurve::PiecewisePoints(vec![
            (span.start, *start_bpm, true),
            (span.end, *end_bpm, true),
        ]),
        TempoSpec::Curve(expr) => {
            // The value used when the expression cannot be read yet; the
            // final spine build reports the failure instead of using it.
            let unknown = TempoCurve::ConstantBpm(120.0);
            match spine_eval("tempo", mod_key, expr, eval, issues) {
                Some(Value::Curve(c)) => {
                    let smooth = c.interp != CurveInterp::Step;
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

// ============================================================================
// SessionTopology Builder (Tracks, Buses, Chains, Pan, Sends, Automations, Checks)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn build_session_topology(
    piece_name: String,
    spine: FormSpine,
    track_decls: &[(String, TrackDecl)],
    bus_decls: &[(String, BusDecl)],
    automate_decls: &[(String, AutomateDecl)],
    mute_decls: &[(String, MuteDecl)],
    gates: Vec<TypeGateDecl>,
    parts: &mut BTreeMap<String, PartScore>,
    part_performance: &mut BTreeMap<String, PartPerformanceData>,
    part_voice_modes: &mut BTreeMap<String, VoiceMode>,
    device_vocal_opts: &mut BTreeMap<NodeId, VocalSynthOptions>,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> SessionTopology {
    let builtins: BTreeMap<String, DeviceSpec> = builtin_device_specs()
        .into_iter()
        .map(|s| (s.type_id.clone(), s))
        .collect();

    let mut devices: Vec<DeviceInstanceSpec> = Vec::new();
    let mut edges: Vec<AudioEdge> = Vec::new();
    let mut tracks: Vec<TrackBinding> = Vec::new();
    let mut buses: Vec<BusBinding> = Vec::new();
    let mut next_node_id: u32 = 1;
    let mut alloc_node = || -> NodeId {
        let id = NodeId(next_node_id);
        next_node_id += 1;
        id
    };

    // Pre-evaluate all track/bus devices, inserts, and sends so:
    // 1. Every aux bus referenced by track, bus, OR per-pad kit `sends:` gets a bus node.
    // 2. Every `sidechain:` target across tracks, buses, and kit pad FX is known BEFORE
    //    deciding whether a `kit(...)` track can stay on the fast `KitKernel` path or must
    //    desugar to per-pad chains (`<track>.<pad>`).
    let mut track_inst_eval: Vec<DeviceVal> = Vec::with_capacity(track_decls.len());
    let mut track_vocal_opts: Vec<Option<VocalSynthOptions>> =
        Vec::with_capacity(track_decls.len());
    let mut track_inserts_eval: Vec<Vec<(DeviceVal, ByteSpan)>> =
        Vec::with_capacity(track_decls.len());
    let mut track_sends_eval: Vec<Vec<SendRoute>> = Vec::with_capacity(track_decls.len());
    let mut bus_inserts_eval: Vec<Vec<(DeviceVal, ByteSpan)>> = Vec::with_capacity(bus_decls.len());
    let mut bus_sends_eval: Vec<Vec<SendRoute>> = Vec::with_capacity(bus_decls.len());
    let mut bus_names_seen: BTreeSet<String> = BTreeSet::new();
    let mut all_sidechain_targets: BTreeSet<String> = BTreeSet::new();

    // A track or bus output names `master` or a declared bus (DESIGN 1).
    let declared_buses: BTreeSet<&str> = bus_decls
        .iter()
        .map(|(_, b)| b.name.name.as_str())
        .chain(["master"])
        .collect();
    let outputs = track_decls.iter().map(|(mk, t)| (mk, &t.output_bus)).chain(
        bus_decls
            .iter()
            .filter_map(|(mk, b)| b.output_bus.as_ref().map(|o| (mk, o))),
    );
    for (mk, out) in outputs {
        if !declared_buses.contains(out.name.as_str()) {
            let kind = crate::eval::EvalErrorKind::UndefinedName {
                name: out.name.clone(),
                candidates: crate::eval::nearest_names(&out.name, declared_buses.iter().copied()),
            };
            diagnostics.push(automation_diagnostic(kind, mk, out.span));
        }
    }

    for (mk, b) in bus_decls {
        bus_names_seen.insert(b.name.name.clone());
        if let Some(ob) = &b.output_bus {
            bus_names_seen.insert(ob.name.clone());
        }
        let mut fx_vals_all = Vec::new();
        for ins_expr in &b.inserts {
            for fx_val in eval_fx_chain_values(mk, ins_expr, eval, diagnostics) {
                if let Some((ref src, _)) = fx_val.sidechain {
                    all_sidechain_targets.insert(src.clone());
                }
                fx_vals_all.push((fx_val, ins_expr.span));
            }
        }
        bus_inserts_eval.push(fx_vals_all);
        let sends = b
            .sends
            .as_ref()
            .and_then(|e| eval_or_report(mk, e, eval, diagnostics))
            .map(parse_send_routes)
            .unwrap_or_default();
        for sr in &sends {
            bus_names_seen.insert(sr.bus_id.clone());
        }
        bus_sends_eval.push(sends);
    }
    for (mk, t) in track_decls {
        bus_names_seen.insert(t.output_bus.name.clone());
        let (inst_val, vocal_opt) = eval_track_device(mk, &t.device, eval, diagnostics);
        if let Some((ref src, _)) = inst_val.sidechain {
            all_sidechain_targets.insert(src.clone());
        }
        if let Some(ref pads) = inst_val.kit_pads {
            for pad in pads {
                for sr in &pad.sends {
                    bus_names_seen.insert(sr.bus_id.clone());
                }
                for fx_val in &pad.fx {
                    if let Some((ref src, _)) = fx_val.sidechain {
                        all_sidechain_targets.insert(src.clone());
                    }
                }
                if let KitPadSourceVal::Device(ref d) = pad.source
                    && let Some((ref src, _)) = d.sidechain
                {
                    all_sidechain_targets.insert(src.clone());
                }
            }
        }
        track_inst_eval.push(inst_val);
        track_vocal_opts.push(vocal_opt);
        let mut fx_vals_all = Vec::new();
        for ins_expr in &t.inserts {
            for fx_val in eval_fx_chain_values(mk, ins_expr, eval, diagnostics) {
                if let Some((ref src, _)) = fx_val.sidechain {
                    all_sidechain_targets.insert(src.clone());
                }
                fx_vals_all.push((fx_val, ins_expr.span));
            }
        }
        track_inserts_eval.push(fx_vals_all);
        let sends = t
            .sends
            .as_ref()
            .and_then(|e| eval_or_report(mk, e, eval, diagnostics))
            .map(parse_send_routes)
            .unwrap_or_default();
        for sr in &sends {
            bus_names_seen.insert(sr.bus_id.clone());
        }
        track_sends_eval.push(sends);
    }
    bus_names_seen.insert("master".to_owned());

    let bus_spec = builtins
        .get("bus.stereo")
        .cloned()
        .expect("bus.stereo builtin exists");
    let zones_spec = builtins
        .get("sampler.zones")
        .cloned()
        .expect("sampler.zones builtin exists");
    let mut bus_nodes: BTreeMap<String, NodeId> = BTreeMap::new();
    for bname in &bus_names_seen {
        let nid = alloc_node();
        bus_nodes.insert(bname.clone(), nid);
        devices.push(DeviceInstanceSpec {
            node_id: nid,
            path: bname.clone(),
            spec: bus_spec.clone(),
            param_values: vec![(ParamIdx(0), 0.0), (ParamIdx(1), 0.0)],
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        });
    }

    let mut track_out_nodes: BTreeMap<String, NodeId> = BTreeMap::new();
    let mut track_inst_aliases: BTreeMap<String, NodeId> = BTreeMap::new();
    let mut pad_keys: BTreeSet<String> = BTreeSet::new();
    let mut bus_out_nodes: BTreeMap<String, NodeId> = bus_nodes.clone();
    let mut pending_sidechains: Vec<(NodeId, String, f32, String, ByteSpan)> = Vec::new();
    let track_names: BTreeSet<String> = track_decls
        .iter()
        .map(|(_, t)| t.name.name.clone())
        .collect();
    let mut automated_sends: BTreeSet<(String, String)> = BTreeSet::new();
    for (_, auto) in automate_decls {
        let full_path: Vec<&str> = auto.target_path.iter().map(|i| i.name.as_str()).collect();
        if full_path.len() >= 3
            && (track_names.contains(full_path[0]) || bus_names_seen.contains(full_path[0]))
            && full_path[1] == "send"
        {
            automated_sends.insert((full_path[0].to_owned(), full_path[2].to_owned()));
        } else if full_path.len() >= 4
            && track_names.contains(full_path[0])
            && full_path[2] == "send"
        {
            automated_sends.insert((
                format!("{}.{}", full_path[0], full_path[1]),
                full_path[3].to_owned(),
            ));
        }
    }
    let gain_spec = builtins
        .get("fx.gain")
        .cloned()
        .expect("fx.gain builtin exists");

    // Lower tracks (including compile-time desugaring for `kit(...)` tracks with per-pad FX,
    // sends, non-patch/sampler.zones sources, or `<track>.<pad>` sidechain/automation taps)
    for (((((mk, tr), inst_val), tr_vocal_opts), tr_inserts), extra_sends) in track_decls
        .iter()
        .zip(track_inst_eval)
        .zip(track_vocal_opts)
        .zip(track_inserts_eval)
        .zip(track_sends_eval)
    {
        let part_id = tr.part.as_ref().map(|i| i.name.clone());
        let mut voice_mode = part_id
            .as_ref()
            .and_then(|pid| part_voice_modes.get(pid))
            .cloned()
            .unwrap_or(VoiceMode::Poly);

        let needs_kit_desugar = inst_val.kit_pads.as_ref().is_some_and(|pads| {
            if pads.is_empty() {
                return false;
            }
            let pad_names: BTreeSet<&str> = pads.iter().map(|p| p.name.as_str()).collect();
            let prefix = format!("{}.", tr.name.name);
            let targeted_by_sc_or_auto = all_sidechain_targets.iter().any(|sc| {
                sc.strip_prefix(&prefix)
                    .is_some_and(|rest| pad_names.contains(rest))
            }) || automate_decls.iter().any(|(_, a)| {
                a.target_path.len() >= 2
                    && a.target_path[0].name == tr.name.name
                    && pad_names.contains(a.target_path[1].name.as_str())
            }) || mute_decls.iter().any(|(_, m)| {
                m.targets.iter().any(|p| {
                    p.len() == 2
                        && p[0].name == tr.name.name
                        && pad_names.contains(p[1].name.as_str())
                })
            });
            targeted_by_sc_or_auto || pads.iter().any(|p| !p.supports_fast_kit_kernel())
        });

        let (mut prev_node, mut insert_nodes, track_inst_node, track_part_id) = if needs_kit_desugar
        {
            let pads = inst_val.kit_pads.unwrap_or_default();
            if let Some(ref pid) = part_id
                && let Some(source_part) = parts.get(pid).cloned()
            {
                let source_perf = part_performance.get(pid).cloned();
                split_kit_part_by_pads(
                    &tr.name.name,
                    &source_part,
                    source_perf.as_ref(),
                    &pads,
                    parts,
                    part_performance,
                    part_voice_modes,
                );
            }

            let kit_sum_id = alloc_node();
            devices.push(DeviceInstanceSpec {
                node_id: kit_sum_id,
                path: format!("{}.kit_sum", tr.name.name),
                spec: bus_spec.clone(),
                param_values: vec![(ParamIdx(0), 0.0), (ParamIdx(1), 0.0)],
                voice_mode: VoiceMode::Poly,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            });

            for pad in pads {
                let pad_key = format!("{}.{}", tr.name.name, pad.name);
                pad_keys.insert(pad_key.clone());

                let pad_inst_id = alloc_node();
                let pad_inst_val = match pad.source {
                    KitPadSourceVal::Device(d) => *d,
                    KitPadSourceVal::Sample(zone) => {
                        let param_values = zones_spec
                            .params
                            .iter()
                            .map(|p| (p.index, p.default_value))
                            .collect();
                        DeviceVal {
                            short_name: "zones".to_owned(),
                            spec: zones_spec.clone(),
                            param_values,
                            voice_mode: Some(VoiceMode::Poly),
                            patch: None,
                            asset_path: None,
                            plugin_bundle_id: None,
                            extra: Some(Box::new(muz_types::DeviceExtraSpec {
                                zones: vec![*zone],
                                ..muz_types::DeviceExtraSpec::default()
                            })),
                            sidechain: None,
                            kit_pads: None,
                            vocal_opts: None,
                        }
                    }
                };
                track_inst_aliases.insert(
                    format!("{pad_key}.{}", pad_inst_val.short_name),
                    pad_inst_id,
                );
                let pad_vm = pad_inst_val.voice_mode.clone().unwrap_or(VoiceMode::Poly);
                let (mut pad_inst_dev, pad_sc) =
                    pad_inst_val.into_instance(pad_inst_id, format!("{pad_key}.instrument"));
                pad_inst_dev.voice_mode = pad_vm;
                if let Some((src, db)) = pad_sc {
                    pending_sidechains.push((pad_inst_id, src, db, mk.clone(), tr.device.span));
                }
                devices.push(pad_inst_dev);

                let mut pad_prev = pad_inst_id;
                let mut pad_insert_nodes = Vec::new();
                for fx_val in pad.fx {
                    let fx_id = alloc_node();
                    let fx_path = format!("{pad_key}.{}", fx_val.short_name);
                    let (fx_dev, sc) = fx_val.into_instance(fx_id, fx_path);
                    if let Some((src, db)) = sc {
                        pending_sidechains.push((fx_id, src, db, mk.clone(), tr.device.span));
                    }
                    devices.push(fx_dev);
                    edges.push(AudioEdge {
                        from: pad_prev,
                        to: fx_id,
                        gain_db: 0.0,
                        is_sidechain: false,
                    });
                    pad_insert_nodes.push(fx_id);
                    pad_prev = fx_id;
                }

                let pad_pre_fader = pad_prev;
                let pad_out_id = alloc_node();
                devices.push(DeviceInstanceSpec {
                    node_id: pad_out_id,
                    path: format!("{pad_key}.out"),
                    spec: bus_spec.clone(),
                    param_values: vec![(ParamIdx(0), pad.gain_db), (ParamIdx(1), pad.pan)],
                    voice_mode: VoiceMode::Poly,
                    patch: None,
                    asset_path: None,
                    plugin_bundle_id: None,
                    extra: None,
                });
                edges.push(AudioEdge {
                    from: pad_pre_fader,
                    to: pad_out_id,
                    gain_db: 0.0,
                    is_sidechain: false,
                });
                pad_insert_nodes.push(pad_out_id);

                // Sum pad output into `{track}.kit_sum`
                edges.push(AudioEdge {
                    from: pad_out_id,
                    to: kit_sum_id,
                    gain_db: 0.0,
                    is_sidechain: false,
                });

                // Wire post-fader (or pre-fader) per-pad sends
                for sr in &pad.sends {
                    if let Some(&aux_node) = bus_nodes.get(&sr.bus_id) {
                        let from_node = if sr.pre_fader {
                            pad_pre_fader
                        } else {
                            pad_out_id
                        };
                        if automated_sends.contains(&(pad_key.clone(), sr.bus_id.clone())) {
                            let send_nid = alloc_node();
                            devices.push(DeviceInstanceSpec {
                                node_id: send_nid,
                                path: format!("{pad_key}.send.{}", sr.bus_id),
                                spec: gain_spec.clone(),
                                param_values: vec![(ParamIdx(0), sr.gain_db), (ParamIdx(1), 0.0)],
                                voice_mode: VoiceMode::Poly,
                                patch: None,
                                asset_path: None,
                                plugin_bundle_id: None,
                                extra: None,
                            });
                            edges.push(AudioEdge {
                                from: from_node,
                                to: send_nid,
                                gain_db: 0.0,
                                is_sidechain: false,
                            });
                            edges.push(AudioEdge {
                                from: send_nid,
                                to: aux_node,
                                gain_db: 0.0,
                                is_sidechain: false,
                            });
                        } else {
                            edges.push(AudioEdge {
                                from: from_node,
                                to: aux_node,
                                gain_db: sr.gain_db,
                                is_sidechain: false,
                            });
                        }
                    }
                }

                track_out_nodes.insert(pad_key.clone(), pad_out_id);
                tracks.push(TrackBinding {
                    track_id: pad_key.clone(),
                    part_id: part_id.as_ref().map(|_| pad_key.clone()),
                    instrument_node: Some(pad_inst_id),
                    insert_nodes: pad_insert_nodes,
                    output_bus: tr.output_bus.name.clone(),
                    send_gain_db: pad.gain_db,
                    pan: pad.pan,
                    mute: false,
                    solo: false,
                    extra_sends: pad.sends,
                });
            }

            (kit_sum_id, vec![kit_sum_id], None, None)
        } else {
            let inst_id = alloc_node();
            let inst_path = format!("{}.instrument", tr.name.name);
            track_inst_aliases.insert(format!("{}.{}", tr.name.name, inst_val.short_name), inst_id);
            if let Some(vm) = &inst_val.voice_mode {
                voice_mode = vm.clone();
            }
            if let Some(vopts) = tr_vocal_opts {
                if let Some(ref v) = vopts.voice
                    && !matches!(&voice_mode, VoiceMode::Vocal { voice, .. } if !voice.is_empty())
                {
                    voice_mode = VoiceMode::Vocal {
                        voice: v.clone(),
                        mode: muz_types::VocalMode::Melody,
                    };
                }
                device_vocal_opts.insert(inst_id, vopts);
            }
            let (mut inst_dev, sc) = inst_val.into_instance(inst_id, inst_path);
            inst_dev.voice_mode = voice_mode;
            if let Some((src, db)) = sc {
                pending_sidechains.push((inst_id, src, db, mk.clone(), tr.device.span));
            }
            devices.push(inst_dev);
            (inst_id, Vec::new(), Some(inst_id), part_id)
        };

        for (fx_val, ins_span) in tr_inserts {
            let fx_id = alloc_node();
            let fx_path = format!("{}.{}", tr.name.name, fx_val.short_name);
            let (fx_dev, sc) = fx_val.into_instance(fx_id, fx_path);
            if let Some((src, db)) = sc {
                pending_sidechains.push((fx_id, src, db, mk.clone(), ins_span));
            }
            devices.push(fx_dev);
            edges.push(AudioEdge {
                from: prev_node,
                to: fx_id,
                gain_db: 0.0,
                is_sidechain: false,
            });
            insert_nodes.push(fx_id);
            prev_node = fx_id;
        }

        let send_gain_db = eval_fader_db(mk, tr.gain_db.as_ref(), eval, diagnostics);
        let pan = eval_fader_pan(mk, &tr.name.name, tr.pan.as_ref(), eval, diagnostics);

        // Always emit a dedicated post-insert stereo fader/pan stage (`{track}.out`) so
        // `track ... pan = ...` is preserved uniformly, post-fader sends and sidechain taps
        // always tap after `tr.gain_db` & `tr.pan`, and adding fader automation never shifts
        // send levels or topology.
        let pre_fader_node = prev_node;
        let out_id = alloc_node();
        devices.push(DeviceInstanceSpec {
            node_id: out_id,
            path: format!("{}.out", tr.name.name),
            spec: bus_spec.clone(),
            param_values: vec![(ParamIdx(0), send_gain_db), (ParamIdx(1), pan)],
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        });
        edges.push(AudioEdge {
            from: pre_fader_node,
            to: out_id,
            gain_db: 0.0,
            is_sidechain: false,
        });
        insert_nodes.push(out_id);
        prev_node = out_id;

        let target_bus_node = *bus_nodes
            .get(&tr.output_bus.name)
            .unwrap_or_else(|| bus_nodes.get("master").unwrap());
        edges.push(AudioEdge {
            from: prev_node,
            to: target_bus_node,
            gain_db: 0.0,
            is_sidechain: false,
        });
        for sr in &extra_sends {
            if let Some(&aux_node) = bus_nodes.get(&sr.bus_id) {
                let from_node = if sr.pre_fader {
                    pre_fader_node
                } else {
                    prev_node
                };
                if automated_sends.contains(&(tr.name.name.clone(), sr.bus_id.clone())) {
                    let send_nid = alloc_node();
                    devices.push(DeviceInstanceSpec {
                        node_id: send_nid,
                        path: format!("{}.send.{}", tr.name.name, sr.bus_id),
                        spec: gain_spec.clone(),
                        param_values: vec![(ParamIdx(0), sr.gain_db), (ParamIdx(1), 0.0)],
                        voice_mode: VoiceMode::Poly,
                        patch: None,
                        asset_path: None,
                        plugin_bundle_id: None,
                        extra: None,
                    });
                    edges.push(AudioEdge {
                        from: from_node,
                        to: send_nid,
                        gain_db: 0.0,
                        is_sidechain: false,
                    });
                    edges.push(AudioEdge {
                        from: send_nid,
                        to: aux_node,
                        gain_db: 0.0,
                        is_sidechain: false,
                    });
                } else {
                    edges.push(AudioEdge {
                        from: from_node,
                        to: aux_node,
                        gain_db: sr.gain_db,
                        is_sidechain: false,
                    });
                }
            }
        }
        track_out_nodes.insert(tr.name.name.clone(), prev_node);

        tracks.push(TrackBinding {
            track_id: tr.name.name.clone(),
            part_id: track_part_id,
            instrument_node: track_inst_node,
            insert_nodes,
            output_bus: tr.output_bus.name.clone(),
            send_gain_db,
            pan,
            mute: false,
            solo: false,
            extra_sends,
        });
    }

    // Lower explicit buses (post-insert fader + single gain_db application + bus sends)
    let mut explicit_buses: BTreeSet<String> = BTreeSet::new();
    for (((mk, b), fx_vals_all), extra_bus_sends) in
        bus_decls.iter().zip(bus_inserts_eval).zip(bus_sends_eval)
    {
        explicit_buses.insert(b.name.name.clone());
        let bus_in_nid = bus_nodes[&b.name.name];

        let gain_db = eval_fader_db(mk, b.gain_db.as_ref(), eval, diagnostics);
        let pan = eval_fader_pan(mk, &b.name.name, b.pan.as_ref(), eval, diagnostics);

        let mut prev_node = bus_in_nid;
        let mut insert_nodes = Vec::new();
        if fx_vals_all.is_empty() {
            if let Some(bus_dev) = devices.iter_mut().find(|d| d.node_id == bus_in_nid) {
                bus_dev.param_values = vec![(ParamIdx(0), gain_db), (ParamIdx(1), pan)];
            }
        } else {
            // Keep `bus_in_nid` as a unity summing input node (`<bus>.in`) so inserts
            // see unscaled input, then append a post-insert `bus.stereo` fader (`<bus>`)
            // carrying `gain_db` and `pan` (applied once, post-insert!).
            if let Some(bus_dev) = devices.iter_mut().find(|d| d.node_id == bus_in_nid) {
                bus_dev.path = format!("{}.in", b.name.name);
                bus_dev.param_values = vec![(ParamIdx(0), 0.0), (ParamIdx(1), 0.0)];
            }
            for (fx_val, ins_span) in fx_vals_all {
                let fx_id = alloc_node();
                let fx_path = format!("{}.{}", b.name.name, fx_val.short_name);
                let (fx_dev, sc) = fx_val.into_instance(fx_id, fx_path);
                if let Some((src, db)) = sc {
                    pending_sidechains.push((fx_id, src, db, mk.clone(), ins_span));
                }
                devices.push(fx_dev);
                edges.push(AudioEdge {
                    from: prev_node,
                    to: fx_id,
                    gain_db: 0.0,
                    is_sidechain: false,
                });
                insert_nodes.push(fx_id);
                prev_node = fx_id;
            }
            let bus_out_nid = alloc_node();
            devices.push(DeviceInstanceSpec {
                node_id: bus_out_nid,
                path: b.name.name.clone(),
                spec: bus_spec.clone(),
                param_values: vec![(ParamIdx(0), gain_db), (ParamIdx(1), pan)],
                voice_mode: VoiceMode::Poly,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            });
            edges.push(AudioEdge {
                from: prev_node,
                to: bus_out_nid,
                gain_db: 0.0,
                is_sidechain: false,
            });
            insert_nodes.push(bus_out_nid);
            prev_node = bus_out_nid;
        }
        bus_out_nodes.insert(b.name.name.clone(), prev_node);

        let out_bus = b.output_bus.as_ref().map(|i| i.name.clone());
        if let Some(target_name) = &out_bus
            && let Some(&target_nid) = bus_nodes.get(target_name)
        {
            edges.push(AudioEdge {
                from: prev_node,
                to: target_nid,
                gain_db: 0.0,
                is_sidechain: false,
            });
        }
        for sr in &extra_bus_sends {
            if let Some(&aux_node) = bus_nodes.get(&sr.bus_id) {
                let from_node = if sr.pre_fader { bus_in_nid } else { prev_node };
                if automated_sends.contains(&(b.name.name.clone(), sr.bus_id.clone())) {
                    let send_nid = alloc_node();
                    devices.push(DeviceInstanceSpec {
                        node_id: send_nid,
                        path: format!("{}.send.{}", b.name.name, sr.bus_id),
                        spec: gain_spec.clone(),
                        param_values: vec![(ParamIdx(0), sr.gain_db), (ParamIdx(1), 0.0)],
                        voice_mode: VoiceMode::Poly,
                        patch: None,
                        asset_path: None,
                        plugin_bundle_id: None,
                        extra: None,
                    });
                    edges.push(AudioEdge {
                        from: from_node,
                        to: send_nid,
                        gain_db: 0.0,
                        is_sidechain: false,
                    });
                    edges.push(AudioEdge {
                        from: send_nid,
                        to: aux_node,
                        gain_db: 0.0,
                        is_sidechain: false,
                    });
                } else {
                    edges.push(AudioEdge {
                        from: from_node,
                        to: aux_node,
                        gain_db: sr.gain_db,
                        is_sidechain: false,
                    });
                }
            }
        }
        buses.push(BusBinding {
            bus_id: b.name.name.clone(),
            node_id: bus_in_nid,
            insert_nodes,
            output_bus: out_bus,
            gain_db,
            pan,
        });
    }

    // Add implicit buses
    for bname in &bus_names_seen {
        if !explicit_buses.contains(bname) {
            buses.push(BusBinding {
                bus_id: bname.clone(),
                node_id: bus_nodes[bname],
                insert_nodes: Vec::new(),
                output_bus: if bname == "master" {
                    None
                } else {
                    Some("master".to_owned())
                },
                gain_db: 0.0,
                pan: 0.0,
            });
            if bname != "master" {
                edges.push(AudioEdge {
                    from: bus_nodes[bname],
                    to: bus_nodes["master"],
                    gain_db: 0.0,
                    is_sidechain: false,
                });
            }
        }
    }

    // Resolve sidechain edges (tapping post-insert/post-fader track or bus output)
    for (dest_node, src_name, sc_gain_db, sc_file, sc_span) in pending_sidechains {
        if src_name.is_empty() {
            continue;
        }
        if !devices
            .iter()
            .any(|d| d.node_id == dest_node && d.spec.sidechain_in_channels > 0)
        {
            continue;
        }
        if let Some(&src_node) = track_out_nodes
            .get(&src_name)
            .or_else(|| bus_out_nodes.get(&src_name))
        {
            edges.push(AudioEdge {
                from: src_node,
                to: dest_node,
                gain_db: sc_gain_db,
                is_sidechain: true,
            });
        } else {
            let available_tracks: Vec<&str> = track_out_nodes.keys().map(String::as_str).collect();
            let available_buses: Vec<&str> = bus_out_nodes.keys().map(String::as_str).collect();
            diagnostics.push(Diagnostic {
                code: "E0307".to_owned(),
                severity: DiagnosticSeverity::Error,
                file: sc_file,
                span: sc_span,
                message: format!(
                    "unresolved sidechain target `{src_name}` (no declared track or bus with that name); available tracks: [{}]; available buses: [{}]",
                    available_tracks.join(", "),
                    available_buses.join(", ")
                ),
            });
        }
    }

    // Lower automations (both scoped ramps and multi-point curves!)
    let mut automations = Vec::new();
    for (mk, auto) in automate_decls {
        let full_path: Vec<&str> = auto.target_path.iter().map(|i| i.name.as_str()).collect();
        if full_path.len() < 2 {
            diagnostics.push(Diagnostic {
                code: "E0305".to_owned(),
                severity: DiagnosticSeverity::Error,
                file: mk.clone(),
                span: auto.span,
                message: format!(
                    "automation target `{}` must include a device/track and parameter name",
                    full_path.join(".")
                ),
            });
            continue;
        }
        let is_send_shorthand = full_path.len() == 3 && full_path[1] == "send";
        let is_pad_send_shorthand = full_path.len() == 4
            && full_path[2] == "send"
            && pad_keys.contains(&format!("{}.{}", full_path[0], full_path[1]));
        let (param_name, node_prefix) = if is_send_shorthand {
            ("gain_db", format!("{}.send.{}", full_path[0], full_path[2]))
        } else if is_pad_send_shorthand {
            (
                "gain_db",
                format!("{}.{}.send.{}", full_path[0], full_path[1], full_path[3]),
            )
        } else {
            (
                *full_path.last().unwrap(),
                full_path[..full_path.len() - 1].join("."),
            )
        };
        let track_fader_target = if full_path.len() == 2
            && track_names.contains(full_path[0])
            && matches!(param_name, "gain" | "gain_db" | "level" | "pan")
        {
            devices
                .iter()
                .find(|d| d.path == format!("{}.out", full_path[0]))
        } else if full_path.len() == 3
            && pad_keys.contains(&node_prefix)
            && matches!(param_name, "gain" | "gain_db" | "level" | "pan")
        {
            devices
                .iter()
                .find(|d| d.path == format!("{node_prefix}.out"))
        } else {
            None
        };
        let matched_dev = track_fader_target
            .or_else(|| devices.iter().find(|d| d.path == node_prefix))
            // `<track>.<patch_or_instrument_short_name>.<param>` -> track instrument node
            .or_else(|| {
                track_inst_aliases
                    .get(&node_prefix)
                    .and_then(|nid| devices.iter().find(|d| d.node_id == *nid))
            })
            // Backwards-compatible prefix-before-`_` match (e.g. `gtr.amp.gain` -> `gtr.amp_crunch`).
            .or_else(|| {
                let under_prefix = format!("{node_prefix}_");
                let mut matches = devices.iter().filter(|d| d.path.starts_with(&under_prefix));
                let first = matches.next()?;
                if matches.next().is_none() {
                    Some(first)
                } else {
                    None
                }
            })
            // `<track>.<inst_param>` or `<track>.inst.<param>` or `<track>.<pad>.<inst_param>` -> instrument
            .or_else(|| {
                if full_path.len() == 2
                    || (full_path.len() == 3 && matches!(full_path[1], "inst" | "instrument"))
                {
                    devices.iter().find(|d| {
                        d.path == format!("{}.inst", full_path[0])
                            || d.path == format!("{}.instrument", full_path[0])
                    })
                } else if full_path.len() == 3 && pad_keys.contains(&node_prefix) {
                    devices
                        .iter()
                        .find(|d| d.path == format!("{node_prefix}.instrument"))
                } else {
                    None
                }
            })
            // `<bus>.out.<param>` -> `<bus>` (post-insert stereo bus fader)
            .or_else(|| {
                if full_path.len() == 3
                    && full_path[1] == "out"
                    && bus_names_seen.contains(full_path[0])
                {
                    devices.iter().find(|d| d.path == full_path[0])
                } else {
                    None
                }
            });
        let Some(dev) = matched_dev else {
            let scope_prefix = format!("{}.", full_path[0]);
            let available: Vec<&str> = devices
                .iter()
                .filter(|d| d.path == full_path[0] || d.path.starts_with(&scope_prefix))
                .map(|d| d.path.as_str())
                .collect();
            let mut hint = if available.is_empty() {
                String::new()
            } else {
                format!(
                    "; available targets under `{}`: {}",
                    full_path[0],
                    available.join(", ")
                )
            };
            // Devices inside a rack are not graph nodes, so their ids are not
            // targets; say so rather than leave the id looking misspelled.
            if let Some(rack) = devices.iter().find(|d| {
                d.spec.type_id == "fx.rack"
                    && (d.path == full_path[0] || d.path.starts_with(&scope_prefix))
            }) {
                hint.push_str(&format!(
                    "; devices inside `{}` (an `fx.rack`) cannot be automated: automate the rack's own `mix` or `gain_db`, or build the branch as a bus fed by `sends`",
                    rack.path
                ));
            }
            diagnostics.push(Diagnostic {
                code: "E0305".to_owned(),
                severity: DiagnosticSeverity::Error,
                file: mk.clone(),
                span: auto.span,
                message: format!(
                    "unmatched automation target `{}` (no device `{}` found){hint}",
                    full_path.join("."),
                    node_prefix
                ),
            });
            continue;
        };
        let alias = crate::eval::automation_alias(&dev.spec, param_name);
        let pidx = if let Some((idx, _)) = alias {
            idx
        } else if let Some(idx) = resolve_param_idx(&dev.spec, param_name) {
            idx
        } else if dev.spec.category == DeviceCategory::ExternalPlugin && dev.spec.params.is_empty()
        {
            muz_types::UNRESOLVED_EXTERNAL_PARAM
        } else {
            let valid_params: Vec<&str> = dev.spec.params.iter().map(|p| p.id.as_str()).collect();
            let hint = if valid_params.is_empty() {
                String::new()
            } else {
                format!(
                    "; valid parameters for `{}`: {}",
                    dev.spec.type_id,
                    valid_params.join(", ")
                )
            };
            diagnostics.push(Diagnostic {
                code: "E0306".to_owned(),
                severity: DiagnosticSeverity::Error,
                file: mk.clone(),
                span: auto.span,
                message: format!(
                    "unknown parameter `{param_name}` on automation target `{}` (device `{}`){hint}",
                    full_path.join("."),
                    dev.path
                ),
            });
            continue;
        };
        if let Some(fixed) = dev
            .spec
            .params
            .iter()
            .find(|p| p.index == pidx && !p.automatable)
        {
            // A patch parameter read in a compile-time operator slot (or a computed
            // table) is fixed when the instance is compiled; automating it would do
            // nothing. Other devices name their own build-time parameters.
            let diagnostic = match dev.spec.type_id.strip_prefix("patch.") {
                Some(patch) => {
                    let span = match (auto.target_path.first(), auto.target_path.last()) {
                        (Some(a), Some(b)) => ByteSpan {
                            start: a.span.start,
                            end: b.span.end,
                        },
                        _ => auto.span,
                    };
                    muz_sema::automated_compile_time_param_error(&mk, span, patch, &fixed.id)
                }
                None => fixed_param_automation(&mk, auto, &fixed.id, &dev.path),
            };
            diagnostics.push(diagnostic);
            continue;
        }
        let (target_node, param) = (dev.node_id, pidx);
        let alias = alias.map(|(_, a)| a);

        // The spans the declaration covers: each occurrence of its section, or
        // the whole form when it names none, narrowed to its bars. An unknown
        // section or a bar range outside it is an error, never a fallback.
        let windows = match automation_windows(&spine, auto) {
            Ok(windows) => windows,
            Err(kind) => {
                let span = auto
                    .bars
                    .as_ref()
                    .filter(|_| matches!(kind, crate::eval::EvalErrorKind::AutomationBars { .. }))
                    .map(|b| b.span)
                    .or(auto.section.as_ref().map(|s| s.span))
                    .unwrap_or(auto.span);
                diagnostics.push(automation_diagnostic(kind, mk, span));
                continue;
            }
        };

        let is_beat_synced_time_param = (dev.spec.type_id == "fx.delay" && pidx == ParamIdx(0))
            || (dev.spec.type_id == "fx.stutter" && pidx == ParamIdx(1));
        let bpm_for_sync = eval.current_bpm();

        match &auto.body {
            AutomateBody::Ramp { from, to, shape } => {
                // An endpoint that fails to evaluate, or is not a number, is an
                // error: a ramp never falls back to a default level.
                let mut eval_endpoint = |expr: &Expr, eval: &mut Evaluator| -> Option<f32> {
                    let kind = match eval.eval_in_module(mk, expr, &BTreeMap::new()) {
                        Ok(Value::Num {
                            value,
                            dim: DimHint::Ticks,
                        }) if is_beat_synced_time_param => {
                            return Some(
                                ((value / CANONICAL_PPQ as f64) * 60.0 / bpm_for_sync) as f32,
                            );
                        }
                        // Read in the parameter's unit, like a device argument.
                        Ok(v @ (Value::Num { .. } | Value::Str(_) | Value::Bool(_))) => {
                            match eval.automation_value(&dev.spec, param, param_name, alias, &v) {
                                Ok(x) if x.is_finite() => return Some(x),
                                Ok(_) => crate::eval::EvalErrorKind::AutomationEndpoint {
                                    found: "a non-finite number",
                                },
                                Err(msg) => {
                                    diagnostics
                                        .push(eval.error_diagnostic("E0302", mk, expr.span, msg));
                                    return None;
                                }
                            }
                        }
                        Ok(other) => crate::eval::EvalErrorKind::AutomationEndpoint {
                            found: other.type_name(),
                        },
                        Err(msg) => {
                            diagnostics.push(eval.error_diagnostic("E0302", mk, expr.span, msg));
                            return None;
                        }
                    };
                    diagnostics.push(automation_diagnostic(kind, mk, expr.span));
                    None
                };
                let from_value = eval_endpoint(from, eval);
                let to_value = eval_endpoint(to, eval);
                let (Some(from_value), Some(to_value)) = (from_value, to_value) else {
                    continue;
                };
                // `linear` and `smooth` ramp across the span; `step` holds and jumps at its end.
                let ramps = *shape != RampShape::Step;
                for &span in &windows {
                    automations.push(AutomationSegment {
                        target_node,
                        node_path: full_path.join("."),
                        param,
                        span,
                        from_value,
                        to_value,
                        smooth: *shape == RampShape::Smooth,
                        waypoints: vec![
                            (span.start, from_value, ramps),
                            (span.end, to_value, ramps),
                        ],
                    });
                }
            }
            AutomateBody::Curve(curve_expr) => {
                // A misspelled curve function, a value that is not a curve, a
                // curve without points and one that goes back in time are
                // errors: none of them may leave the parameter silently
                // unautomated or at zero.
                let c = match eval.eval_in_module(mk, curve_expr, &BTreeMap::new()) {
                    Ok(Value::Curve(c)) if !c.points.is_empty() => c,
                    Ok(Value::Curve(_)) => {
                        diagnostics.push(automation_diagnostic(
                            crate::eval::EvalErrorKind::AutomationEmptyCurve,
                            mk,
                            curve_expr.span,
                        ));
                        continue;
                    }
                    Ok(other) => {
                        diagnostics.push(automation_diagnostic(
                            crate::eval::EvalErrorKind::AutomationNotCurve {
                                found: other.type_name(),
                            },
                            mk,
                            curve_expr.span,
                        ));
                        continue;
                    }
                    Err(msg) => {
                        diagnostics.push(eval.error_diagnostic("E0302", mk, curve_expr.span, msg));
                        continue;
                    }
                };
                if c.points.windows(2).any(|w| w[1].0 < w[0].0) {
                    diagnostics.push(automation_diagnostic(
                        crate::eval::EvalErrorKind::AutomationOutOfOrder,
                        mk,
                        curve_expr.span,
                    ));
                    continue;
                }
                let ramp = c.interp != CurveInterp::Step;
                let is_smooth = c.interp == CurveInterp::Smooth;
                // Positions are score time: beats, or plain numbers of beats.
                if !matches!(c.x_dim, DimHint::Ticks | DimHint::None) {
                    diagnostics.push(automation_diagnostic(
                        crate::eval::EvalErrorKind::ArgumentUnit {
                            callee: "automate".to_owned(),
                            name: "curve position".to_owned(),
                            expected: "score time (`beats`) or a plain number of beats",
                            found: c.x_dim.label(),
                        },
                        mk,
                        curve_expr.span,
                    ));
                    continue;
                }
                // Values are read in the parameter's unit, like ramp endpoints.
                let mut points: Vec<(i64, f32)> = Vec::with_capacity(c.points.len());
                let mut failed = false;
                for &(x, y) in &c.points {
                    let t = if c.x_dim == DimHint::Ticks {
                        x.round() as i64
                    } else {
                        (x * CANONICAL_PPQ as f64).round() as i64
                    };
                    let value = if is_beat_synced_time_param && c.y_dim == DimHint::Ticks {
                        Ok(((y / CANONICAL_PPQ as f64) * 60.0 / bpm_for_sync) as f32)
                    } else {
                        let v = Value::Num {
                            value: y,
                            dim: c.y_dim,
                        };
                        eval.automation_value(&dev.spec, param, param_name, alias, &v)
                    };
                    match value {
                        Ok(y) if y.is_finite() && x.is_finite() => points.push((t, y)),
                        Ok(_) => {
                            diagnostics.push(automation_diagnostic(
                                crate::eval::EvalErrorKind::AutomationEndpoint {
                                    found: "a non-finite number",
                                },
                                mk,
                                curve_expr.span,
                            ));
                            failed = true;
                            break;
                        }
                        Err(msg) => {
                            diagnostics.push(eval.error_diagnostic(
                                "E0302",
                                mk,
                                curve_expr.span,
                                msg,
                            ));
                            failed = true;
                            break;
                        }
                    }
                }
                if failed {
                    continue;
                }
                // Positions count from the start of each window the declaration
                // names: every occurrence of its section (and bar range), or the
                // start of the form.
                for window in &windows {
                    let base_tick = window.start;
                    let waypoints: Vec<(ScoreTick, f32, bool)> = points
                        .iter()
                        .map(|&(t, y)| (ScoreTick(base_tick.0 + t), y, ramp))
                        .collect();
                    let (Some(first), Some(last)) = (waypoints.first(), waypoints.last()) else {
                        continue;
                    };
                    automations.push(AutomationSegment {
                        target_node,
                        node_path: full_path.join("."),
                        param,
                        span: TickSpan {
                            start: first.0,
                            end: last.0,
                        },
                        from_value: first.1,
                        to_value: last.1,
                        smooth: is_smooth,
                        waypoints,
                    });
                }
            }
        }
    }

    // Lower `mute [targets...] during <window>` blackout declarations by splicing a
    // dedicated unity `fx.gain` mute stage (`{target}.mute`) right before each target's
    // output node (composing orthogonally with any existing `automate target.gain_db`).
    if !mute_decls.is_empty() {
        let mut windows_by_target: BTreeMap<String, Vec<MuteWindow>> = BTreeMap::new();
        for (mk, md) in mute_decls {
            let win_val = match eval.eval_in_module(mk, &md.window, &BTreeMap::new()) {
                Ok(v) => v,
                Err(msg) => {
                    diagnostics.push(Diagnostic {
                        code: "E0308".to_owned(),
                        severity: DiagnosticSeverity::Error,
                        file: mk.clone(),
                        span: md.window.span,
                        message: format!("error evaluating `mute` window: {msg}"),
                    });
                    continue;
                }
            };
            let parsed_windows = match parse_mute_windows(&win_val) {
                Ok(ws) => ws,
                Err(msg) => {
                    diagnostics.push(Diagnostic {
                        code: "E0308".to_owned(),
                        severity: DiagnosticSeverity::Error,
                        file: mk.clone(),
                        span: md.window.span,
                        message: msg,
                    });
                    continue;
                }
            };
            for target_segs in &md.targets {
                let target_name: String = target_segs
                    .iter()
                    .map(|i| i.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                if !track_out_nodes.contains_key(&target_name)
                    && !bus_out_nodes.contains_key(&target_name)
                {
                    let available_tracks: Vec<&str> =
                        track_out_nodes.keys().map(String::as_str).collect();
                    let available_buses: Vec<&str> =
                        bus_out_nodes.keys().map(String::as_str).collect();
                    diagnostics.push(Diagnostic {
                        code: "E0308".to_owned(),
                        severity: DiagnosticSeverity::Error,
                        file: mk.clone(),
                        span: md.span,
                        message: format!(
                            "unresolved `mute` target `{target_name}` (no declared track or bus with that name); available tracks: [{}]; available buses: [{}]",
                            available_tracks.join(", "),
                            available_buses.join(", ")
                        ),
                    });
                    continue;
                }
                windows_by_target
                    .entry(target_name)
                    .or_default()
                    .extend(parsed_windows.iter().copied());
            }
        }

        for (target_name, raw_windows) in windows_by_target {
            let merged = merge_mute_windows(raw_windows);
            if merged.is_empty() {
                continue;
            }
            let Some(&out_nid) = track_out_nodes
                .get(&target_name)
                .or_else(|| bus_out_nodes.get(&target_name))
            else {
                continue;
            };
            let mute_nid = alloc_node();
            devices.push(DeviceInstanceSpec {
                node_id: mute_nid,
                path: format!("{target_name}.mute"),
                spec: gain_spec.clone(),
                param_values: vec![(ParamIdx(0), 0.0), (ParamIdx(1), 0.0)],
                voice_mode: VoiceMode::Poly,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
            });
            // Splice `{target}.mute` directly upstream of `out_nid`: all non-sidechain
            // inputs feeding `out_nid` now enter `mute_nid`, which feeds `out_nid` at unity.
            for edge in &mut edges {
                if !edge.is_sidechain && edge.to == out_nid {
                    edge.to = mute_nid;
                }
            }
            edges.push(AudioEdge {
                from: mute_nid,
                to: out_nid,
                gain_db: 0.0,
                is_sidechain: false,
            });

            let waypoints = build_mute_waypoints(&merged);
            if let (Some(first), Some(last)) = (waypoints.first(), waypoints.last()) {
                automations.push(AutomationSegment {
                    target_node: mute_nid,
                    node_path: format!("{target_name}.mute.gain_db"),
                    param: ParamIdx(0),
                    span: TickSpan {
                        start: first.0,
                        end: last.0,
                    },
                    from_value: first.1,
                    to_value: last.1,
                    smooth: false,
                    waypoints,
                });
            }
        }
    }

    SessionTopology {
        piece_name,
        spine,
        devices,
        edges,
        tracks,
        buses,
        automations,
        gates,
    }
}

#[derive(Clone, Copy, Debug)]
struct MuteWindow {
    start_ticks: i64,
    end_ticks: i64,
    ramp_ticks: i64,
    floor_db: f32,
}

/// The spans an `automate` declaration covers: each occurrence of its section,
/// or the whole form when it names none, narrowed to its `[bars a..b]` (bar `b`
/// excluded). Bars come from the bar table, so they follow meter changes. An
/// unknown section, or bars that are empty, reversed or reach past the span,
/// is an error.
fn automation_windows(
    spine: &FormSpine,
    auto: &AutomateDecl,
) -> Result<Vec<TickSpan>, crate::eval::EvalErrorKind> {
    // (span, bar table, name used in diagnostics)
    let scopes: Vec<(TickSpan, Vec<Bar>, String)> = match &auto.section {
        Some(sr) => {
            let base_matches =
                |id: &str| id == sr.name || id.split('#').next() == Some(sr.name.as_str());
            let found: Vec<&SectionSpine> = spine
                .sections
                .iter()
                .filter(|s| match sr.occurrence {
                    Some(k) => s.id == format!("{}#{k}", sr.name),
                    None => base_matches(&s.id),
                })
                .collect();
            if found.is_empty() {
                let mut names: Vec<String> = spine.sections.iter().map(|s| s.id.clone()).collect();
                names.extend(
                    spine
                        .sections
                        .iter()
                        .filter_map(|s| s.id.split('#').next().map(str::to_owned)),
                );
                names.sort();
                names.dedup();
                let candidates =
                    crate::eval::nearest_names(&sr.display_key(), names.iter().map(String::as_str));
                return Err(crate::eval::EvalErrorKind::AutomationUnknownSection {
                    section: sr.display_key(),
                    candidates,
                });
            }
            found
                .into_iter()
                .map(|sec| (sec.span, sec.bars(), sec.id.clone()))
                .collect()
        }
        None => match (spine.sections.first(), spine.sections.last()) {
            (Some(first), Some(last)) => vec![(
                TickSpan {
                    start: first.span.start,
                    end: last.span.end,
                },
                // Bars count from the first bar after any pickup.
                spine
                    .sections
                    .iter()
                    .filter(|s| s.id != PICKUP_SECTION_ID)
                    .flat_map(|s| s.bars())
                    .collect(),
                "the form".to_owned(),
            )],
            _ => Vec::new(),
        },
    };
    let Some(bars) = &auto.bars else {
        return Ok(scopes.into_iter().map(|(span, _, _)| span).collect());
    };
    let mut windows = Vec::with_capacity(scopes.len());
    for (_, table, name) in scopes {
        let Some(window) = bar_window(&table, bars.start_bar, bars.end_bar) else {
            return Err(crate::eval::EvalErrorKind::AutomationBars {
                start: bars.start_bar,
                end: bars.end_bar,
                section: name,
                bars: table.len() as u32,
            });
        };
        windows.push(window);
    }
    Ok(windows)
}

/// Diagnostic for an `automate` right-hand side that evaluated to the wrong thing.
/// An `automate` aimed at a parameter that is fixed when its device is built
/// (`ParamSpec::automatable` is false): the automation could never sound.
/// Same code as automating a patch's compile-time parameter.
fn fixed_param_automation(
    file: &str,
    auto: &AutomateDecl,
    param: &str,
    device: &str,
) -> Diagnostic {
    let span = match (auto.target_path.first(), auto.target_path.last()) {
        (Some(first), Some(last)) => ByteSpan {
            start: first.span.start,
            end: last.span.end,
        },
        _ => auto.span,
    };
    Diagnostic {
        code: "E0244".to_owned(),
        severity: DiagnosticSeverity::Error,
        file: file.to_owned(),
        span,
        message: format!(
            "`{param}` of `{device}` is fixed when the device is built and cannot be automated; set it where the device is declared"
        ),
    }
}

/// The error diagnostic for `kind` at `span` in `file`.
fn automation_diagnostic(
    kind: crate::eval::EvalErrorKind,
    file: &str,
    span: ByteSpan,
) -> Diagnostic {
    Diagnostic {
        code: kind.code().unwrap_or("E0302").to_owned(),
        severity: DiagnosticSeverity::Error,
        file: file.to_owned(),
        span,
        message: kind.message(),
    }
}

fn parse_one_mute_window(val: &Value) -> Result<MuteWindow, String> {
    let default_ramp = (0.08 * CANONICAL_PPQ as f64).round() as i64;
    let default_floor = -76.0_f32;
    match val {
        Value::Record(r) => {
            let start = r
                .get("start")
                .and_then(Value::as_ticks)
                .ok_or_else(|| "`mute` window record is missing `start`".to_owned())?;
            let end = r
                .get("end")
                .and_then(Value::as_ticks)
                .ok_or_else(|| "`mute` window record is missing `end`".to_owned())?;
            let ramp = r
                .get("ramp")
                .and_then(Value::as_ticks)
                .unwrap_or(default_ramp)
                .max(0);
            let floor_db = r
                .get("floor_db")
                .or_else(|| r.get("floor"))
                .and_then(Value::as_f64)
                .unwrap_or(default_floor as f64) as f32;
            Ok(MuteWindow {
                start_ticks: start.max(0),
                end_ticks: end.max(start.max(0)),
                ramp_ticks: ramp,
                floor_db,
            })
        }
        Value::List(xs) if xs.len() == 2 => {
            let start = xs[0]
                .as_ticks()
                .ok_or_else(|| "`mute` window tuple start must be a beat position".to_owned())?;
            let end = xs[1]
                .as_ticks()
                .ok_or_else(|| "`mute` window tuple end must be a beat position".to_owned())?;
            Ok(MuteWindow {
                start_ticks: start.max(0),
                end_ticks: end.max(start.max(0)),
                ramp_ticks: default_ramp,
                floor_db: default_floor,
            })
        }
        other => Err(format!(
            "`mute ... during ...` expects `(start, end)`, `window(start, end, ...)`, or a list of windows (got `{other:?}`)"
        )),
    }
}

fn parse_mute_windows(val: &Value) -> Result<Vec<MuteWindow>, String> {
    match val {
        Value::Record(_) => Ok(vec![parse_one_mute_window(val)?]),
        Value::List(xs) => {
            if xs.is_empty() {
                return Ok(Vec::new());
            }
            // Disambiguate `(start, end)` pair of numbers vs list of window records/pairs.
            if xs.len() == 2
                && matches!(xs[0], Value::Num { .. })
                && matches!(xs[1], Value::Num { .. })
            {
                return Ok(vec![parse_one_mute_window(val)?]);
            }
            let mut out = Vec::with_capacity(xs.len());
            for x in xs.iter() {
                out.push(parse_one_mute_window(x)?);
            }
            Ok(out)
        }
        other => Err(format!(
            "`mute ... during ...` expects `(start, end)`, `window(start, end, ...)`, or a list of windows (got `{other:?}`)"
        )),
    }
}

fn merge_mute_windows(mut windows: Vec<MuteWindow>) -> Vec<MuteWindow> {
    windows.retain(|w| w.end_ticks > w.start_ticks);
    if windows.is_empty() {
        return Vec::new();
    }
    windows.sort_by_key(|w| (w.start_ticks, w.end_ticks));
    let mut merged: Vec<MuteWindow> = Vec::with_capacity(windows.len());
    for w in windows {
        if let Some(last) = merged.last_mut()
            && w.start_ticks <= last.end_ticks
        {
            last.end_ticks = last.end_ticks.max(w.end_ticks);
            last.floor_db = last.floor_db.min(w.floor_db);
            last.ramp_ticks = last.ramp_ticks.min(w.ramp_ticks);
        } else {
            merged.push(w);
        }
    }
    merged
}

fn build_mute_waypoints(windows: &[MuteWindow]) -> Vec<(ScoreTick, f32, bool)> {
    let mut pts: Vec<(ScoreTick, f32, bool)> = Vec::new();
    if let Some(first) = windows.first()
        && first.start_ticks > 0
    {
        pts.push((ScoreTick::ZERO, 0.0, true));
    }
    for w in windows {
        let dur = (w.end_ticks - w.start_ticks).max(0);
        if dur == 0 {
            continue;
        }
        let r = w.ramp_ticks.min(dur / 2);
        if r > 0 {
            pts.push((ScoreTick(w.start_ticks), 0.0, true));
            pts.push((ScoreTick(w.start_ticks + r), w.floor_db, true));
            if w.end_ticks - r > w.start_ticks + r {
                pts.push((ScoreTick(w.end_ticks - r), w.floor_db, true));
            }
            pts.push((ScoreTick(w.end_ticks), 0.0, true));
        } else {
            pts.push((ScoreTick(w.start_ticks), w.floor_db, false));
            pts.push((ScoreTick(w.end_ticks), 0.0, false));
        }
    }
    pts
}

/// Splits a kit track's compiled `PartScore` deterministically by pad `midi_note` and
/// applies cross-pad `choke_group` truncation at compile time: whenever note B in the same
/// `choke_group` starts at tick `t_b > t_a` while note A is still sounding, A's duration is
/// clamped to `t_b - t_a`.
fn split_kit_part_by_pads(
    track_name: &str,
    source_part: &PartScore,
    source_perf: Option<&PartPerformanceData>,
    pads: &[KitPadVal],
    parts: &mut BTreeMap<String, PartScore>,
    part_performance: &mut BTreeMap<String, PartPerformanceData>,
    part_voice_modes: &mut BTreeMap<String, VoiceMode>,
) {
    struct PadNoteItem {
        pad_idx: usize,
        choke_group: Option<u8>,
        voicing_id: DefId,
        at: ScoreTick,
        dur: ScoreTick,
        gate: f32,
        strum: Option<(StrumDirection, Seconds)>,
        tone: ToneAtom,
    }

    let mut midi_to_pads: BTreeMap<u8, Vec<usize>> = BTreeMap::new();
    for (idx, pad) in pads.iter().enumerate() {
        midi_to_pads.entry(pad.midi_note).or_default().push(idx);
    }

    let mut items: Vec<PadNoteItem> = Vec::new();
    for ev in &source_part.events {
        let ScoreEvent::Voicing {
            voicing_id,
            at,
            dur,
            tones,
            strum,
            gate,
        } = ev;
        for tone in tones {
            let midi = match tone.pitch {
                PitchSpec::Midi(m) => m.round().clamp(0.0, 127.0) as u8,
                PitchSpec::ChordDegree { .. } | PitchSpec::Degree { .. } => continue,
            };
            if let Some(pad_indices) = midi_to_pads.get(&midi) {
                for &pad_idx in pad_indices {
                    items.push(PadNoteItem {
                        pad_idx,
                        choke_group: pads[pad_idx].choke_group,
                        voicing_id: *voicing_id,
                        at: *at,
                        dur: *dur,
                        gate: *gate,
                        strum: *strum,
                        tone: tone.clone(),
                    });
                }
            }
        }
    }

    // Collect sorted unique onset ticks per choke group for deterministic cross-pad truncation.
    let mut choke_onsets: BTreeMap<u8, Vec<ScoreTick>> = BTreeMap::new();
    for it in &items {
        if let Some(cg) = it.choke_group {
            choke_onsets.entry(cg).or_default().push(it.at);
        }
    }
    for onsets in choke_onsets.values_mut() {
        onsets.sort();
        onsets.dedup();
    }

    for it in &mut items {
        if let Some(cg) = it.choke_group
            && let Some(onsets) = choke_onsets.get(&cg)
        {
            let next_pos = onsets.partition_point(|&t| t <= it.at);
            if let Some(&t_b) = onsets.get(next_pos)
                && it.at.0 + it.dur.0 > t_b.0
            {
                it.dur = ScoreTick((t_b.0 - it.at.0).max(1));
                if it.gate > 1.0 {
                    it.gate = 1.0;
                }
            }
        }
    }

    let mut per_pad_events: Vec<Vec<ScoreEvent>> = vec![Vec::new(); pads.len()];
    let mut per_pad_def_ids: Vec<BTreeSet<DefId>> = vec![BTreeSet::new(); pads.len()];
    for it in items {
        per_pad_def_ids[it.pad_idx].insert(it.tone.id);
        per_pad_events[it.pad_idx].push(ScoreEvent::Voicing {
            voicing_id: it.voicing_id,
            at: it.at,
            dur: it.dur,
            tones: vec![it.tone],
            strum: it.strum,
            gate: it.gate,
        });
    }

    for (idx, pad) in pads.iter().enumerate() {
        let pad_part_id = format!("{track_name}.{}", pad.name);
        let mut evs = std::mem::take(&mut per_pad_events[idx]);
        evs.sort_by_key(|ev| match ev {
            ScoreEvent::Voicing { at, .. } => *at,
        });
        parts.insert(
            pad_part_id.clone(),
            PartScore {
                part_id: pad_part_id.clone(),
                events: evs,
                syllables: Vec::new(),
            },
        );
        if let Some(perf) = source_perf {
            let def_ids = &per_pad_def_ids[idx];
            let tone_meta = perf
                .tone_meta
                .iter()
                .filter(|(k, _)| def_ids.contains(k))
                .map(|(k, v)| (*k, v.clone()))
                .collect();
            part_performance.insert(
                pad_part_id.clone(),
                PartPerformanceData {
                    modifiers: perf.modifiers.clone(),
                    scopes: perf.scopes.clone(),
                    tone_meta,
                    gestures: perf.gestures.clone(),
                    sources: perf.sources.clone(),
                },
            );
        }
        part_voice_modes.insert(pad_part_id, VoiceMode::Poly);
    }
}

fn eval_track_device(
    mod_key: &str,
    expr: &Expr,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> (DeviceVal, Option<VocalSynthOptions>) {
    let mut dev = eval_device_value(mod_key, expr, eval, diagnostics);
    if let Err(msg) = eval.check_device_role(&dev, crate::eval::DeviceRole::Instrument) {
        diagnostics.push(eval.error_diagnostic("E0351", mod_key, expr.span, msg));
    }
    let vocal_opt = dev.vocal_opts.take();
    (dev, vocal_opt)
}

fn eval_device_value(
    mod_key: &str,
    expr: &Expr,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> DeviceVal {
    match eval.eval_in_module(mod_key, expr, &BTreeMap::new()) {
        Ok(Value::Device(d)) => Rc::unwrap_or_clone(d),
        Ok(Value::PatchRef { name, compiled, .. }) => {
            DeviceVal::from_compiled_patch(name, Rc::unwrap_or_clone(compiled))
        }
        Err(msg) => {
            diagnostics.push(eval.error_diagnostic("E0302", mod_key, expr.span, msg));
            let spec = eval.builtins["synth.studio"].clone();
            let param_values = spec
                .params
                .iter()
                .map(|p| (p.index, p.default_value))
                .collect();
            DeviceVal {
                short_name: "studio".to_owned(),
                spec,
                param_values,
                voice_mode: None,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
                sidechain: None,
                kit_pads: None,
                vocal_opts: None,
            }
        }
        _ => {
            let spec = eval.builtins["synth.studio"].clone();
            let param_values = spec
                .params
                .iter()
                .map(|p| (p.index, p.default_value))
                .collect();
            DeviceVal {
                short_name: "studio".to_owned(),
                spec,
                param_values,
                voice_mode: None,
                patch: None,
                asset_path: None,
                plugin_bundle_id: None,
                extra: None,
                sidechain: None,
                kit_pads: None,
                vocal_opts: None,
            }
        }
    }
}

/// Evaluates a routing expression (`pan`, `sends`), reporting a failure
/// instead of dropping it.
fn eval_or_report(
    mod_key: &str,
    expr: &Expr,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<Value> {
    match eval.eval_in_module(mod_key, expr, &BTreeMap::new()) {
        Ok(v) => Some(v),
        Err(msg) => {
            diagnostics.push(eval.error_diagnostic("E0302", mod_key, expr.span, msg));
            None
        }
    }
}

/// Evaluates a track or bus `@` fader to dB; an absent fader is unity.
fn eval_fader_db(
    mod_key: &str,
    expr: Option<&Expr>,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> f32 {
    let Some(expr) = expr else {
        return 0.0;
    };
    let (code, message) = match eval.eval_in_module(mod_key, expr, &BTreeMap::new()) {
        Ok(Value::Num {
            value,
            dim: DimHint::Db | DimHint::None,
        }) if (value as f32).is_finite() => return value as f32,
        Ok(_) => (
            "E0309",
            "fader after `@` must evaluate to a finite level in dB".to_owned(),
        ),
        Err(msg) => {
            diagnostics.push(eval.error_diagnostic("E0302", mod_key, expr.span, msg));
            return 0.0;
        }
    };
    diagnostics.push(Diagnostic {
        code: code.to_owned(),
        severity: DiagnosticSeverity::Error,
        file: mod_key.to_owned(),
        span: expr.span,
        message,
    });
    0.0
}

/// The `pan` of track or bus `owner`: see [`Evaluator::pan_value`]. An
/// error is reported at the expression and the fader stays centred.
fn eval_fader_pan(
    mod_key: &str,
    owner: &str,
    expr: Option<&Expr>,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> f32 {
    let Some(expr) = expr else {
        return 0.0;
    };
    let pan = eval
        .eval_in_module(mod_key, expr, &BTreeMap::new())
        .and_then(|v| eval.pan_value(owner, "pan", &v));
    match pan {
        Ok(pan) => pan,
        Err(msg) => {
            diagnostics.push(eval.error_diagnostic("E0302", mod_key, expr.span, msg));
            0.0
        }
    }
}

fn eval_fx_chain_values(
    mod_key: &str,
    expr: &Expr,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<DeviceVal> {
    let mut out = Vec::new();
    match eval.eval_in_module(mod_key, expr, &BTreeMap::new()) {
        Ok(v) => {
            collect_fx_values(v, &mut out);
            for dev in &out {
                if let Err(msg) = eval.check_device_role(dev, crate::eval::DeviceRole::Effect) {
                    diagnostics.push(eval.error_diagnostic("E0351", mod_key, expr.span, msg));
                }
            }
        }
        Err(msg) => {
            diagnostics.push(eval.error_diagnostic("E0302", mod_key, expr.span, msg));
        }
    }
    out
}

fn collect_fx_values(val: Value, out: &mut Vec<DeviceVal>) {
    match val {
        Value::Device(d) => out.push(Rc::unwrap_or_clone(d)),
        Value::PatchRef { name, compiled, .. } => {
            out.push(DeviceVal::from_compiled_patch(
                name,
                Rc::unwrap_or_clone(compiled),
            ));
        }
        Value::List(xs) => {
            for x in xs.iter() {
                collect_fx_values(x.clone(), out);
            }
        }
        _ => {}
    }
}

fn parse_send_routes(val: Value) -> Vec<SendRoute> {
    let mut out = Vec::new();
    match val {
        Value::Record(map) => {
            for (bus_id, v) in map.iter() {
                match v {
                    Value::Num { value, .. } => out.push(SendRoute {
                        bus_id: bus_id.clone(),
                        gain_db: *value as f32,
                        pre_fader: false,
                    }),
                    Value::Record(r) => {
                        let gain_db = r
                            .get("gain_db")
                            .or_else(|| r.get("gain"))
                            .and_then(Value::as_f64)
                            .unwrap_or(-12.0) as f32;
                        let pre_fader = r
                            .get("pre_fader")
                            .or_else(|| r.get("pre"))
                            .is_some_and(Value::as_bool);
                        out.push(SendRoute {
                            bus_id: bus_id.clone(),
                            gain_db,
                            pre_fader,
                        });
                    }
                    _ => {}
                }
            }
        }
        Value::List(xs) => {
            for x in xs.iter() {
                if let Value::Record(r) = x {
                    if let Some(bus_id) = r
                        .get("bus")
                        .or_else(|| r.get("bus_id"))
                        .and_then(Value::as_str)
                    {
                        let gain_db = r
                            .get("gain_db")
                            .or_else(|| r.get("gain"))
                            .and_then(Value::as_f64)
                            .unwrap_or(-12.0) as f32;
                        let pre_fader = r
                            .get("pre_fader")
                            .or_else(|| r.get("pre"))
                            .is_some_and(Value::as_bool);
                        out.push(SendRoute {
                            bus_id: bus_id.to_owned(),
                            gain_db,
                            pre_fader,
                        });
                    }
                }
            }
        }
        _ => {}
    }
    out
}

fn io_diag(path: &Path, message: String) -> Diagnostic {
    Diagnostic {
        code: "E0300".to_owned(),
        severity: DiagnosticSeverity::Error,
        file: path.to_string_lossy().to_string(),
        span: ByteSpan { start: 0, end: 0 },
        message,
    }
}

#[cfg(test)]
mod vocal_wiring_tests {
    use super::*;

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
                .any(|d| d.code == "E0302" && d.message.contains("nonexistent")),
            "expected E0302 mentioning `nonexistent`, got {err:?}"
        );
    }
}
