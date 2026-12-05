//! Spine-first workspace loader and Layer `S` (`FormSpine`, `PartScore`, `SessionTopology`) compiler
//! backed by the pure functional `.mz` evaluator and qualified module loader.

use crate::eval::{
    ClosureBody, CurveInterp, CurveVal, DeviceVal, DimHint, Evaluator, KitPadSourceVal, KitPadVal,
    PatternNote, PatternVal, Value, default_drum_midi, literal_bar_ticks, record_to_sample_zone,
    resolve_param_idx,
};
use crate::binding::{
    BindIssue, Binding, DeclKind, DepGraph, FreeVars, ModuleInput, Needs, NodeKey, PartRole,
    Scopes, UseEdge, nearest, value_kind,
};
use crate::lyrics::{LyricMismatch, align_lyrics};
use crate::perf_meta::{
    CheckAssertionResult, PartPerformanceData, PerformModifier, ScoreGesture, TonePerformanceMeta,
    articulation_effect,
};
use crate::{PartScore, PitchSpec, ScoreEvent, ToneAtom};
use muz_sema::{
    CompiledPatch, DimType, ModuleAnalysis, PatchExternData, QueryDb, builtin_device_specs,
    compile_patch_with_extern, normalize_unit_value,
};
use muz_syntax::*;
use muz_types::{
    AudioEdge, AutomationSegment, BusBinding, ByteSpan, CANONICAL_PPQ, ChordSpec, DefId,
    DeviceCategory, DeviceInstanceSpec, DeviceSpec, Diagnostic, DiagnosticSeverity, FormSpine,
    GateDecl as TypeGateDecl, GateRule, KeySignature, LocalTonalScope, Meter, NodeId, ParamIdx,
    ScoreTick, Seconds, SectionSpine, SendRoute, SessionTopology, StrumDirection, TempoCurve,
    TickSpan, TieFrom, TrackBinding, VoiceMode,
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
    pub query_db: QueryDb,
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
    )
}

