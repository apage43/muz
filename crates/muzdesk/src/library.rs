//! Recursive piece library scanner (`desk.toml`, `$MZ_LIBRARY`, `../muz2-projects`,
//! CWD, `examples/`, `revisions/v*`), multi-piece library launch resolver, and
//! searchable `Ctrl+K` piece switcher modal state.

use rune::TextEdit;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

/// Lightweight syntax-only summary of one `.mz` file used to discover playable
/// Library targets without running full score evaluation, `check` rules, or
/// audio/sample loading across hundreds of files at startup.
#[derive(Clone, Debug)]
struct AstFileSummary {
    has_form: bool,
    parts: Vec<String>,
    tracks: Vec<(String, Option<String>, String)>,
    buses: Vec<String>,
    local_uses: Vec<PathBuf>,
    missing_local_use: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TargetProbe {
    Playable,
    FormOnly,
    Invalid,
}

fn summarize_mz_file(
    path: &Path,
    cache: &mut HashMap<PathBuf, Option<AstFileSummary>>,
) -> Option<AstFileSummary> {
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if let Some(cached) = cache.get(&key) {
        return cached.clone();
    }
    let summary = std::fs::read_to_string(&key).ok().and_then(|src| {
        let parsed = muz_syntax::parse(&key.to_string_lossy(), &src);
        if parsed
            .diagnostics
            .iter()
            .any(|d| d.severity == muz_types::DiagnosticSeverity::Error)
        {
            return None;
        }
        let parent = key.parent().unwrap_or_else(|| Path::new(""));
        let mut has_form = false;
        let mut parts = Vec::new();
        let mut tracks = Vec::new();
        let mut buses = Vec::new();
        let mut local_uses = Vec::new();
        let mut missing_local_use = false;
        for item in &parsed.file.items {
            match item {
                muz_syntax::Item::Form(_) => has_form = true,
                muz_syntax::Item::Part(p) => parts.push(p.name.name.clone()),
                muz_syntax::Item::Track(t) => tracks.push((
                    t.name.name.clone(),
                    t.part.as_ref().map(|id| id.name.clone()),
                    t.output_bus.name.clone(),
                )),
                muz_syntax::Item::Bus(b) => buses.push(b.name.name.clone()),
                muz_syntax::Item::Use(u) => {
                    let raw = u.path.trim();
                    let is_relative = raw.starts_with("./") || raw.starts_with("../");
                    let is_stdlib = raw.starts_with("std/") || raw.starts_with("packs/");
                    if is_relative || (!is_stdlib && raw.ends_with(".mz")) {
                        let candidate = parent.join(raw);
                        if candidate.is_file() {
                            local_uses.push(candidate.canonicalize().unwrap_or(candidate));
                        } else if is_relative {
                            missing_local_use = true;
                        }
                    }
                }
                _ => {}
            }
        }
        Some(AstFileSummary {
            has_form,
            parts,
            tracks,
            buses,
            local_uses,
            missing_local_use,
        })
    });
    cache.insert(key, summary.clone());
    summary
}

fn probe_target_ast(
    target: &Path,
    dir: &Path,
    dir_files: &[PathBuf],
    cache: &mut HashMap<PathBuf, Option<AstFileSummary>>,
) -> TargetProbe {
    let spine = dir.join("spine.mz");
    let canonical_spine = spine.is_file().then(|| spine.canonicalize().unwrap_or(spine));
    let mut queue: Vec<(PathBuf, bool)> = Vec::new();
    if target == dir {
        queue.extend(dir_files.iter().cloned().map(|p| (p, true)));
    } else {
        let canonical_target = target.canonicalize().unwrap_or_else(|_| target.to_path_buf());
        queue.push((canonical_target.clone(), true));
        if let Some(sp) = &canonical_spine
            && sp != &canonical_target
        {
            queue.push((sp.clone(), false));
        }
    }

    let mut visited: HashMap<PathBuf, bool> = HashMap::new();
    let mut has_form = false;
    let mut part_names = HashSet::new();
    let mut track_names = HashSet::new();
    let mut bus_names = HashSet::new();
    let mut track_refs: Vec<(Option<String>, String)> = Vec::new();
    let mut has_explicit_musical_decl = false;

    while let Some((file, explicit)) = queue.pop() {
        let canonical = file.canonicalize().unwrap_or(file);
        if let Some(&prev_explicit) = visited.get(&canonical) {
            if prev_explicit || !explicit {
                continue;
            }
            // Re-visited via an explicit `use` after implicit spine load.
            visited.insert(canonical.clone(), true);
            if let Some(summary) = summarize_mz_file(&canonical, cache) {
                if !summary.parts.is_empty() || !summary.tracks.is_empty() {
                    has_explicit_musical_decl = true;
                }
                for dep in summary.local_uses {
                    queue.push((dep, true));
                }
            }
            continue;
        }
        visited.insert(canonical.clone(), explicit);
        let Some(summary) = summarize_mz_file(&canonical, cache) else {
            return TargetProbe::Invalid;
        };
        if summary.missing_local_use {
            return TargetProbe::Invalid;
        }
        has_form |= summary.has_form;
        if explicit && (!summary.parts.is_empty() || !summary.tracks.is_empty()) {
            has_explicit_musical_decl = true;
        }
        for part in summary.parts {
            part_names.insert(part);
        }
        for (name, part_ref, out_bus) in summary.tracks {
            if !track_names.insert(name) {
                return TargetProbe::Invalid;
            }
            track_refs.push((part_ref, out_bus));
        }
        for bus in summary.buses {
            if !bus_names.insert(bus) {
                return TargetProbe::Invalid;
            }
        }
        for dep in summary.local_uses {
            queue.push((dep, explicit));
        }
    }

    if !has_form {
        return TargetProbe::Invalid;
    }
    if track_names.is_empty() && part_names.is_empty() {
        return TargetProbe::FormOnly;
    }
    if !has_explicit_musical_decl {
        return TargetProbe::Invalid;
    }
    for (part_ref, out_bus) in &track_refs {
        if let Some(p) = part_ref
            && !part_names.contains(p)
        {
            return TargetProbe::Invalid;
        }
        if out_bus != "master" && !bus_names.contains(out_bus) {
            return TargetProbe::Invalid;
        }
    }
    TargetProbe::Playable
}

/// Directories skipped during recursive library discovery.
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "out",
    "stems",
    "vocals",
    ".muzdesk",
    "node_modules",
    "__pycache__",
];