/// Compiles an in-memory `.mz` source string directly into a `CompiledWorkspace`.
pub fn compile_source_str(file: &str, src: &str) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let pb = PathBuf::from(file);
    let root_dir = pb
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let mut sources = BTreeMap::new();
    sources.insert(pb.clone(), src.to_owned());
    compile_loaded_sources(root_dir, pb.clone(), vec![pb], sources)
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
    compile_loaded_sources_with_imports(
        root_dir,
        target_path,
        loaded_files,
        sources,
        BTreeMap::new(),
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

fn compile_loaded_sources_with_imports(
    root_dir: PathBuf,
    target_path: PathBuf,
    loaded_files: Vec<PathBuf>,
    sources: BTreeMap<PathBuf, String>,
    import_map: BTreeMap<(PathBuf, String), PathBuf>,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let pass = |main_bars: Option<u32>| {
        compile_pass(
            &root_dir,
            &target_path,
            &loaded_files,
            &sources,
            &import_map,
            main_bars,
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
            Binding::Import { origin } if only.is_none_or(|o| o == origin) => eval
                .modules
                .get(origin)
                .and_then(|m| m.get(name))
                .cloned(),
            Binding::Own {
                kind: DeclKind::Alias,
                target: Some(target),
                ..
            } if only.is_none_or(|o| o == target) => {
                Some(module_alias_value(eval, scopes, target))
            }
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

/// Sections an `automate` declaration names; without one, the first section.
fn automation_sections(
    spine: &FormSpine,
    sr: Option<&SectionRef>,
    mod_key: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<SectionSpine> {
    match sr {
        None => spine.sections.first().cloned().into_iter().collect(),
        Some(sr) => resolve_section_ref(spine, sr).unwrap_or_else(|issue| {
            push_unique(diagnostics, issue.diagnostic(mod_key, sr.span));
            Vec::new()
        }),
    }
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

fn gesture_at(g: &ScoreGesture) -> ScoreTick {
    match g {
        ScoreGesture::ControlChange { at, .. }
        | ScoreGesture::PitchBend { at, .. }
        | ScoreGesture::Keyswitch { at, .. } => *at,
    }
}

fn gesture_at_mut(g: &mut ScoreGesture) -> &mut ScoreTick {
    match g {
        ScoreGesture::ControlChange { at, .. }
        | ScoreGesture::PitchBend { at, .. }
        | ScoreGesture::Keyswitch { at, .. } => at,
    }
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

/// Mutable state shared by every part declaration and override while lowering.
struct PartLowering {
    parts: BTreeMap<String, PartScore>,
    part_performance: BTreeMap<String, PartPerformanceData>,
    part_patterns: BTreeMap<String, PatternVal>,
    part_section_voice_modes: BTreeMap<String, Vec<SectionVoiceMode>>,
    next_def_id: u64,
    /// Where the written music ends; sizes a piece without `form`.
    written_end: ScoreTick,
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

#[allow(clippy::too_many_arguments)]
fn lower_part_decl(
    state: &mut PartLowering,
    mod_key: &str,
    p: &PartDecl,
    secs: &[SectionSpine],
    levels: &BTreeMap<String, u8>,
    open_end: bool,
    spine: &FormSpine,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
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

    if let Some(pat_expr) = &p.pattern_expr {
        match eval.eval_in_module(mod_key, pat_expr, &BTreeMap::new()) {
            Ok(Value::Pattern(pat)) => {
                // Where the pattern is placed: the start of every section
                // occurrence the declaration owns, or once across the form.
                let mut places: Vec<(TickSpan, String)> = Vec::new();
                if p.section.is_some() {
                    for sec in secs {
                        if !levels.get(&sec.id).is_some_and(|l| *l > level) {
                            places.push((sec.span, format!("section `{}`", sec.id)));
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
                    ));
                }
                let mut sec_opts = VocalSynthOptions::default();
                for m in &pat.modifiers {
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
                // Modifiers belong to the declaration, not to each placement.
                perf_entry.modifiers.extend(pat.modifiers.clone());
                let mut first_place = true;
                for (span, place) in places {
                    let offset = span.start;
                    let (evs, mut metas, gestures) =
                        lower_pattern_to_events(&pat, offset, &mut state.next_def_id);
                    let mut dropped = false;
                    for ev in evs {
                        let ScoreEvent::Voicing { at, tones, .. } = &ev;
                        if *at >= span.end {
                            dropped = true;
                            for t in tones {
                                metas.remove(&t.id);
                            }
                        } else if !outranked(*at) {
                            entry.events.push(ev);
                        }
                    }
                    if dropped {
                        let bar = spine
                            .meter_at(&p.name.name, offset)
                            .unwrap_or(Meter { beats: 4, unit: 4 })
                            .bar_ticks()
                            .0
                            .max(1);
                        let bars = |ticks: i64| ((ticks.max(0) + bar - 1) / bar) as u32;
                        let issue = BindIssue::MusicPastSection {
                            part: p.name.name.clone(),
                            place,
                            written_bars: bars(pat.span_ticks),
                            place_bars: bars(span.end.0 - span.start.0),
                            notes_lost: true,
                        };
                        report(issue, mod_key, pat_expr.span, diagnostics, eval);
                    }
                    perf_entry.tone_meta.extend(metas);
                    perf_entry.gestures.extend(
                        gestures
                            .into_iter()
                            .filter(|g| gesture_at(g) < span.end),
                    );
                    state.written_end = state
                        .written_end
                        .max(ScoreTick(offset.0 + pat.span_ticks));

                    let mut shifted_pat = (*pat).clone();
                    if !first_place {
                        shifted_pat.modifiers.clear();
                    }
                    first_place = false;
                    for n in &mut shifted_pat.notes {
                        n.at_ticks += offset.0;
                    }
                    shifted_pat.notes.retain(|n| {
                        n.at_ticks < span.end.0 && !outranked(ScoreTick(n.at_ticks))
                    });
                    for g in &mut shifted_pat.gestures {
                        *gesture_at_mut(g) = ScoreTick(gesture_at(g).0 + offset.0);
                    }
                    shifted_pat.gestures.retain(|g| gesture_at(g) < span.end);
                    merge_part_pattern(&mut state.part_patterns, &p.name.name, shifted_pat);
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
                diagnostics.push(Diagnostic {
                    code: "E0303".to_owned(),
                    severity: DiagnosticSeverity::Error,
                    file: mod_key.to_owned(),
                    span: pat_expr.span,
                    message: msg,
                });
            }
        }
        return;
    }

    // Spans this declaration is lowered into, with the sections each covers.
    let mut chunks: Vec<(TickSpan, Vec<&SectionSpine>, String)> = Vec::new();
    if p.section.is_none() {
        // A block without `in` runs through the whole form.
        if let (Some(first), Some(last)) = (spine.sections.first(), spine.sections.last()) {
            let span = TickSpan {
                start: first.span.start,
                end: last.span.end,
            };
            chunks.push((span, spine.sections.iter().collect(), "the form".to_owned()));
        }
    } else {
        for sec in secs {
            if levels.get(&sec.id).is_some_and(|l| *l > level) {
                continue;
            }
            chunks.push((sec.span, vec![sec], format!("section `{}`", sec.id)));
        }
    }
    for (span, covered, place) in chunks {
        let local_meter = spine
            .meter_at(&p.name.name, span.start)
            .or(covered.first().map(|s| s.meter))
            .unwrap_or(Meter { beats: 4, unit: 4 });
        let mut written = span.start;
        let (evs, syls, perf_chunk, mut pat_chunk, sec_opts) = lower_part_body(
            &p.name.name,
            &p.body,
            span.start,
            if open_end { OPEN_END } else { span.end },
            local_meter,
            spine,
            mod_key,
            eval,
            &mut state.next_def_id,
            &place,
            diagnostics,
            &mut written,
        );
        state.written_end = state.written_end.max(written);
        for sec in covered {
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
        entry.events.extend(evs.into_iter().filter(|ev| {
            let ScoreEvent::Voicing { at, .. } = ev;
            !outranked(*at)
        }));
        entry
            .syllables
            .extend(syls.into_iter().filter(|s| !outranked(s.span.start)));
        perf_entry.modifiers.extend(perf_chunk.modifiers);
        perf_entry.tone_meta.extend(perf_chunk.tone_meta);
        perf_entry.gestures.extend(perf_chunk.gestures);
        pat_chunk
            .notes
            .retain(|n| !outranked(ScoreTick(n.at_ticks)));
        merge_part_pattern(&mut state.part_patterns, &p.name.name, pat_chunk);
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_override(
    state: &mut PartLowering,
    mod_key: &str,
    ov: &OverrideDecl,
    step: &OverrideStep,
    part_voice_modes: &BTreeMap<String, VoiceMode>,
    spine: &FormSpine,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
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
    let local_meter = spine
        .meter_at(&ov.part.name, win_start)
        .unwrap_or(sec.meter);
    let mut written = win_start;
    let (evs, syls, perf_chunk, ov_pat_chunk, ov_opts) = lower_part_body(
        &ov.part.name,
        &ov.body,
        win_start,
        win_end,
        local_meter,
        spine,
        mod_key,
        eval,
        &mut state.next_def_id,
        &step.place,
        diagnostics,
        &mut written,
    );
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
    entry.events.extend(evs);
    perf_entry.modifiers.extend(perf_chunk.modifiers);
    perf_entry.tone_meta.extend(perf_chunk.tone_meta);
    perf_entry.gestures.extend(perf_chunk.gestures);
    if !syls.is_empty() {
        entry
            .syllables
            .retain(|s| s.span.start < win_start || s.span.start >= win_end);
        entry.syllables.extend(syls);
    }
    let pv_entry = state.part_patterns.entry(ov.part.name.clone()).or_default();
    pv_entry
        .notes
        .retain(|n| n.at_ticks < win_start.0 || n.at_ticks >= win_end.0);
    pv_entry.notes.extend(ov_pat_chunk.notes);
    pv_entry.notes.sort_by_key(|n| n.at_ticks);
    pv_entry.gestures.extend(ov_pat_chunk.gestures);
    pv_entry.recompute_span();
}

fn compile_pass(
    root_dir: &Path,
    target_path: &Path,
    loaded_files: &[PathBuf],
    sources: &BTreeMap<PathBuf, String>,
    import_map: &BTreeMap<(PathBuf, String), PathBuf>,
    main_bars: Option<u32>,
) -> Result<PassOutcome, Vec<Diagnostic>> {
    let mut query_db = QueryDb::new();
    let mut diagnostics = Vec::new();
    let mut analyses: Vec<(PathBuf, ModuleAnalysis)> = Vec::with_capacity(loaded_files.len());
    let mut patches: BTreeMap<String, CompiledPatch> = BTreeMap::new();
    let mut assets: BTreeMap<String, String> = BTreeMap::new();

    for path in loaded_files {
        let src = sources.get(path).map(String::as_str).unwrap_or("");
        let key = path.to_string_lossy().to_string();
        let analysis = query_db.set_source(&key, src).clone();
        diagnostics.extend(analysis.diagnostics.clone());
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
    let mut key_decl: Option<KeyDecl> = None;
    let mut form_decl: Option<FormDecl> = None;
    let mut harmonies: Vec<(String, HarmonyDecl)> = Vec::new();
    let mut part_decls: Vec<(String, PartDecl)> = Vec::new();
    let mut override_decls: Vec<(String, OverrideDecl)> = Vec::new();
    let mut track_decls: Vec<(String, TrackDecl)> = Vec::new();
    let mut bus_decls: Vec<(String, BusDecl)> = Vec::new();
    let mut automate_decls: Vec<(String, AutomateDecl)> = Vec::new();
    let mut mute_decls: Vec<(String, MuteDecl)> = Vec::new();
    let mut check_decls: Vec<(String, CheckDecl)> = Vec::new();

    for (path, analysis) in &analyses {
        let mod_key = path.to_string_lossy().to_string();
        for item in &analysis.ast.items {
            if item_is_pub(item) {
                diagnostics.push(BindIssue::PubRemoved.diagnostic(&mod_key, item.span()));
            }
            match item {
                Item::Piece(p) => piece_name = p.name.name.clone(),
                Item::Pickup(p) => pickup_decl = Some((mod_key.clone(), p.clone())),
                Item::Tail(t) => tail_decl = Some((mod_key.clone(), t.clone())),
                Item::Meter(m) => meter_decl = Some((mod_key.clone(), m.clone())),
                Item::Tempo(t) => tempo_decl = Some((mod_key.clone(), t.clone())),
                Item::Key(k) => key_decl = Some(k.clone()),
                Item::Form(f) => form_decl = Some(f.clone()),
                Item::Harmony(h) => harmonies.push((mod_key.clone(), h.clone())),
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
    let partial_project = spine_index.is_some() && !target_path.is_dir() && target_path != spine_path;
    let module_inputs: Vec<ModuleInput<'_>> = analyses
        .iter()
        .enumerate()
        .map(|(i, (_, analysis))| {
            let is_project = !library.contains(&module_keys[i]);
            let sees_spine = spine_index
                .is_some_and(|si| is_project && si < i && !spine_deps.contains(&i));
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
    let declared_meters = eval
        .spine
        .iter()
        .flat_map(|spine| &spine.sections)
        .flat_map(|s| std::iter::once(s.meter).chain(s.meter_changes.iter().map(|&(_, m)| m)))
        .chain(part_decls.iter().filter_map(|(_, p)| p.body.local_meter))
        .chain([eval.default_meter]);
    eval.declared_bar_ticks = declared_meters.map(|m| m.bar_ticks().0).collect();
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
                let closure = Value::closure(
                    fd.params.clone(),
                    ClosureBody::Block {
                        stmts: fd.body.clone(),
                        tail: fd.tail.clone(),
                    },
                    BTreeMap::new(),
                    mod_key.clone(),
                );
                eval.module_env_mut(&mod_key)
                    .insert(fd.name.name.clone(), closure);
            }
        }

        // Pre-bind preliminary patches from `analysis` so forward references work, then
        // evaluate `let` and `patch` declarations in source order so `patch` sees earlier
        // `let` extern tables/zones AND later `let`s (like `kit({ kick: kick_patch() })`)
        // see compiled `patch`es in the same file!
        for (pname, compiled) in &analysis.patches {
            eval.module_env_mut(&mod_key).insert(
                pname.clone(),
                Value::PatchRef {
                    name: pname.clone(),
                    compiled: Rc::new(compiled.clone()),
                },
            );
        }

        let mut deferred_patches: Vec<&PatchDecl> = Vec::new();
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
            match eval.eval_expr(&ld.value, &BTreeMap::new()) {
                Ok(v) => {
                    eval.module_env_mut(&mod_key)
                        .insert(ld.name.name.clone(), v);
                    evaluated.insert(ld.name.name.clone());
                }
                Err(msg) => {
                    failed.insert(key);
                    diagnostics.push(Diagnostic {
                        code: "E0302".to_owned(),
                        severity: DiagnosticSeverity::Error,
                        file: mod_key.clone(),
                        span: ld.span,
                        message: msg,
                    });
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
                    let (mod_consts, mod_extern) = extract_patch_extern_data(
                        eval.modules.get(&mod_key),
                        &BTreeMap::new(),
                    );
                    let mut patch_diags = Vec::new();
                    let compiled = compile_patch_with_extern(
                        &mod_key,
                        pd,
                        &mod_asset_names,
                        &mod_consts,
                        &mod_extern,
                        &mut patch_diags,
                    );
                    if !patch_diags.is_empty() {
                        deferred_patches.push(pd);
                    }
                    let final_patch = if patch_diags.is_empty() {
                        compiled
                    } else {
                        analysis
                            .patches
                            .get(&pd.name.name)
                            .cloned()
                            .unwrap_or(compiled)
                    };
                    patches.insert(pd.name.name.clone(), final_patch.clone());
                    eval.module_env_mut(&mod_key).insert(
                        pd.name.name.clone(),
                        Value::PatchRef {
                            name: pd.name.name.clone(),
                            compiled: Rc::new(final_patch),
                        },
                    );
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

        // Recompile any `patch` that referenced a `let` declared later in the same module.
        if !deferred_patches.is_empty() {
            let (mod_consts, mod_extern) =
                extract_patch_extern_data(eval.modules.get(&mod_key), &BTreeMap::new());
            for pd in deferred_patches {
                let mut patch_diags = Vec::new();
                let compiled = compile_patch_with_extern(
                    &mod_key,
                    pd,
                    &mod_asset_names,
                    &mod_consts,
                    &mod_extern,
                    &mut patch_diags,
                );
                let final_patch = if patch_diags.is_empty() {
                    compiled
                } else {
                    analysis
                        .patches
                        .get(&pd.name.name)
                        .cloned()
                        .unwrap_or(compiled)
                };
                patches.insert(pd.name.name.clone(), final_patch.clone());
                eval.module_env_mut(&mod_key).insert(
                    pd.name.name.clone(),
                    Value::PatchRef {
                        name: pd.name.name.clone(),
                        compiled: Rc::new(final_patch),
                    },
                );
            }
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

    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }

    // Phase 3: Finalize `FormSpine` now that all module `let`/`fn` declarations are bound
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
    if !diagnostics.is_empty() {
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
        }
        if p.body.local_meter.is_some() || p.body.local_harmony.is_some() {
            for sec in &secs {
                let local_meter = p.body.local_meter;
                let bar_ticks = local_meter.unwrap_or(sec.meter).bar_ticks();
                let local_harmony = if let Some((bars, rep)) = &p.body.local_harmony {
                    lower_harmony_for_span(
                        bars,
                        *rep,
                        sec.span,
                        bar_ticks,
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
            let bar_ticks = spine
                .meter_at(&ov.part.name, sec.span.start)
                .unwrap_or(sec.meter)
                .bar_ticks()
                .0
                .max(1);
            let section_bars = ((sec.span.end.0 - sec.span.start.0 + bar_ticks - 1) / bar_ticks) as u32;
            let (window, place) = match &ov.bars {
                Some(r) => {
                    if r.start_bar < 1 || r.end_bar <= r.start_bar || r.end_bar - 1 > section_bars
                    {
                        push_unique(
                            &mut diagnostics,
                            BindIssue::BadBarRange {
                                start_bar: r.start_bar,
                                end_bar: r.end_bar,
                                section: sec.id.clone(),
                                section_bars,
                            }
                            .diagnostic(mod_key, r.span),
                        );
                        continue;
                    }
                    let start = sec.span.start.0 + (r.start_bar as i64 - 1) * bar_ticks;
                    let end = sec.span.start.0 + (r.end_bar as i64 - 1) * bar_ticks;
                    (
                        TickSpan {
                            start: ScoreTick(start),
                            end: ScoreTick(end.min(sec.span.end.0)),
                        },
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
    if !diagnostics.is_empty() && !open_end {
        return Err(diagnostics);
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
        next_def_id: 1,
        written_end: ScoreTick::ZERO,
    };
    let mut pending_parts: Vec<String> = part_order.clone();
    let mut lowered_parts: BTreeSet<String> = BTreeSet::new();
    let mut done_lets: BTreeSet<NodeKey> = BTreeSet::new();
    let mut let_failed = false;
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
            match eval.eval_in_module(&key.0, &ld.value, &BTreeMap::new()) {
                Ok(v) => {
                    eval.module_env_mut(&key.0).insert(ld.name.name.clone(), v);
                    for importer in &module_keys {
                        bind_imports(&mut eval, &scopes, importer, Some(&key.0));
                    }
                    done_lets.insert(key);
                }
                Err(msg) => {
                    let_failed = true;
                    diagnostics.push(Diagnostic {
                        code: "E0302".to_owned(),
                        severity: DiagnosticSeverity::Error,
                        file: key.0.clone(),
                        span: ld.span,
                        message: msg,
                    });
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
            let no_levels = BTreeMap::new();
            let levels = part_levels.get(&name).unwrap_or(&no_levels);
            for (idx, (mod_key, p)) in part_decls.iter().enumerate() {
                if p.name.name != name {
                    continue;
                }
                lower_part_decl(
                    &mut state,
                    mod_key,
                    p,
                    &decl_sections[idx],
                    levels,
                    open_end,
                    &spine,
                    &mut eval,
                    &mut diagnostics,
                );
                publish_part(&name, mod_key, &state, &scopes, &mut eval);
            }
            for step in override_steps.get(&name).map(Vec::as_slice).unwrap_or(&[]) {
                let (mod_key, ov) = &override_decls[step.decl];
                apply_override(
                    &mut state,
                    mod_key,
                    ov,
                    step,
                    &part_voice_modes,
                    &spine,
                    &mut eval,
                    &mut diagnostics,
                );
                publish_part(&name, mod_key, &state, &scopes, &mut eval);
            }
            lowered_parts.insert(name);
        }
        if !progressed {
            break;
        }
    }
    // What is left waits on itself. A failed `let` already has its own error.
    if !let_failed && (!pending_parts.is_empty() || !deferred_lets.is_empty()) {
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

    let PartLowering {
        mut parts,
        mut part_performance,
        part_section_voice_modes,
        written_end,
        ..
    } = state;
    for part in parts.values_mut() {
        part.events.sort_by_key(|ev| match ev {
            ScoreEvent::Voicing { at, .. } => *at,
        });
        part.syllables.sort_by_key(|s| s.span.start);
    }

    if open_end {
        // Whole bars up to the end of the longest part; an empty piece keeps
        // the placeholder length.
        let bar = spine.sections[0].meter.bar_ticks().0.max(1);
        let mut end = written_end.0;
        for part in parts.values() {
            for ScoreEvent::Voicing { at, dur, .. } in &part.events {
                end = end.max(at.0 + dur.0);
            }
        }
        let placeholder = (spine.sections[0].span.end.0 / bar) as u32;
        let bars = if end > 0 {
            ((end + bar - 1) / bar) as u32
        } else {
            placeholder
        };
        return Ok(PassOutcome::Measured(bars.max(1)));
    }
    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }

    // Phase 6: Evaluate programmatic `check <bool_expr>` assertions & lower declarative `check <target>:` rules
    let mut check_assertions = Vec::new();
    let mut lowered_gates = Vec::new();
    for (mod_key, chk) in &check_decls {
        match &chk.kind {
            CheckKind::Rules { target, rules } => {
                lowered_gates.push(lower_check_rules_decl(target, rules, mod_key, &mut eval));
            }
            CheckKind::Assert { expr, message } => {
                match eval.eval_in_module(mod_key, expr, &BTreeMap::new()) {
                    Ok(v) => {
                        let passed = v.as_bool();
                        let msg = message
                            .clone()
                            .unwrap_or_else(|| "check assertion failed".to_owned());
                        check_assertions.push(CheckAssertionResult {
                            passed,
                            message: msg.clone(),
                            file: mod_key.clone(),
                        });
                        if !passed {
                            diagnostics.push(Diagnostic {
                                code: "E0401".to_owned(),
                                severity: DiagnosticSeverity::Error,
                                file: mod_key.clone(),
                                span: chk.span,
                                message: format!("check failed: {msg}"),
                            });
                        }
                    }
                    Err(err) => {
                        diagnostics.push(Diagnostic {
                            code: "E0401".to_owned(),
                            severity: DiagnosticSeverity::Error,
                            file: mod_key.clone(),
                            span: chk.span,
                            message: format!("error evaluating check assertion: {err}"),
                        });
                    }
                }
            }
        }
    }

    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }

    // Tracks and buses are named once, and a track plays a declared part.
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
    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }

    // Phase 7: Build `SessionTopology` (devices, tracks, buses, chains, sends, pan, automations, checks)
    let mut device_vocal_opts: BTreeMap<NodeId, VocalSynthOptions> = BTreeMap::new();
    let topology = build_session_topology(
        piece_name,
        spine,
        &track_decls,
        &bus_decls,
        &automate_decls,
        &mute_decls,
        lowered_gates,
        &mut parts,
        &mut part_performance,
        &mut part_voice_modes,
        &mut device_vocal_opts,
        &mut eval,
        &mut diagnostics,
    );
    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }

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
        query_db,
    })))
}

fn extract_patch_extern_data(
    mod_env: Option<&BTreeMap<String, Value>>,
    _extra: &BTreeMap<String, Value>,
) -> (BTreeMap<String, (f64, DimType)>, PatchExternData) {
    let mut consts = BTreeMap::new();
    let mut extern_data = PatchExternData::default();
    let Some(env) = mod_env else {
        return (consts, extern_data);
    };
    collect_extern_map("", env, &mut consts, &mut extern_data);
    (consts, extern_data)
}

fn collect_extern_map(
    prefix: &str,
    env: &BTreeMap<String, Value>,
    consts: &mut BTreeMap<String, (f64, DimType)>,
    extern_data: &mut PatchExternData,
) {
    for (k, v) in env {
        let full = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            Value::Num { value, dim } => {
                let dt = match dim {
                    DimHint::None => DimType::Scalar,
                    DimHint::Ticks => DimType::ScoreTick,
                    DimHint::Seconds => DimType::Seconds,
                    DimHint::Hz => DimType::Hz,
                    DimHint::Db => DimType::Db,
                    DimHint::Ratio => DimType::Ratio,
                    DimHint::Bpm => DimType::Bpm,
                    DimHint::Semitones => DimType::Semitones,
                    DimHint::Pitch => DimType::Pitch,
                };
                consts.insert(full, (*value, dt));
            }
            Value::List(xs) => {
                if let Some(pts) = try_as_shape_points(xs) {
                    extern_data.shape_tables.insert(full.clone(), pts);
                }
                if let Some(frames) = try_as_wavetable(xs) {
                    extern_data.wavetables.insert(full.clone(), frames);
                }
                if let Some(zones) = try_as_sample_zones(xs) {
                    extern_data.sample_zones.insert(full, zones);
                }
            }
            Value::Module(sub) if prefix.is_empty() => {
                collect_extern_map(&full, sub, consts, extern_data);
            }
            _ => {}
        }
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

fn merge_part_pattern(map: &mut BTreeMap<String, PatternVal>, name: &str, chunk: PatternVal) {
    let entry = map.entry(name.to_owned()).or_default();
    entry.notes.extend(chunk.notes);
    entry.gestures.extend(chunk.gestures);
    entry.modifiers.extend(chunk.modifiers);
    entry.span_ticks = entry.span_ticks.max(chunk.span_ticks);
    entry.recompute_span();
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

#[allow(clippy::too_many_arguments)]
fn build_form_spine(
    pickup_decl: Option<&(String, PickupDecl)>,
    tail_decl: Option<&(String, TailDecl)>,
    meter_decl: Option<&(String, MeterDecl)>,
    tempo_decl: Option<&(String, TempoDecl)>,
    key_decl: Option<&KeyDecl>,
    form_decl: Option<&FormDecl>,
    harmonies: &[(String, HarmonyDecl)],
    part_decls: &[(String, PartDecl)],
    main_bars: Option<u32>,
    eval: &mut Evaluator,
    mut issues: Option<&mut Vec<Diagnostic>>,
) -> FormSpine {
    let pickup_ticks = pickup_decl
        .and_then(|(mk, pd)| spine_length_ticks("pickup", mk, &pd.duration, eval, &mut issues))
        .map(ScoreTick)
        .unwrap_or(ScoreTick::ZERO);

    let default_meter = meter_decl.map_or(Meter { beats: 4, unit: 4 }, |(_, m)| m.default);
    let default_tempo = tempo_decl.map_or(TempoCurve::ConstantBpm(120.0), |(mk, t)| {
        tempo_spec_to_curve(&t.default, mk, ScoreTick::ZERO, eval, &mut issues)
    });
    let key = key_decl.map(|k| KeySignature {
        root: k.root,
        mode: k.mode,
    });

    let mut sections = Vec::new();
    let mut cursor = ScoreTick::ZERO;

    if let Some(form) = form_decl {
        let mut occ_counts: BTreeMap<String, u32> = BTreeMap::new();
        for entry in &form.entries {
            let occ = occ_counts
                .entry(entry.section.name.clone())
                .and_modify(|c| *c += 1)
                .or_insert(1);
            let sec_id = format!("{}#{}", entry.section.name, *occ);

            // Section-wide meter override (those without `at_bar`/`at_offset`)
            let meter = meter_decl
                .and_then(|(_, m)| {
                    m.overrides
                        .iter()
                        .filter(|o| o.at_bar.is_none() && o.at_offset.is_none())
                        .find(|o| o.section.display_key() == sec_id)
                        .or_else(|| {
                            m.overrides
                                .iter()
                                .filter(|o| o.at_bar.is_none() && o.at_offset.is_none())
                                .find(|o| {
                                    o.section.occurrence.is_none()
                                        && o.section.name == entry.section.name
                                })
                        })
                        .map(|o| o.meter)
                })
                .unwrap_or(default_meter);

            let bar_ticks = meter.bar_ticks();
            let span = TickSpan {
                start: cursor,
                end: ScoreTick(cursor.0 + bar_ticks.0 * entry.bars as i64),
            };
            cursor = span.end;

            // Mid-section meter changes (`verse#1 [bar 3]: 7/8` or `verse#1 @ 8beats: 5/8`)
            let mut meter_changes: Vec<(ScoreTick, Meter)> = Vec::new();
            if let Some((mk, m)) = meter_decl {
                for ov in &m.overrides {
                    if ov.at_bar.is_none() && ov.at_offset.is_none() {
                        continue;
                    }
                    let matches = ov.section.display_key() == sec_id
                        || (ov.section.occurrence.is_none()
                            && ov.section.name == entry.section.name);
                    if !matches {
                        continue;
                    }
                    let offset_ticks = if let Some(b) = ov.at_bar {
                        (b.saturating_sub(1) as i64) * bar_ticks.0
                    } else if let Some(expr) = &ov.at_offset {
                        spine_length_ticks("meter change offset", mk, expr, eval, &mut issues)
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    meter_changes.push((ScoreTick(span.start.0 + offset_ticks), ov.meter));
                }
                meter_changes.sort_by_key(|(t, _)| *t);
            }

            let tempo = tempo_decl
                .and_then(|(mk, t)| {
                    t.overrides
                        .iter()
                        .find(|o| o.section.display_key() == sec_id)
                        .or_else(|| {
                            t.overrides.iter().find(|o| {
                                o.section.occurrence.is_none()
                                    && o.section.name == entry.section.name
                            })
                        })
                        .map(|o| tempo_spec_to_curve(&o.tempo, mk, span.start, eval, &mut issues))
                })
                .unwrap_or_else(|| default_tempo.clone());

            let harmony = harmonies
                .iter()
                .find(|(_, h)| h.section.display_key() == sec_id)
                .or_else(|| {
                    harmonies.iter().find(|(_, h)| {
                        h.section.occurrence.is_none() && h.section.name == entry.section.name
                    })
                })
                .map(|(mk, h)| {
                    let issues = issues.as_deref_mut();
                    lower_harmony_for_span(&h.bars, h.repeat, span, bar_ticks, mk, eval, issues)
                })
                .unwrap_or_default();

            sections.push(SectionSpine {
                id: sec_id,
                span,
                meter,
                tempo,
                harmony,
                meter_changes,
            });
        }
    } else {
        // Without `form` the piece is one section as long as its longest
        // part: `main_bars` once the parts are measured, a guess before that.
        let max_bars = main_bars.unwrap_or_else(|| {
            part_decls
                .iter()
                .map(|(_, p)| estimate_part_bars(p))
                .max()
                .unwrap_or(4)
                .max(1)
        });
        let bar_ticks = default_meter.bar_ticks();
        let span = TickSpan {
            start: ScoreTick::ZERO,
            end: ScoreTick(bar_ticks.0 * max_bars as i64),
        };
        let harmony = harmonies
            .first()
            .map(|(mk, h)| {
                let issues = issues.as_deref_mut();
                lower_harmony_for_span(&h.bars, h.repeat, span, bar_ticks, mk, eval, issues)
            })
            .unwrap_or_default();
        sections.push(SectionSpine {
            id: "main#1".to_owned(),
            span,
            meter: default_meter,
            tempo: default_tempo.clone(),
            harmony,
            meter_changes: Vec::new(),
        });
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
                let end_tempo = sections.last().map_or(&default_tempo, |s| &s.tempo);
                let end_bpm = match end_tempo {
                    TempoCurve::ConstantBpm(b) => *b,
                    TempoCurve::LinearRamp { end_bpm, .. } => *end_bpm,
                    TempoCurve::PiecewisePoints(pts) => pts.last().map_or(120.0, |p| p.1),
                }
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

    FormSpine {
        key,
        sections,
        part_overrides: BTreeMap::new(),
        pickup_ticks,
        tail_s,
    }
}

fn estimate_part_bars(p: &PartDecl) -> u32 {
    if let Some(sc) = &p.body.score {
        let total: u32 = sc
            .segments
            .iter()
            .map(|s| s.bars.len() as u32 * s.repeat.max(1))
            .sum();
        return total.max(1);
    }
    if let Some(dr) = &p.body.drums {
        let total: u32 = dr.groups.iter().map(|g| g.repeat.max(1)).sum();
        return total.max(1);
    }
    4
}

fn lower_harmony_for_span(
    bars: &[HarmonyBar],
    repeat: u32,
    span: TickSpan,
    bar_ticks: ScoreTick,
    mod_key: &str,
    eval: &mut Evaluator,
    mut issues: Option<&mut Vec<Diagnostic>>,
) -> Vec<(ScoreTick, ChordSpec)> {
    if bars.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<(ScoreTick, ChordSpec)> = Vec::new();
    let mut cursor = span.start;
    let mut last_chord: Option<ChordSpec> = None;

    for _ in 0..repeat.max(1) {
        for bar in bars {
            if cursor >= span.end {
                break;
            }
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
                                    "harmony", expected, other, mod_key, expr.span, &mut issues,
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
            let step = bar_ticks.0 / count;
            for (i, ch) in expanded.into_iter().enumerate() {
                let tick = ScoreTick(cursor.0 + i as i64 * step);
                if tick >= span.end {
                    break;
                }
                if let Some(spec) = ch {
                    out.push((tick, spec));
                }
            }
            cursor = ScoreTick(cursor.0 + bar_ticks.0);
        }
    }
    out
}

fn lower_pattern_to_events(
    pat: &PatternVal,
    offset: ScoreTick,
    next_def_id: &mut u64,
) -> (
    Vec<ScoreEvent>,
    BTreeMap<DefId, TonePerformanceMeta>,
    Vec<ScoreGesture>,
) {
    let mut groups: BTreeMap<(i64, u64), Vec<&PatternNote>> = BTreeMap::new();
    for n in &pat.notes {
        groups.entry((n.at_ticks, n.voicing_group)).or_default().push(n);
    }
    let mut events = Vec::new();
    let mut metas = BTreeMap::new();
    let mut prev_tone_id: Option<DefId> = None;

    for ((at_rel, _), group) in groups {
        let voicing_id = alloc_def_id(next_def_id);
        let at = ScoreTick(offset.0 + at_rel);
        let dur = ScoreTick(group[0].dur_ticks.max(1));
        let strum = group[0].strum;
        let gate = group[0].gate;
        let mut tones = Vec::with_capacity(group.len());

        for n in group {
            let tid = alloc_def_id(next_def_id);
            let tie_from = if (n.slur || n.tie) && prev_tone_id.is_some() {
                prev_tone_id.map(|pt| TieFrom {
                    prev_tone: pt,
                    glide: Seconds(if n.glide_s > 0.0 { n.glide_s } else { 0.02 }),
                })
            } else {
                None
            };
            tones.push(ToneAtom {
                id: tid,
                pitch: n.pitch.clone(),
                velocity: n.velocity,
                tie_from,
            });
            if !n.articulation.is_empty()
                || !n.tag.is_empty()
                || !n.tags.is_empty()
                || !n.express.is_empty()
                || !n.cc.is_empty()
                || n.bend.is_some()
                || n.ks.is_some()
            {
                let mut tags = n.tags.clone();
                if !n.tag.is_empty() && !tags.iter().any(|t| t == &n.tag) {
                    tags.insert(0, n.tag.clone());
                }
                metas.insert(
                    tid,
                    TonePerformanceMeta {
                        articulation: if n.articulation.is_empty() {
                            None
                        } else {
                            Some(n.articulation.clone())
                        },
                        tags,
                        express: n.express.clone(),
                        cc: n.cc.clone(),
                        bend_semitones: n.bend,
                        keyswitch: n.ks,
                    },
                );
            }
            prev_tone_id = Some(tid);
        }

        events.push(ScoreEvent::Voicing {
            voicing_id,
            at,
            dur,
            tones,
            strum,
            gate,
        });
    }

    let gestures = pat
        .gestures
        .iter()
        .cloned()
        .map(|mut g| {
            match &mut g {
                ScoreGesture::ControlChange { at, .. }
                | ScoreGesture::PitchBend { at, .. }
                | ScoreGesture::Keyswitch { at, .. } => {
                    at.0 += offset.0;
                }
            }
            g
        })
        .collect();

    (events, metas, gestures)
}

/// Reports a `lyrics` string whose syllables do not match the part's notes.
/// `lowered` is the span the part was lowered into: a section, or an override's
/// window within one.
#[allow(clippy::too_many_arguments)]
fn warn_lyric_mismatch(
    part_id: &str,
    mismatch: LyricMismatch,
    span: ByteSpan,
    bar_ticks: ScoreTick,
    lowered: TickSpan,
    spine: &FormSpine,
    mod_key: &str,
    eval: &mut Evaluator,
) {
    let Some(section) = spine
        .sections
        .iter()
        .find(|s| s.span.start <= lowered.start && lowered.start < s.span.end)
    else {
        return;
    };
    let bar = (mismatch.at.0 - section.span.start.0).div_euclid(bar_ticks.0.max(1)) + 1;
    let id = &section.id;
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

#[allow(clippy::too_many_arguments)]
fn lower_part_body(
    part_id: &str,
    body: &PartBody,
    section_start: ScoreTick,
    section_end: ScoreTick,
    meter: Meter,
    spine: &FormSpine,
    mod_key: &str,
    eval: &mut Evaluator,
    next_def_id: &mut u64,
    place: &str,
    diagnostics: &mut Vec<Diagnostic>,
    written_end: &mut ScoreTick,
) -> (
    Vec<ScoreEvent>,
    Vec<crate::SyllableSpan>,
    PartPerformanceData,
    PatternVal,
    VocalSynthOptions,
) {
    let mut events = Vec::new();
    let mut perf = PartPerformanceData::default();
    let mut pat_notes: Vec<PatternNote> = Vec::new();
    let mut vocal_opts = VocalSynthOptions::default();

    // Evaluate all `with ...` modifiers through the pure evaluator!
    let mut strum: Option<(StrumDirection, Seconds)> = None;
    let mut default_gate = 0.92_f32;
    for m in &body.modifiers {
        if let Ok(val) = eval.eval_in_module(mod_key, m, &BTreeMap::new()) {
            collect_modifier_value(
                val,
                &mut strum,
                &mut default_gate,
                &mut perf.modifiers,
                &mut vocal_opts,
            );
        }
    }

    let bar_ticks = meter.bar_ticks();
    // Where the written bars end, whether or not they fit.
    let mut body_end = section_start;
    let bars_in = |ticks: i64| {
        let bar = bar_ticks.0.max(1);
        ((ticks.max(0) + bar - 1) / bar) as u32
    };

    if let Some(score) = &body.score {
        let total_bars: usize = score
            .segments
            .iter()
            .map(|seg| seg.bars.len() * seg.repeat.max(1) as usize)
            .sum();
        let mut music_cut = false;
        let mut cursor = section_start;
        let mut current_dur = ScoreTick(CANONICAL_PPQ);
        let mut current_vel = 0.80_f32;
        let mut in_slur = false;
        let mut prev_tone_ids: Vec<DefId> = Vec::new();
        let mut pending_tie = false;
        let mut bar_number = 0usize;

        for seg in &score.segments {
            for _ in 0..seg.repeat.max(1) {
                for bar in &seg.bars {
                    if cursor >= section_end {
                        break;
                    }
                    bar_number += 1;
                    let bar_start = cursor;
                    let literal = literal_bar_ticks(bar, current_dur.0);
                    for (idx, item) in bar.items.iter().enumerate() {
                        if cursor >= section_end {
                            // A bar that overruns the end loses its last items.
                            if bar.items[idx..]
                                .iter()
                                .any(|i| !matches!(i, ScoreItem::Rest { .. }))
                            {
                                music_cut = true;
                            }
                            break;
                        }
                        match item {
                            ScoreItem::Rest { duration, .. } => {
                                if let Some(d) = duration {
                                    current_dur = duration_to_ticks(*d);
                                }
                                cursor = ScoreTick(cursor.0 + current_dur.0);
                                prev_tone_ids.clear();
                                pending_tie = false;
                                in_slur = false;
                            }
                            ScoreItem::Note {
                                pitch,
                                duration,
                                annotations,
                                slur_start,
                                slur_end,
                                ..
                            } => {
                                if let Some(d) = duration {
                                    current_dur = duration_to_ticks(*d);
                                }
                                let ann = extract_note_annotations(
                                    annotations,
                                    current_vel,
                                    mod_key,
                                    eval,
                                    diagnostics,
                                );
                                current_vel = ann.vel;
                                let eff_gate = (default_gate * ann.gate_scale).clamp(0.05, 1.0);
                                let tie_slice = if pending_tie || in_slur || ann.slur {
                                    prev_tone_ids.as_slice()
                                } else {
                                    &[]
                                };
                                let new_ids = emit_gliding_voicing(
                                    part_id,
                                    std::slice::from_ref(pitch),
                                    cursor,
                                    current_dur,
                                    ann.vel,
                                    ann.glide_s,
                                    strum,
                                    eff_gate,
                                    tie_slice,
                                    &ann,
                                    spine,
                                    next_def_id,
                                    &mut events,
                                    &mut perf.tone_meta,
                                    &mut pat_notes,
                                );
                                prev_tone_ids = new_ids;
                                pending_tie = pitch.tie_next;
                                if *slur_start {
                                    in_slur = true;
                                }
                                if *slur_end {
                                    in_slur = false;
                                }
                                cursor = ScoreTick(cursor.0 + current_dur.0);
                            }
                            ScoreItem::Chord {
                                pitches,
                                duration,
                                annotations,
                                slur_start,
                                slur_end,
                                ..
                            } => {
                                if let Some(d) = duration {
                                    current_dur = duration_to_ticks(*d);
                                }
                                let ann = extract_note_annotations(
                                    annotations,
                                    current_vel,
                                    mod_key,
                                    eval,
                                    diagnostics,
                                );
                                current_vel = ann.vel;
                                let eff_gate = (default_gate * ann.gate_scale).clamp(0.05, 1.0);
                                let tie_slice = if pending_tie || in_slur || ann.slur {
                                    prev_tone_ids.as_slice()
                                } else {
                                    &[]
                                };
                                let new_ids = emit_gliding_voicing(
                                    part_id,
                                    pitches,
                                    cursor,
                                    current_dur,
                                    ann.vel,
                                    ann.glide_s,
                                    strum,
                                    eff_gate,
                                    tie_slice,
                                    &ann,
                                    spine,
                                    next_def_id,
                                    &mut events,
                                    &mut perf.tone_meta,
                                    &mut pat_notes,
                                );
                                prev_tone_ids = new_ids;
                                pending_tie = pitches.iter().any(|p| p.tie_next);
                                if *slur_start {
                                    in_slur = true;
                                }
                                if *slur_end {
                                    in_slur = false;
                                }
                                cursor = ScoreTick(cursor.0 + current_dur.0);
                            }
                            ScoreItem::Interpolation { expr, .. } => {
                                let val =
                                    match eval.eval_in_module(mod_key, expr, &BTreeMap::new()) {
                                        Ok(val) => val,
                                        Err(msg) => {
                                            let diag = Diagnostic {
                                                code: "E0303".to_owned(),
                                                severity: DiagnosticSeverity::Error,
                                                file: mod_key.to_owned(),
                                                span: expr.span,
                                                message: msg,
                                            };
                                            push_unique(diagnostics, diag);
                                            continue;
                                        }
                                    };
                                match val {
                                    Value::Pattern(p) => {
                                        let (evs, metas, gests) =
                                            lower_pattern_to_events(&p, cursor, next_def_id);
                                        for ev in evs {
                                            let ScoreEvent::Voicing { at, .. } = &ev;
                                            if *at < section_end {
                                                events.push(ev);
                                            } else {
                                                music_cut = true;
                                            }
                                        }
                                        perf.tone_meta.extend(metas);
                                        perf.gestures.extend(gests);
                                        for mut n in p.notes.iter().cloned() {
                                            n.at_ticks += cursor.0;
                                            pat_notes.push(n);
                                        }
                                        cursor = ScoreTick(cursor.0 + p.span_ticks);
                                    }
                                    Value::Num { value, .. } => {
                                        let vid = alloc_def_id(next_def_id);
                                        let tid = alloc_def_id(next_def_id);
                                        events.push(ScoreEvent::Voicing {
                                            voicing_id: vid,
                                            at: cursor,
                                            dur: current_dur,
                                            tones: vec![ToneAtom {
                                                id: tid,
                                                pitch: PitchSpec::Midi(value),
                                                velocity: current_vel,
                                                tie_from: None,
                                            }],
                                            strum,
                                            gate: default_gate,
                                        });
                                        cursor = ScoreTick(cursor.0 + current_dur.0);
                                    }
                                    Value::List(xs)
                                        if xs.iter().all(|x| x.as_pitch_midi().is_some()) =>
                                    {
                                        let vid = alloc_def_id(next_def_id);
                                        let tones: Vec<ToneAtom> = xs
                                            .iter()
                                            .filter_map(Value::as_pitch_midi)
                                            .map(|m| ToneAtom {
                                                id: alloc_def_id(next_def_id),
                                                pitch: PitchSpec::Midi(m),
                                                velocity: current_vel,
                                                tie_from: None,
                                            })
                                            .collect();
                                        if !tones.is_empty() {
                                            events.push(ScoreEvent::Voicing {
                                                voicing_id: vid,
                                                at: cursor,
                                                dur: current_dur,
                                                tones,
                                                strum,
                                                gate: default_gate,
                                            });
                                        }
                                        cursor = ScoreTick(cursor.0 + current_dur.0);
                                    }
                                    other => {
                                        let issue = BindIssue::SpliceType {
                                            found: value_kind(&other),
                                        };
                                        push_unique(diagnostics, issue.diagnostic(mod_key, expr.span));
                                    }
                                }
                            }
                        }
                    }
                    // The meter can change inside a section.
                    let bar_meter = spine.meter_at(part_id, bar_start).unwrap_or(meter);
                    eval.check_score_bar(
                        mod_key,
                        bar,
                        bar_number,
                        bar_meter,
                        literal,
                        cursor.0 - bar_start.0,
                    );
                    let expected_bar_end = ScoreTick(bar_start.0 + bar_meter.bar_ticks().0);
                    if cursor < expected_bar_end {
                        cursor = expected_bar_end;
                    }
                }
            }
        }
        body_end = body_end.max(cursor);
        // Bars that were never reached, or a splice that ran past the end.
        if bar_number < total_bars || music_cut {
            let mut unreached = score
                .segments
                .iter()
                .flat_map(|seg| {
                    std::iter::repeat_n(&seg.bars, seg.repeat.max(1) as usize).flatten()
                })
                .skip(bar_number);
            let sounds = |bar: &ScoreBar| {
                bar.items
                    .iter()
                    .any(|item| !matches!(item, ScoreItem::Rest { .. }))
            };
            let issue = BindIssue::MusicPastSection {
                part: part_id.to_owned(),
                place: place.to_owned(),
                written_bars: bars_in(cursor.0 - section_start.0)
                    + (total_bars - bar_number) as u32,
                place_bars: bars_in(section_end.0 - section_start.0),
                notes_lost: music_cut || unreached.any(sounds),
            };
            report(issue, mod_key, score.span, diagnostics, eval);
        }
    }

    if let Some(drums) = &body.drums {
        let mut cursor = section_start;
        let total_bars: usize = drums
            .groups
            .iter()
            .map(|g| g.repeat.max(1) as usize)
            .sum();
        let mut lowered_bars = 0usize;
        for group in &drums.groups {
            // Two rows for one lane share a bar. That is usually a second bar
            // written without closing the first group.
            for (i, lane) in group.lanes.iter().enumerate() {
                if group.lanes[..i].iter().any(|l| l.name.name == lane.name.name) {
                    let issue = BindIssue::DuplicateDrumLane {
                        lane: lane.name.name.clone(),
                    };
                    report(issue, mod_key, lane.span, diagnostics, eval);
                }
            }
            for _ in 0..group.repeat.max(1) {
                if cursor >= section_end {
                    break;
                }
                lowered_bars += 1;
                // The meter can change between the sections a part runs through.
                let bar_ticks = spine
                    .meter_at(part_id, cursor)
                    .unwrap_or(meter)
                    .bar_ticks();
                let mut hits_by_tick: BTreeMap<ScoreTick, (ScoreTick, Vec<(f64, f32)>)> =
                    BTreeMap::new();
                for lane in &group.lanes {
                    let n_steps = lane.steps.len().max(1) as i64;
                    let step_ticks = ScoreTick((bar_ticks.0 / n_steps).max(1));
                    let base_midi = default_drum_midi(&lane.name.name);
                    for (idx, &(step_kind, _)) in lane.steps.iter().enumerate() {
                        if step_kind == DrumStepKind::Rest {
                            continue;
                        }
                        let tick = ScoreTick(cursor.0 + idx as i64 * step_ticks.0);
                        if tick >= section_end {
                            break;
                        }
                        let (midi, vel) = match step_kind {
                            DrumStepKind::Hit => (base_midi, 0.80_f32),
                            DrumStepKind::Accent => (base_midi, 0.96_f32),
                            DrumStepKind::Open => {
                                let open_midi = if lane.name.name.contains("hat") {
                                    46.0
                                } else {
                                    base_midi
                                };
                                (open_midi, 0.78_f32)
                            }
                            DrumStepKind::Ghost => (base_midi, 0.35_f32),
                            DrumStepKind::Rest => unreachable!(),
                        };
                        hits_by_tick
                            .entry(tick)
                            .or_insert_with(|| (step_ticks, Vec::new()))
                            .1
                            .push((midi, vel));
                    }
                }
                for (at, (dur, hits)) in hits_by_tick {
                    let voicing_id = alloc_def_id(next_def_id);
                    let tones = hits
                        .into_iter()
                        .map(|(midi, velocity)| {
                            pat_notes.push(PatternNote {
                                at_ticks: at.0,
                                dur_ticks: dur.0,
                                pitch: PitchSpec::Midi(midi),
                                velocity,
                                gate: 0.9,
                                tag: String::new(),
                                tags: Vec::new(),
                                articulation: String::new(),
                                glide_s: 0.0,
                                slur: false,
                                tie: false,
                                strum: None,
                                express: BTreeMap::new(),
                                cc: Vec::new(),
                                bend: None,
                                ks: None,
                                voicing_group: voicing_id.0,
                            });
                            ToneAtom {
                                id: alloc_def_id(next_def_id),
                                pitch: PitchSpec::Midi(midi),
                                velocity,
                                tie_from: None,
                            }
                        })
                        .collect();
                    events.push(ScoreEvent::Voicing {
                        voicing_id,
                        at,
                        dur,
                        tones,
                        strum: None,
                        gate: 0.9,
                    });
                }
                cursor = ScoreTick(cursor.0 + bar_ticks.0);
            }
        }
        body_end = body_end.max(cursor);
        if lowered_bars < total_bars {
            let mut unreached = drums
                .groups
                .iter()
                .flat_map(|g| std::iter::repeat_n(g, g.repeat.max(1) as usize))
                .skip(lowered_bars);
            let sounds = |g: &DrumGroup| {
                g.lanes
                    .iter()
                    .flat_map(|lane| &lane.steps)
                    .any(|(kind, _)| *kind != DrumStepKind::Rest)
            };
            let issue = BindIssue::MusicPastSection {
                part: part_id.to_owned(),
                place: place.to_owned(),
                written_bars: total_bars as u32,
                place_bars: lowered_bars as u32,
                notes_lost: unreached.any(sounds),
            };
            report(issue, mod_key, drums.span, diagnostics, eval);
        }
    }
    *written_end = (*written_end).max(body_end);

    let syllables = if let Some((lyr, span)) = &body.lyrics {
        let (syllables, mismatch) = align_lyrics(lyr, &events, bar_ticks, section_start);
        if let Some(mismatch) = mismatch {
            let lowered = TickSpan {
                start: section_start,
                end: section_end,
            };
            warn_lyric_mismatch(
                part_id, mismatch, *span, bar_ticks, lowered, spine, mod_key, eval,
            );
        }
        syllables
    } else {
        Vec::new()
    };

    // Stamp aligned `lyrics "..."` syllables onto `pat_notes` so `part_lyrics(part)` works
    // identically for declarative `lyrics "..."` blocks and `vocals.sing(...)` patterns.
    if !syllables.is_empty() {
        for syl in &syllables {
            let mut covered: Vec<usize> = pat_notes
                .iter()
                .enumerate()
                .filter(|(_, n)| n.at_ticks >= syl.span.start.0 && n.at_ticks < syl.span.end.0)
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
                if pat_notes[i].tag.is_empty() {
                    if onset_rank == 0 {
                        pat_notes[i].tag = syl.text.clone();
                    } else {
                        pat_notes[i].tag = "~".to_owned();
                    }
                }
                onset_rank += 1;
            }
        }
    }

    let mut pat_val = PatternVal {
        notes: pat_notes,
        // An open-ended block is as long as what was written into it.
        span_ticks: if section_end == OPEN_END {
            body_end.0 - section_start.0
        } else {
            (section_end.0 - section_start.0).max(0)
        },
        gestures: perf.gestures.clone(),
        modifiers: perf.modifiers.clone(),
    };
    pat_val.recompute_span();

    (events, syllables, perf, pat_val, vocal_opts)
}

fn collect_modifier_value(
    val: Value,
    strum: &mut Option<(StrumDirection, Seconds)>,
    default_gate: &mut f32,
    modifiers: &mut Vec<PerformModifier>,
    vocal_opts: &mut VocalSynthOptions,
) {
    match val {
        Value::Modifier(m) => {
            match &m {
                PerformModifier::Strum { direction, step_s } => {
                    *strum = Some((*direction, Seconds(*step_s)));
                }
                PerformModifier::Gate { ratio } => {
                    *default_gate = (*ratio as f32).clamp(0.05, 1.0);
                }
                PerformModifier::Vibrato {
                    rate_hz,
                    depth_cents,
                    delay_s,
                } => {
                    vocal_opts.vibrato_rate_hz = Some(*rate_hz as f32);
                    vocal_opts.vibrato_depth_cents = Some(*depth_cents as f32);
                    vocal_opts.vibrato_delay_s = Some(*delay_s as f32);
                }
                _ => {}
            }
            modifiers.push(m);
        }
        Value::Record(rec) => {
            for (k, v) in rec.iter() {
                let _ = apply_vocal_synth_kv(vocal_opts, k, v);
            }
        }
        Value::List(xs) => {
            for x in xs.iter() {
                collect_modifier_value(x.clone(), strum, default_gate, modifiers, vocal_opts);
            }
        }
        _ => {}
    }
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

struct ExtractedAnn {
    vel: f32,
    glide_s: f64,
    gate_scale: f32,
    articulation: Option<String>,
    slur: bool,
    cc: Vec<(u8, f32)>,
    bend: Option<f32>,
    ks: Option<u8>,
}

fn extract_note_annotations(
    anns: &[NoteAnnotation],
    default_vel: f32,
    mod_key: &str,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> ExtractedAnn {
    let mut out = ExtractedAnn {
        vel: default_vel,
        glide_s: 0.0,
        gate_scale: 1.0,
        articulation: None,
        slur: false,
        cc: Vec::new(),
        bend: None,
        ks: None,
    };
    // Evaluates an annotation argument, reporting a failure where it is written.
    let arg = |expr: &Expr, eval: &mut Evaluator, diagnostics: &mut Vec<Diagnostic>| {
        match eval.eval_in_module(mod_key, expr, &BTreeMap::new()) {
            Ok(v) => Some(v),
            Err(msg) => {
                let diag = Diagnostic {
                    code: "E0303".to_owned(),
                    severity: DiagnosticSeverity::Error,
                    file: mod_key.to_owned(),
                    span: expr.span,
                    message: msg,
                };
                push_unique(diagnostics, diag);
                None
            }
        }
    };
    let wrong = |annotation: &'static str,
                 expected: &'static str,
                 found: &'static str,
                 span: ByteSpan,
                 diagnostics: &mut Vec<Diagnostic>| {
        let issue = BindIssue::AnnotationType {
            annotation,
            expected,
            found,
        };
        push_unique(diagnostics, issue.diagnostic(mod_key, span));
    };
    for ann in anns {
        match ann {
            NoteAnnotation::Dynamic { velocity, .. } => out.vel = *velocity,
            NoteAnnotation::Velocity { expr, .. } => {
                if let Some(v) = arg(expr, eval, diagnostics) {
                    match v.as_f64() {
                        Some(f) => out.vel = (f as f32).clamp(0.0, 1.0),
                        None => wrong("vel", "a number", value_kind(&v), expr.span, diagnostics),
                    }
                }
            }
            NoteAnnotation::Glide { expr, .. } => {
                if let Some(v) = arg(expr, eval, diagnostics) {
                    match v.as_f64() {
                        Some(f) => out.glide_s = f.max(0.0),
                        None => wrong("glide", "a time", value_kind(&v), expr.span, diagnostics),
                    }
                }
            }
            NoteAnnotation::Articulation { name, args, span } => match name.as_str() {
                "ks" | "keyswitch" => match args.first() {
                    Some(a) => {
                        if let Some(v) = arg(&a.value, eval, diagnostics) {
                            match v.as_pitch_midi() {
                                Some(m) => out.ks = Some(m.round().clamp(0.0, 127.0) as u8),
                                None => {
                                    let found = value_kind(&v);
                                    wrong("ks", "a pitch", found, a.value.span, diagnostics)
                                }
                            }
                        }
                    }
                    None => wrong("ks", "a pitch", "no argument", *span, diagnostics),
                },
                "cc" => {
                    let expected = "a controller number and a value";
                    if args.len() < 2 {
                        wrong("cc", expected, "too few arguments", *span, diagnostics);
                    } else {
                        let c = arg(&args[0].value, eval, diagnostics);
                        let val = arg(&args[1].value, eval, diagnostics);
                        if let (Some(c), Some(val)) = (c, val) {
                            match (c.as_f64(), val.as_f64()) {
                                (Some(cn), Some(v)) => {
                                    out.cc.push((cn.clamp(0.0, 127.0) as u8, v as f32));
                                }
                                (None, _) => {
                                    let found = value_kind(&c);
                                    wrong("cc", expected, found, args[0].value.span, diagnostics)
                                }
                                (_, None) => {
                                    let found = value_kind(&val);
                                    wrong("cc", expected, found, args[1].value.span, diagnostics)
                                }
                            }
                        }
                    }
                }
                "bend" => match args.first() {
                    Some(a) => {
                        if let Some(v) = arg(&a.value, eval, diagnostics) {
                            match v.as_f64() {
                                Some(st) => out.bend = Some(st as f32),
                                None => {
                                    let found = value_kind(&v);
                                    wrong("bend", "an interval", found, a.value.span, diagnostics)
                                }
                            }
                        }
                    }
                    None => wrong("bend", "an interval", "no argument", *span, diagnostics),
                },
                other => {
                    let (gscale, vscale, _) = articulation_effect(other);
                    out.gate_scale *= gscale;
                    out.vel = (out.vel * vscale).clamp(0.0, 1.0);
                    if other == "slur" {
                        out.slur = true;
                    }
                    out.articulation = Some(other.to_owned());
                }
            },
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn emit_gliding_voicing(
    part_id: &str,
    pitches: &[GlidingPitch],
    at: ScoreTick,
    dur: ScoreTick,
    velocity: f32,
    glide_s: f64,
    strum: Option<(StrumDirection, Seconds)>,
    gate: f32,
    prev_tone_ids: &[DefId],
    ann: &ExtractedAnn,
    spine: &FormSpine,
    next_def_id: &mut u64,
    events: &mut Vec<ScoreEvent>,
    tone_meta: &mut BTreeMap<DefId, TonePerformanceMeta>,
    pat_notes: &mut Vec<PatternNote>,
) -> Vec<DefId> {
    let is_mute = pitches.len() == 1 && matches!(pitches[0].from, PitchAtom::Mute(_));
    let has_inline_glide = pitches.iter().any(|p| p.to.is_some());

    let attach_meta = |tid: DefId, tone_meta: &mut BTreeMap<DefId, TonePerformanceMeta>| {
        if ann.articulation.is_some()
            || !ann.cc.is_empty()
            || ann.bend.is_some()
            || ann.ks.is_some()
        {
            tone_meta.insert(
                tid,
                TonePerformanceMeta {
                    articulation: ann.articulation.clone(),
                    tags: Vec::new(),
                    express: BTreeMap::new(),
                    cc: ann.cc.clone(),
                    bend_semitones: ann.bend,
                    keyswitch: ann.ks,
                },
            );
        }
    };

    if has_inline_glide {
        let half = ScoreTick((dur.0 / 2).max(1));
        let second_dur = ScoreTick((dur.0 - half.0).max(1));
        let first_vid = alloc_def_id(next_def_id);
        let mut first_tones = Vec::with_capacity(pitches.len());
        let mut first_ids = Vec::with_capacity(pitches.len());
        for (i, gp) in pitches.iter().enumerate() {
            let id = alloc_def_id(next_def_id);
            let tie_from = prev_tone_ids.get(i).map(|&prev_tone| TieFrom {
                prev_tone,
                glide: Seconds(glide_s),
            });
            first_ids.push(id);
            let pspec = lower_pitch_atom(&gp.from, part_id, at, spine);
            attach_meta(id, tone_meta);
            pat_notes.push(PatternNote {
                at_ticks: at.0,
                dur_ticks: half.0,
                pitch: pspec.clone(),
                velocity,
                gate: 1.0,
                tag: String::new(),
                tags: Vec::new(),
                articulation: ann.articulation.clone().unwrap_or_default(),
                glide_s,
                slur: ann.slur,
                tie: true,
                strum,
                express: BTreeMap::new(),
                cc: ann.cc.clone(),
                bend: ann.bend,
                ks: ann.ks,
                voicing_group: first_vid.0,
            });
            first_tones.push(ToneAtom {
                id,
                pitch: pspec,
                velocity,
                tie_from,
            });
        }
        events.push(ScoreEvent::Voicing {
            voicing_id: first_vid,
            at,
            dur: half,
            tones: first_tones,
            strum,
            gate: 1.0,
        });

        let second_vid = alloc_def_id(next_def_id);
        let second_at = ScoreTick(at.0 + half.0);
        let mut second_tones = Vec::with_capacity(pitches.len());
        let mut second_ids = Vec::with_capacity(pitches.len());
        for (i, gp) in pitches.iter().enumerate() {
            let target_atom = gp.to.as_ref().unwrap_or(&gp.from);
            let id = alloc_def_id(next_def_id);
            second_ids.push(id);
            let pspec = lower_pitch_atom(target_atom, part_id, second_at, spine);
            pat_notes.push(PatternNote {
                at_ticks: second_at.0,
                dur_ticks: second_dur.0,
                pitch: pspec.clone(),
                velocity,
                gate,
                tag: String::new(),
                tags: Vec::new(),
                articulation: ann.articulation.clone().unwrap_or_default(),
                glide_s: if glide_s > 0.0 { glide_s } else { 0.035 },
                slur: true,
                tie: gp.tie_next,
                strum,
                express: BTreeMap::new(),
                cc: Vec::new(),
                bend: None,
                ks: None,
                voicing_group: second_vid.0,
            });
            second_tones.push(ToneAtom {
                id,
                pitch: pspec,
                velocity,
                tie_from: Some(TieFrom {
                    prev_tone: first_ids[i],
                    glide: Seconds(if glide_s > 0.0 { glide_s } else { 0.035 }),
                }),
            });
        }
        events.push(ScoreEvent::Voicing {
            voicing_id: second_vid,
            at: second_at,
            dur: second_dur,
            tones: second_tones,
            strum,
            gate,
        });
        return second_ids;
    }

    let voicing_id = alloc_def_id(next_def_id);
    let mut tones = Vec::with_capacity(pitches.len());
    let mut out_ids = Vec::with_capacity(pitches.len());
    let eff_vel = if is_mute { velocity * 0.3 } else { velocity };
    let eff_gate = if is_mute { 0.15 } else { gate };
    for (i, gp) in pitches.iter().enumerate() {
        let id = alloc_def_id(next_def_id);
        let tie_from = prev_tone_ids.get(i).map(|&prev_tone| TieFrom {
            prev_tone,
            glide: Seconds(glide_s),
        });
        out_ids.push(id);
        let pspec = lower_pitch_atom(&gp.from, part_id, at, spine);
        attach_meta(id, tone_meta);
        pat_notes.push(PatternNote {
            at_ticks: at.0,
            dur_ticks: dur.0,
            pitch: pspec.clone(),
            velocity: eff_vel,
            gate: eff_gate,
            tag: String::new(),
            tags: Vec::new(),
            articulation: ann.articulation.clone().unwrap_or_default(),
            glide_s,
            slur: ann.slur,
            tie: gp.tie_next,
            strum: if is_mute { None } else { strum },
            express: BTreeMap::new(),
            cc: ann.cc.clone(),
            bend: ann.bend,
            ks: ann.ks,
            voicing_group: voicing_id.0,
        });
        tones.push(ToneAtom {
            id,
            pitch: pspec,
            velocity: eff_vel,
            tie_from,
        });
    }
    events.push(ScoreEvent::Voicing {
        voicing_id,
        at,
        dur,
        tones,
        strum: if is_mute { None } else { strum },
        gate: eff_gate,
    });
    out_ids
}

fn lower_pitch_atom(
    atom: &PitchAtom,
    part_id: &str,
    tick: ScoreTick,
    spine: &FormSpine,
) -> PitchSpec {
    match atom {
        PitchAtom::Scientific { midi, .. } => PitchSpec::Midi(*midi),
        PitchAtom::Mute(_) => PitchSpec::Midi(40.0),
        PitchAtom::ChordDegree {
            degree,
            accidental,
            octave,
            ..
        } => {
            if *accidental == 0
                && (*degree == 1 || *degree == 3 || *degree == 5 || *degree == 7 || *degree == 9)
            {
                let idx = match *degree {
                    1 => 0,
                    3 => 1,
                    5 => 2,
                    7 => 3,
                    9 => 4,
                    _ => 0,
                };
                if spine.chord_at(part_id, tick).is_some() {
                    return PitchSpec::ChordDegree {
                        degree: idx,
                        octave: *octave,
                    };
                }
            }
            if let Some(key) = spine.key {
                let zero_based = (*degree as i16) - 1;
                return PitchSpec::Midi(key.degree_to_midi(zero_based, *accidental, *octave));
            }
            const MAJ: [i32; 7] = [0, 2, 4, 5, 7, 9, 11];
            let z = (*degree as i32 - 1).rem_euclid(7) as usize;
            let oct_shift = (*degree as i32 - 1).div_euclid(7);
            let midi = (*octave as i32 + 1 + oct_shift) * 12 + MAJ[z] + *accidental as i32;
            PitchSpec::Midi(midi as f64)
        }
    }
}

fn duration_to_ticks(d: DurationSpec) -> ScoreTick {
    ScoreTick::from_beats_exact(d.beats_numer, d.beats_denom).unwrap_or_else(|_| {
        let ticks = ((d.beats_numer as f64 / d.beats_denom.max(1) as f64) * CANONICAL_PPQ as f64)
            .round() as i64;
        ScoreTick(ticks.max(1))
    })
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

fn tempo_spec_to_curve(
    spec: &TempoSpec,
    mod_key: &str,
    section_start: ScoreTick,
    eval: &mut Evaluator,
    issues: &mut Option<&mut Vec<Diagnostic>>,
) -> TempoCurve {
    match spec {
        TempoSpec::Constant(bpm) => TempoCurve::ConstantBpm(*bpm),
        TempoSpec::Ramp { start_bpm, end_bpm } => TempoCurve::LinearRamp {
            start_bpm: *start_bpm,
            end_bpm: *end_bpm,
        },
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

fn alloc_def_id(next: &mut u64) -> DefId {
    let id = *next;
    *next += 1;
    DefId(id)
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
    let mut track_vocal_opts: Vec<Option<VocalSynthOptions>> = Vec::with_capacity(track_decls.len());
    let mut track_inserts_eval: Vec<Vec<(DeviceVal, ByteSpan)>> =
        Vec::with_capacity(track_decls.len());
    let mut track_sends_eval: Vec<Vec<SendRoute>> = Vec::with_capacity(track_decls.len());
    let mut bus_inserts_eval: Vec<Vec<(DeviceVal, ByteSpan)>> =
        Vec::with_capacity(bus_decls.len());
    let mut bus_sends_eval: Vec<Vec<SendRoute>> = Vec::with_capacity(bus_decls.len());
    let mut bus_names_seen: BTreeSet<String> = BTreeSet::new();
    let mut all_sidechain_targets: BTreeSet<String> = BTreeSet::new();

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
    let track_names: BTreeSet<String> = track_decls.iter().map(|(_, t)| t.name.name.clone()).collect();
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
                track_inst_aliases
                    .insert(format!("{pad_key}.{}", pad_inst_val.short_name), pad_inst_id);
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
        let pan = tr
            .pan
            .as_ref()
            .and_then(|e| eval_or_report(mk, e, eval, diagnostics))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .clamp(-1.0, 1.0) as f32;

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
    for (((mk, b), fx_vals_all), extra_bus_sends) in bus_decls
        .iter()
        .zip(bus_inserts_eval)
        .zip(bus_sends_eval)
    {
        explicit_buses.insert(b.name.name.clone());
        let bus_in_nid = bus_nodes[&b.name.name];

        let gain_db = eval_fader_db(mk, b.gain_db.as_ref(), eval, diagnostics);
        let pan = b
            .pan
            .as_ref()
            .and_then(|e| eval_or_report(mk, e, eval, diagnostics))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .clamp(-1.0, 1.0) as f32;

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
            let hint = if available.is_empty() {
                String::new()
            } else {
                format!("; available targets under `{}`: {}", full_path[0], available.join(", "))
            };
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
        let pidx = if let Some(idx) = resolve_param_idx(&dev.spec, param_name) {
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
        let (target_node, param) = (dev.node_id, pidx);

        let is_beat_synced_time_param = (dev.spec.type_id == "fx.delay" && pidx == ParamIdx(0))
            || (dev.spec.type_id == "fx.stutter" && pidx == ParamIdx(1));
        let bpm_for_sync = eval.current_bpm();

        match &auto.body {
            AutomateBody::Ramp { from, to, smooth } => {
                let eval_endpoint = |expr: &Expr, default_val: f32, eval: &mut Evaluator| -> f32 {
                    match eval.eval_in_module(mk, expr, &BTreeMap::new()) {
                        Ok(Value::Num {
                            value,
                            dim: DimHint::Ticks,
                        }) if is_beat_synced_time_param => {
                            ((value / CANONICAL_PPQ as f64) * 60.0 / bpm_for_sync) as f32
                        }
                        Ok(v) => v.as_f64().unwrap_or(default_val as f64) as f32,
                        Err(_) => default_val,
                    }
                };
                let from_value = eval_endpoint(from, 0.0, eval);
                let to_value = eval_endpoint(to, 1.0, eval);
                for sec in automation_sections(&spine, auto.section.as_ref(), mk, diagnostics) {
                    let bt = sec.meter.bar_ticks();
                    let span = match &auto.bars {
                        Some(r) => TickSpan {
                            start: ScoreTick(
                                sec.span.start.0 + (r.start_bar.saturating_sub(1) as i64) * bt.0,
                            ),
                            end: ScoreTick(
                                sec.span.start.0 + (r.end_bar.saturating_sub(1) as i64) * bt.0,
                            ),
                        },
                        None => sec.span,
                    };
                    automations.push(AutomationSegment {
                        target_node,
                        node_path: full_path.join("."),
                        param,
                        span,
                        from_value,
                        to_value,
                        smooth: *smooth,
                        waypoints: Vec::new(),
                    });
                }
            }
            AutomateBody::Curve(curve_expr) => {
                if let Ok(Value::Curve(c)) = eval.eval_in_module(mk, curve_expr, &BTreeMap::new()) {
                    let base_tick = auto
                        .section
                        .as_ref()
                        .and_then(|sr| {
                            automation_sections(&spine, Some(sr), mk, diagnostics)
                                .first()
                                .map(|s| s.span.start)
                        })
                        .unwrap_or(ScoreTick::ZERO);
                    let ramp = c.interp != CurveInterp::Step;
                    let is_smooth = c.interp == CurveInterp::Smooth;
                    let waypoints: Vec<(ScoreTick, f32, bool)> = c
                        .points
                        .iter()
                        .map(|&(x, y)| {
                            let t = if c.x_dim == DimHint::Ticks {
                                x.round() as i64
                            } else {
                                (x * CANONICAL_PPQ as f64).round() as i64
                            };
                            (ScoreTick(base_tick.0 + t), y as f32, ramp)
                        })
                        .collect();
                    let span = TickSpan {
                        start: waypoints.first().map_or(base_tick, |w| w.0),
                        end: waypoints.last().map_or(base_tick, |w| w.0),
                    };
                    let from_value = waypoints.first().map_or(0.0, |w| w.1);
                    let to_value = waypoints.last().map_or(from_value, |w| w.1);
                    automations.push(AutomationSegment {
                        target_node,
                        node_path: full_path.join("."),
                        param,
                        span,
                        from_value,
                        to_value,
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
            if xs.len() == 2 && matches!(xs[0], Value::Num { .. }) && matches!(xs[1], Value::Num { .. })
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
                PitchSpec::ChordDegree { .. } => continue,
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
                    tone_meta,
                    gestures: perf.gestures.clone(),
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
        Ok(Value::PatchRef { name, compiled }) => {
            DeviceVal::from_compiled_patch(name, Rc::unwrap_or_clone(compiled))
        }
        Err(msg) => {
            diagnostics.push(Diagnostic {
                code: "E0302".to_owned(),
                severity: DiagnosticSeverity::Error,
                file: mod_key.to_owned(),
                span: expr.span,
                message: msg,
            });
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
            diagnostics.push(Diagnostic {
                code: "E0302".to_owned(),
                severity: DiagnosticSeverity::Error,
                file: mod_key.to_owned(),
                span: expr.span,
                message: msg,
            });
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
        Err(msg) => ("E0302", msg),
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

fn eval_fx_chain_values(
    mod_key: &str,
    expr: &Expr,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<DeviceVal> {
    let mut out = Vec::new();
    match eval.eval_in_module(mod_key, expr, &BTreeMap::new()) {
        Ok(v) => collect_fx_values(v, &mut out),
        Err(msg) => {
            diagnostics.push(Diagnostic {
                code: "E0302".to_owned(),
                severity: DiagnosticSeverity::Error,
                file: mod_key.to_owned(),
                span: expr.span,
                message: msg,
            });
        }
    }
    out
}

fn collect_fx_values(val: Value, out: &mut Vec<DeviceVal>) {
    match val {
        Value::Device(d) => out.push(Rc::unwrap_or_clone(d)),
        Value::PatchRef { name, compiled } => {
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
                    if let Some(bus_id) = r.get("bus").or_else(|| r.get("bus_id")).and_then(Value::as_str) {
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

fn lower_check_rules_decl(
    target: &Ident,
    rules_ast: &[CheckRuleAst],
    mod_key: &str,
    eval: &mut Evaluator,
) -> TypeGateDecl {
    let mut rules = Vec::new();
    for r in rules_ast {
        match r.name.name.as_str() {
            "prosody" => {
                let max_phrase_s = r
                    .args
                    .first()
                    .and_then(|a| eval_num(mod_key, &a.value, eval))
                    .unwrap_or(5.5);
                rules.push(GateRule::Prosody { max_phrase_s });
            }
            "range" => {
                if let Some(arg) = r.args.first() {
                    if let Some((lo, hi)) = eval_range_pair(mod_key, &arg.value, eval) {
                        rules.push(GateRule::PitchRange {
                            min_midi: lo,
                            max_midi: hi,
                        });
                    }
                }
            }
            "monophonic" => {
                let max_overlap_ticks = r
                    .args
                    .first()
                    .and_then(|a| {
                        eval.eval_in_module(mod_key, &a.value, &BTreeMap::new())
                            .ok()
                            .and_then(|v| v.as_ticks())
                    })
                    .unwrap_or(0)
                    .max(0) as u64;
                rules.push(GateRule::Monophonic { max_overlap_ticks });
            }
            "overrun" | "sample_overrun" => {
                rules.push(GateRule::SampleOverrun);
            }
            "lufs" => {
                if let Some(arg) = r.args.first() {
                    if let Some((min_lufs, max_lufs)) = eval_range_pair(mod_key, &arg.value, eval) {
                        rules.push(GateRule::LufsRange { min_lufs, max_lufs });
                    }
                }
            }
            "lra" => {
                let max_lu = r
                    .args
                    .first()
                    .and_then(|a| eval_num(mod_key, &a.value, eval))
                    .unwrap_or(10.0);
                rules.push(GateRule::LraMax { max_lu });
            }
            "true_peak" => {
                let max_dbtp = r
                    .args
                    .first()
                    .and_then(|a| eval_num(mod_key, &a.value, eval))
                    .unwrap_or(-1.0);
                rules.push(GateRule::TruePeakMax { max_dbtp });
            }
            "crest" => {
                let min_db = r
                    .args
                    .first()
                    .and_then(|a| eval_num(mod_key, &a.value, eval))
                    .unwrap_or(8.0);
                rules.push(GateRule::CrestFactorMin { min_db });
            }
            "ltas" => {
                let (low_hz, high_hz) = r
                    .args
                    .first()
                    .and_then(|a| eval_range_pair(mod_key, &a.value, eval))
                    .map(|(a, b)| (a as f32, b as f32))
                    .unwrap_or((60.0, 200.0));
                let (min_db, max_db) = r
                    .args
                    .get(1)
                    .and_then(|a| eval_range_pair(mod_key, &a.value, eval))
                    .unwrap_or((-24.0, -6.0));
                rules.push(GateRule::LtasBand {
                    low_hz,
                    high_hz,
                    min_db,
                    max_db,
                });
            }
            "ms_ratio" => {
                let (min_db, max_db) = r
                    .args
                    .first()
                    .and_then(|a| eval_range_pair(mod_key, &a.value, eval))
                    .unwrap_or((-6.0, 0.0));
                rules.push(GateRule::MidSideRatio { min_db, max_db });
            }
            "sub_mono_corr" => {
                let cutoff_hz = r
                    .args
                    .first()
                    .and_then(|a| eval_num(mod_key, &a.value, eval))
                    .unwrap_or(150.0) as f32;
                let min_corr = r
                    .args
                    .get(1)
                    .and_then(|a| eval_num(mod_key, &a.value, eval))
                    .unwrap_or(0.95);
                rules.push(GateRule::SubMonoCorr {
                    cutoff_hz,
                    min_corr,
                });
            }
            "stem_null" => {
                let max_diff_db = r
                    .args
                    .first()
                    .and_then(|a| eval_num(mod_key, &a.value, eval))
                    .unwrap_or(-90.0);
                rules.push(GateRule::StemNull { max_diff_db });
            }
            _ => {}
        }
    }
    TypeGateDecl {
        target: target.name.clone(),
        rules,
    }
}

fn eval_num(mod_key: &str, expr: &Expr, eval: &mut Evaluator) -> Option<f64> {
    eval.eval_in_module(mod_key, expr, &BTreeMap::new())
        .ok()
        .and_then(|v| v.as_f64())
}

fn eval_range_pair(mod_key: &str, expr: &Expr, eval: &mut Evaluator) -> Option<(f64, f64)> {
    match eval.eval_in_module(mod_key, expr, &BTreeMap::new()).ok()? {
        Value::Range { start, end, .. } => Some((start, end)),
        _ => None,
    }
}

#[allow(dead_code)]
fn _unused_helper(_: CurveVal, _: f64, _: UnitSuffix) -> f64 {
    normalize_unit_value(0.0, UnitSuffix::None)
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
        let verse_vm = ws.section_voice_mode_at("lead_vox", verse_span.start).unwrap();
        let chorus_vm = ws.section_voice_mode_at("lead_vox", chorus_span.start).unwrap();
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
        let dev_opts = ws.device_vocal_opts.get(&inst_node).expect("device vocal opts");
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
        let dev_opts = ws.device_vocal_opts.get(&inst_node).expect("device vocal opts");
        assert_eq!(dev_opts.prompt_wav.as_deref(), Some("prompts/record.wav"));
        assert_eq!(dev_opts.prompt_text.as_deref(), Some("ah oh"));
        assert_eq!(dev_opts.control_mode.as_deref(), Some("melody"));
        assert!((dev_opts.cfg.unwrap() - 3.8).abs() < 1e-4);
        assert_eq!(dev_opts.steps, Some(44));
        assert_eq!(dev_opts.seed, Some(123));
        assert!((dev_opts.phrase_gap_s.unwrap() - 0.7).abs() < 1e-6);

        let sec_vm = ws.section_voice_mode_at("lead_vox", ScoreTick::ZERO).unwrap();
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
        let bar2 = ws.section_voice_mode_at("lead_vox", ScoreTick(bar)).unwrap();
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