/// Optional user configuration loaded from `$XDG_CONFIG_HOME/mz/desk.toml`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct DeskConfig {
    pub default_library: Option<String>,
    #[serde(default)]
    pub libraries: Vec<String>,
}

impl DeskConfig {
    /// Load `$XDG_CONFIG_HOME/mz/desk.toml` if present; falls back to empty defaults.
    pub fn load() -> Self {
        let Some(cfg_dir) = muz_workspace::xdg_config_dir() else {
            return Self::default();
        };
        Self::load_from_path(&cfg_dir.join("desk.toml"))
    }

    pub fn load_from_path(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        toml::from_str(&raw).unwrap_or_default()
    }

    pub fn default_library_path(&self) -> Option<PathBuf> {
        self.default_library
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(expand_tilde)
    }

    pub fn extra_library_paths(&self) -> Vec<PathBuf> {
        self.libraries
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(expand_tilde)
            .collect()
    }
}

/// Read `$MZ_LIBRARY`.
pub fn env_library_var() -> Option<String> {
    std::env::var("MZ_LIBRARY")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

/// Expand leading `~/` against `$HOME`.
pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home);
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

/// Returns `true` when `dir` is a multi-file or structured piece directory
/// containing `spine.mz`, `piece.mz`, or `song.mz`.
pub fn is_piece_dir(dir: &Path) -> bool {
    dir.join("spine.mz").is_file()
        || dir.join("piece.mz").is_file()
        || dir.join("song.mz").is_file()
}

/// Returns `true` when `dir` directly contains at least one `.mz` file.
pub fn dir_has_direct_mz(dir: &Path) -> bool {
    std::fs::read_dir(dir).ok().is_some_and(|rd| {
        rd.flatten().any(|e| {
            let p = e.path();
            p.is_file() && p.extension().is_some_and(|ext| ext == "mz")
        })
    })
}

/// Clean root category prefix for a library directory (e.g. `muz2-projects` -> `projects`).
pub fn root_category_label(root: &Path) -> String {
    let base = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("library");
    if base == "muz2-projects" || base.ends_with("-projects") || base == "projects" {
        "projects".to_owned()
    } else if base == "examples" {
        "examples".to_owned()
    } else {
        base.to_owned()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryEntry {
    pub name: String,
    pub category: String,
    pub path: PathBuf,
    pub root: PathBuf,
    pub is_dir: bool,
    pub archived: bool,
    pub modified: SystemTime,
    pub open_requests: usize,
}

#[derive(Clone, Debug)]
pub struct PickerState {
    pub query: TextEdit,
    pub filtered: Vec<usize>,
    pub selected: usize,
}

impl PickerState {
    pub fn new(entries: &[LibraryEntry]) -> Self {
        let mut p = Self {
            query: TextEdit::new(""),
            filtered: (0..entries.len()).collect(),
            selected: 0,
        };
        p.refilter(entries);
        p
    }

    pub fn refilter(&mut self, entries: &[LibraryEntry]) {
        let q = self.query.text.trim().to_ascii_lowercase();
        let terms: Vec<_> = q.split_whitespace().collect();
        let mut ranked: Vec<(u8, usize)> = Vec::new();
        for (i, e) in entries.iter().enumerate() {
            let name = e.name.to_ascii_lowercase();
            let cat = e.category.to_ascii_lowercase();
            let path = format!("{cat}/{name}");
            // Within a slash-delimited term the components must occur in path order.
            if terms.iter().all(|term| {
                let mut rest = path.as_str();
                term.split('/').filter(|part| !part.is_empty()).all(|part| {
                    if let Some((_, suffix)) = rest.split_once(part) {
                        rest = suffix;
                        true
                    } else {
                        false
                    }
                })
            }) {
                let rank = if q.is_empty() {
                    2
                } else if name == q {
                    0
                } else if name.starts_with(&q) {
                    1
                } else {
                    2
                };
                ranked.push((rank, i));
            }
        }
        ranked.sort_by_key(|&(rank, idx)| (rank, entries[idx].archived, idx));
        self.filtered = ranked.into_iter().map(|(_, idx)| idx).collect();
        if self.selected >= self.filtered.len() {
            self.selected = 0;
        }
    }

    pub fn step(&mut self, down: bool) {
        if self.filtered.is_empty() {
            return;
        }
        if down {
            self.selected = (self.selected + 1).min(self.filtered.len() - 1);
        } else {
            self.selected = self.selected.saturating_sub(1);
        }
    }

    pub fn chosen_entry_index(&self) -> Option<usize> {
        self.filtered.get(self.selected).copied()
    }
}

/// Resolution result for `mz desk [path]` startup target selection.
#[derive(Clone, Debug)]
pub struct ResolvedLaunch {
    /// Concrete `.mz` file or piece directory to compile (`None` -> embedded fallback).
    pub compile_target: Option<PathBuf>,
    /// Primary library directory when launched on a library root (or configured default library).
    pub primary_library_root: Option<PathBuf>,
    /// True when the user explicitly passed a multi-piece library directory containing pieces.
    pub launched_on_library_dir: bool,
}

/// The roots and precedence used by startup and by subsequent refreshes.
#[derive(Clone, Debug)]
pub struct LibraryQuery {
    pub explicit: Option<PathBuf>,
    pub config: DeskConfig,
    pub env_library: Option<String>,
    pub cwd: Option<PathBuf>,
}

impl LibraryQuery {
    pub fn for_launch(explicit: Option<&Path>) -> Self {
        Self {
            explicit: explicit.map(Path::to_owned),
            config: DeskConfig::load(),
            env_library: env_library_var(),
            cwd: std::env::current_dir().ok(),
        }
    }

    pub fn scan(&self) -> (LibraryIndex, ResolvedLaunch) {
        self.scan_until(&AtomicBool::new(false), |_, _| {})
            .expect("synchronous library scan completes")
    }

    pub fn scan_until(
        &self,
        cancel: &AtomicBool,
        on_direct_piece: impl FnOnce(&Path, muz_score::CompiledWorkspace),
    ) -> Option<(LibraryIndex, ResolvedLaunch)> {
        let explicit = self.explicit.as_deref();
        let base = self.cwd.as_deref().unwrap_or_else(|| Path::new("."));
        let primary = explicit.filter(|p| p.is_dir());
        let default = self.config.default_library_path();
        let env_roots: Vec<_> = self
            .env_library
            .as_deref()
            .unwrap_or("")
            .split(':')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(expand_tilde)
            .collect();
        let mut roots = Vec::new();
        if let Some(p) = primary {
            roots.push(p.to_owned());
        }
        roots.extend(default.iter().cloned());
        roots.extend(self.config.extra_library_paths());
        roots.extend(env_roots.iter().cloned());
        roots.push(base.join("../muz2-projects"));
        if dir_has_direct_mz(base) {
            roots.push(base.to_owned());
        }
        roots.push(base.join("examples"));
        if let Some(dir) = explicit.filter(|p| p.is_file()).and_then(Path::parent) {
            roots.push(
                if dir.as_os_str().is_empty() {
                    base
                } else {
                    dir
                }
                .to_owned(),
            );
        }
        let direct_piece = explicit
            .filter(|dir| is_piece_dir(dir))
            .and_then(|dir| dir.canonicalize().ok());
        let index =
            LibraryIndex::discover(roots, cancel, direct_piece.as_deref(), on_direct_piece)?;
        let mut launch = ResolvedLaunch {
            compile_target: explicit.map(Path::to_owned),
            primary_library_root: None,
            launched_on_library_dir: false,
        };
        if let Some(p) = explicit {
            if p.is_dir() {
                launch = index.directory_launch(p);
            }
        } else {
            let under = |p: &Path| p.canonicalize().ok();
            let chosen = default
                .as_deref()
                .and_then(under)
                .and_then(|p| {
                    most_recent(index.entries.iter().filter(|e| e.path.starts_with(&p)))
                        .map(|e| (p, e))
                })
                .or_else(|| {
                    let dirs: Vec<_> = env_roots.iter().filter_map(|p| under(p)).collect();
                    let entry = most_recent(
                        index
                            .entries
                            .iter()
                            .filter(|e| dirs.iter().any(|d| e.path.starts_with(d))),
                    )?;
                    Some((dirs.into_iter().find(|d| entry.path.starts_with(d))?, entry))
                });
            if let Some((root, entry)) = chosen {
                launch.compile_target = Some(entry.path.clone());
                launch.primary_library_root = Some(root);
            } else if dir_has_direct_mz(base) {
                launch = index.directory_launch(base);
                launch.launched_on_library_dir = false;
            } else {
                let example = base.join("examples/centrifuge_band.mz");
                launch.compile_target = example.is_file().then_some(example);
            }
        }
        Some((index, launch))
    }
}

#[derive(Clone, Debug, Default)]
pub struct LibraryState {
    pub entries: Vec<LibraryEntry>,
    pub folders: Vec<(PathBuf, PathBuf)>,
    pub tree: crate::library_tree::LibraryTree,
    pub active_path: Option<PathBuf>,
    active_label: Option<(String, String)>,
    pub primary_root_label: Option<String>,
    pub drawer_open: bool,
    pub picker: Option<PickerState>,
}

impl LibraryState {
    pub fn install(&mut self, index: LibraryIndex, primary: Option<&Path>) {
        self.entries = index.entries;
        self.folders = index.folders;
        self.primary_root_label = primary
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned());
        self.tree
            .rebuild(&self.entries, &self.folders, self.active_path.as_deref());
        self.update_active_label();
        if let Some(picker) = &mut self.picker {
            picker.refilter(&self.entries);
        }
    }

    pub fn activate(&mut self, path: &Path) {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        self.tree.reveal(&path);
        self.active_path = Some(path);
        self.update_active_label();
    }

    fn update_active_label(&mut self) {
        self.active_label = self.active_path.as_deref().map(|path| {
            crate::library_tree::active_target_display(&self.entries, Some(path), None, "")
        });
    }

    pub fn target_display(
        &self,
        compile_target: Option<&Path>,
        piece_name: &str,
    ) -> (String, String) {
        self.active_label.clone().unwrap_or_else(|| {
            crate::library_tree::active_target_display(
                &[],
                self.active_path.as_deref(),
                compile_target,
                piece_name,
            )
        })
    }

    pub fn open_picker(&mut self) {
        self.picker = Some(PickerState::new(&self.entries));
    }

    pub fn close_picker(&mut self) {
        self.picker = None;
    }

    pub fn toggle_picker(&mut self) {
        if self.picker.is_some() {
            self.picker = None;
        } else {
            self.open_picker();
        }
    }
}

/// Validated exact compiler targets. Contains no UI state and can be built on a worker.
#[derive(Debug, Default)]
pub struct LibraryIndex {
    pub entries: Vec<LibraryEntry>,
    pub folders: Vec<(PathBuf, PathBuf)>,
}

impl LibraryIndex {
    fn directory_launch(&self, path: &Path) -> ResolvedLaunch {
        let dir = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let valid = self.entries.iter().any(|e| e.path == dir);
        let descendants = || {
            self.entries
                .iter()
                .filter(|e| e.path != dir && e.path.starts_with(&dir))
        };
        // A mixed workspace can have a standalone file at its root alongside nested pieces.
        let mixed =
            !is_piece_dir(&dir) && descendants().any(|e| e.is_dir || e.path.parent() != Some(&dir));
        if (!valid || mixed)
            && let Some(entry) = most_recent(descendants())
        {
            return ResolvedLaunch {
                compile_target: Some(entry.path.clone()),
                primary_library_root: Some(dir),
                launched_on_library_dir: true,
            };
        }
        ResolvedLaunch {
            compile_target: Some(path.to_owned()),
            primary_library_root: None,
            launched_on_library_dir: false,
        }
    }

    fn discover(
        roots: Vec<PathBuf>,
        cancel: &AtomicBool,
        direct_piece: Option<&Path>,
        on_direct_piece: impl FnOnce(&Path, muz_score::CompiledWorkspace),
    ) -> Option<Self> {
        let mut notify_direct = Some(on_direct_piece);
        let mut index = Self::default();
        let mut seen = BTreeSet::new();
        let mut ast_cache: HashMap<PathBuf, Option<AstFileSummary>> = HashMap::new();
        for root in roots {
            let Ok(root) = root.canonicalize() else {
                continue;
            };
            let mut pending = vec![root.clone()];
            while let Some(dir) = pending.pop() {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                if !seen.insert(dir.clone()) {
                    continue;
                }
                let Ok(children) = std::fs::read_dir(&dir) else {
                    continue;
                };
                let mut files = Vec::new();
                for child in children.flatten() {
                    let Ok(kind) = child.file_type() else {
                        continue;
                    };
                    let path = child.path();
                    if kind.is_dir() {
                        let name = child.file_name();
                        let name = name.to_string_lossy();
                        if !name.starts_with('.') && !SKIP_DIRS.contains(&name.as_ref()) {
                            pending.push(path);
                        }
                    } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "mz") {
                        files.push(path);
                    }
                }
                if files.is_empty() {
                    continue;
                }
                files.sort();

                let latest = files
                    .iter()
                    .map(|p| modified(p))
                    .max()
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                for path in std::iter::once(&dir).chain(&files) {
                    if cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    match probe_target_ast(path, &dir, &files, &mut ast_cache) {
                        TargetProbe::Playable => {}
                        TargetProbe::FormOnly => {
                            if path == &dir && is_piece_dir(&dir) {
                                index.folders.push((root.clone(), dir.clone()));
                            }
                            continue;
                        }
                        TargetProbe::Invalid => continue,
                    }
                    // Start the explicitly requested piece as soon as it validates, even
                    // when its revisions or other configured libraries take longer to scan.
                    if Some(path.as_path()) == direct_piece
                        && let Some(notify) = notify_direct.take()
                        && let Ok(ws) = muz_score::compile_target(path)
                    {
                        notify(path, ws);
                    }
                    let is_dir = path == &dir;
                    let relative = path.strip_prefix(&root).unwrap_or(path);
                    let parent = relative.parent().unwrap_or(Path::new(""));
                    let mut category = root_category_label(&root);
                    if !parent.as_os_str().is_empty() {
                        category.push('/');
                        category.push_str(&parent.to_string_lossy().replace('\\', "/"));
                    }
                    let archived = relative
                        .components()
                        .any(|c| is_archive_folder(Path::new(c.as_os_str())))
                        || is_archive_folder(&root);
                    index.entries.push(LibraryEntry {
                        name: path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned(),
                        category,
                        root: root.clone(),
                        path: path.clone(),
                        archived,
                        is_dir,
                        modified: if is_dir { latest } else { modified(path) },
                        open_requests: if is_dir { count_open_requests(&dir) } else { 0 },
                    });
                }
            }
        }
        index.entries.sort_by(|a, b| {
            (&a.archived, &a.category, &a.name, &a.path).cmp(&(
                &b.archived,
                &b.category,
                &b.name,
                &b.path,
            ))
        });
        index.folders.sort();
        Some(index)
    }
}

pub fn is_archive_folder(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        ["revisions", "archive", "archives"]
            .iter()
            .any(|x| n.eq_ignore_ascii_case(x))
    })
}

fn modified(path: &Path) -> SystemTime {
    path.metadata()
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn most_recent<'a>(entries: impl Iterator<Item = &'a LibraryEntry>) -> Option<&'a LibraryEntry> {
    entries.max_by(|a, b| {
        b.archived
            .cmp(&a.archived)
            .then(a.modified.cmp(&b.modified))
            .then(a.is_dir.cmp(&b.is_dir))
            .then_with(|| b.path.cmp(&a.path))
    })
}

/// Count unanswered `.muzdesk/requests/*.toml` files in a piece directory.
fn count_open_requests(piece_dir: &Path) -> usize {
    let req_dir = piece_dir.join(".muzdesk/requests");
    if !req_dir.is_dir() {
        return 0;
    }
    let answered: BTreeSet<String> = std::fs::read_dir(piece_dir.join(".muzdesk/answers"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let raw = std::fs::read_to_string(e.path()).ok()?;
            let ans: muz_proto::AnswerRecord = toml::from_str(&raw).ok()?;
            Some(ans.request_ulid)
        })
        .collect();
    std::fs::read_dir(req_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "toml"))
        .filter(|e| {
            let Ok(raw) = std::fs::read_to_string(e.path()) else {
                return false;
            };
            let Ok(req) = toml::from_str::<muz_proto::RequestRecord>(&raw) else {
                return false;
            };
            !answered.contains(&req.ulid)
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DeskState;
    use muz_types::{CANONICAL_PPQ, ScoreTick};
    use std::fs;
    use std::time::{Duration, Instant};

    const SPINE: &str = "piece study\nmeter 4/4\ntempo 120bpm\nform main:4\n";
    const PART: &str = "part tone in main : Poly { score { | C4:w | * 4 } }\n";
    const TRACK: &str = "track lead = tone -> synth.studio() -> master\n";

    fn write(path: &Path, source: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }

    fn library_query(root: &Path) -> LibraryQuery {
        LibraryQuery {
            explicit: Some(root.to_owned()),
            config: DeskConfig::default(),
            env_library: None,
            cwd: Some(root.to_owned()),
        }
    }

    fn mixes(dir: &Path) -> (PathBuf, PathBuf) {
        write(&dir.join("spine.mz"), SPINE);
        let a = dir.join("mix_a.mz");
        let b = dir.join("mix_b.mz");
        for (path, part) in [(&a, "tone_a"), (&b, "tone_b")] {
            write(path, &format!("{PART}{TRACK}").replace("tone", part));
        }
        (a, b)
    }

    #[test]
    fn exact_targets_in_nested_workspace_and_deep_revisions() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let root = workspace.as_path();
        write(&root.join("spine.mz"), SPINE);
        let bench = root.join("group/bench");
        let (a, b) = mixes(&bench);
        let split = root.join("group/split");
        write(&split.join("spine.mz"), SPINE);
        write(&split.join("part.mz"), PART);
        write(&split.join("route.mz"), TRACK);
        let single = root.join("singles/solo.mz");
        write(&single, &format!("{SPINE}{PART}{TRACK}"));
        let helper = root.join("modules/shared.mz");
        write(&helper, "let value = 2\n");
        for version in 1..=6 {
            let path = split.join(format!("revisions/v{version}/group/bench/piece.mz"));
            write(&path, &format!("{SPINE}{PART}{TRACK}"));
        }

        let errors = muz_score::compile_target(&bench).unwrap_err();
        assert!(errors.iter().any(|d| d.code == muz_types::DiagCode::E0374));
        let (index, launch) = library_query(root).scan();
        let targets: BTreeSet<_> = index.entries.iter().map(|e| e.path.as_path()).collect();
        for target in [&a, &b, &split, &single, &split.join("part.mz")] {
            assert!(targets.contains(target.as_path()), "{}", target.display());
        }
        for folder in [root, &bench, &root.join("spine.mz"), &helper] {
            assert!(!targets.contains(folder));
        }
        assert!(index.folders.contains(&(root.to_owned(), root.to_owned())));
        assert!(launch.launched_on_library_dir);
        let chosen = index
            .entries
            .iter()
            .find(|e| Some(&e.path) == launch.compile_target.as_ref())
            .unwrap();
        assert!(!chosen.archived);
        assert_eq!(
            index
                .entries
                .iter()
                .filter(|e| e.archived && e.name == "piece.mz")
                .count(),
            6
        );

        let mut picker = PickerState::new(&index.entries);
        picker.query = TextEdit::new("group/split/revisions/v6/bench/piece.mz");
        picker.refilter(&index.entries);
        assert_eq!(picker.filtered.len(), 1);
        assert!(index.entries[picker.filtered[0]].archived);
        for direct in [&a, &split, &single] {
            assert_eq!(
                library_query(direct).scan().1.compile_target.as_ref(),
                Some(direct)
            );
        }
        let variants = library_query(&bench).scan().1;
        assert!(variants.launched_on_library_dir);
        assert!([a, b].contains(&variants.compile_target.unwrap()));
    }

    #[test]
    fn playable_directory_and_both_its_playable_files_are_selectable() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        write(&dir.join("spine.mz"), SPINE);
        for name in ["first", "second"] {
            let source = format!("{PART}{TRACK}")
                .replace("tone", name)
                .replace("track lead", &format!("track {name}"));
            write(&dir.join(format!("{name}.mz")), &source);
        }
        let (index, launch) = library_query(dir).scan();
        assert_eq!(launch.compile_target.as_deref(), Some(dir));
        assert_eq!(
            index
                .entries
                .iter()
                .filter(|entry| entry.path.starts_with(dir))
                .count(),
            3
        );
        for name in ["first.mz", "second.mz"] {
            assert!(
                index
                    .entries
                    .iter()
                    .any(|e| !e.is_dir && e.path == dir.join(name))
            );
        }
    }

    #[test]
    fn interactive_directory_launch_and_refresh_use_the_requested_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let (a, b) = mixes(&temp.path().join("group/bench"));
        let mut st = DeskState::load_shell_for_interactive(Some(temp.path()), true);
        assert!(st.library.entries.is_empty());
        st.start_runtime(None, false);
        wait_for_load(&mut st);
        assert!(st.library.drawer_open);
        assert!([&a, &b].contains(&st.compile_target_path.as_ref().unwrap()));
        let first = st.compile_target_path.clone();
        let new_file = temp.path().join("later/solo.mz");
        write(&new_file, &format!("{SPINE}{PART}{TRACK}"));
        st.library.open_picker();
        st.refresh_library();
        st.refresh_library();
        let deadline = Instant::now() + Duration::from_secs(8);
        while !st.library.entries.iter().any(|e| e.path == new_file) {
            assert!(Instant::now() < deadline);
            st.poll_background_jobs();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(st.compile_target_path, first);
        assert!(st.library.drawer_open && st.library.picker.is_some());
        st.shutdown();
    }

    fn wait_for_load(state: &mut DeskState) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while state.is_piece_loading() {
            assert!(
                Instant::now() < deadline,
                "{:?}",
                state.piece_loading_summary()
            );
            state.poll_background_jobs();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(state.error_banner.is_none(), "{:?}", state.error_banner);
    }

    #[test]
    fn picker_enter_opens_a_revision_outside_the_drawer_filter() {
        use rune::{
            Key, KeyEvent, Mods,
            runtime::{Env, Runtime},
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let bench = root.join("group/bench");
        mixes(&bench);
        let archive = bench.join("revisions/v5/solo.mz");
        write(&archive, &format!("{SPINE}{PART}{TRACK}"));
        let mut state =
            DeskState::load_with_env(Some(root), true, &DeskConfig::default(), None, Some(root));
        assert!(!state.library.tree.is_expanded(&bench.join("revisions")));
        state.library.tree.set_filter_text("mix_a");
        let mut rt = Runtime::new(
            state,
            crate::view::desk_view,
            (1680.0, 980.0),
            Env::new(true, 1.0),
        );
        rt.on_key = Some(crate::keys::on_key);
        rt.frame(0.0);
        rt.key(KeyEvent {
            key: Key::Command('k'),
            mods: Mods {
                ctrl: true,
                ..Default::default()
            },
        });
        rt.frame(0.016);
        let key = |key| KeyEvent {
            key,
            mods: Mods::default(),
        };
        for ch in "revisions/v5/solo.mz".chars() {
            rt.key(key(Key::Text(ch.to_string())));
        }
        rt.frame(0.032);
        assert_eq!(rt.state.library.picker.as_ref().unwrap().filtered.len(), 1);
        rt.key(key(Key::Enter));
        rt.frame(0.048);
        wait_for_load(&mut rt.state);
        assert_eq!(rt.state.compile_target_path.as_ref(), Some(&archive));
        assert_eq!(
            rt.state.library.tree.focused_path(),
            Some(archive.as_path())
        );
        assert!(
            rt.state
                .library
                .tree
                .visible_rows()
                .iter()
                .any(|r| r.path == archive)
        );
        rt.state.shutdown();
    }

    #[test]
    fn library_switch_restores_exact_engine_tick_and_transport_for_shared_spine() {
        let temp = tempfile::tempdir().unwrap();
        let bench = temp.path().join("group/bench");
        let (a, b) = mixes(&bench);
        let mut state = DeskState::load_with_env(
            Some(temp.path()),
            true,
            &DeskConfig::default(),
            None,
            Some(temp.path()),
        );
        state.start_runtime(None, false);
        wait_for_load(&mut state);
        state.open_piece_path(&a);
        wait_for_load(&mut state);
        let tick = ScoreTick(CANONICAL_PPQ * 5 + 7);
        state.seek_to_tick(tick);
        let mut rt = rune::runtime::Runtime::new(
            state,
            crate::view::desk_view,
            (1680.0, 980.0),
            rune::runtime::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(0.016);
        let key = format!("{}-body", crate::library_tree::row_key_for_path(&b));
        let (rect, _) = rt
            .presented(&key)
            .expect("sibling mix is visible in the drawer");
        let x = rect[0] + rect[2] / 2.0;
        let y = rect[1] + rect[3] / 2.0;
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.032);
        rt.frame(0.048);
        assert!(
            rt.state.loading_piece_label.is_some(),
            "click on sibling starts a compile"
        );
        let state = &mut rt.state;
        wait_for_load(state);
        assert_eq!(state.compile_target_path.as_ref(), Some(&b));
        assert!(state.workspace.parts.contains_key("tone_b"));
        assert_eq!(state.playhead_tick(), tick);
        let engine = state.services.engine.as_ref().unwrap();
        assert_eq!(engine.telemetry().current_tick, tick.0);
        assert_eq!(engine.telemetry().playing, 0);

        let (other, _) = mixes(&temp.path().join("other"));
        state.play();
        state.open_piece_path(&other);
        state.open_piece_path(&a);
        wait_for_load(state);
        assert_eq!(state.compile_target_path.as_ref(), Some(&a));
        assert!(state.workspace.parts.contains_key("tone_a"));
        assert!(state.playing);
        let deadline = Instant::now() + Duration::from_secs(2);
        let engine = state.services.engine.as_ref().unwrap();
        while engine.telemetry().playing == 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(engine.telemetry().current_tick >= tick.0);

        // Identical titles and form in a different project do not link its transport.
        state.open_piece_path(&other);
        wait_for_load(state);
        assert_eq!(state.playhead_tick(), ScoreTick::ZERO);
        assert!(!state.playing);
        // A changed bar map in the same physical spine also resets the transport.
        state.open_piece_path(&a);
        wait_for_load(state);
        state.seek_to_tick(tick);
        state.play();
        write(
            &bench.join("spine.mz"),
            &SPINE
                .replace("120bpm", "108bpm")
                .replace("main:4", "main:8"),
        );
        state.open_piece_path(&b);
        wait_for_load(state);
        assert_eq!(state.compile_target_path.as_ref(), Some(&b));
        assert_eq!(
            state
                .services
                .engine
                .as_ref()
                .unwrap()
                .telemetry()
                .current_tick,
            0
        );
        assert!(!state.playing);
        state.shutdown();
    }
}
