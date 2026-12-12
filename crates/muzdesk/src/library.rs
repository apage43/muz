//! Recursive piece library scanner (`desk.toml`, `$MZ_LIBRARY`,
//! CWD, `examples/`, `revisions/v*`), multi-piece library launch resolver, and
//! searchable `Ctrl+K` piece switcher modal state.

use rune::TextEdit;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

/// Syntax-only health of a target. Full compile diagnostics are produced on open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryHealth {
    Playable,
    Broken(String),
}

enum TargetProbe {
    Entry(EntryHealth),
    FormOnly,
    Invalid,
}

#[derive(Default)]
struct AstCache {
    canonical: HashMap<PathBuf, PathBuf>,
    files: HashMap<PathBuf, Result<std::sync::Arc<muz_syntax::SourceFile>, String>>,
    imports: HashMap<(PathBuf, PathBuf, String), Result<PathBuf, String>>,
}

impl AstCache {
    fn identity(&mut self, path: &Path) -> PathBuf {
        self.canonical
            .entry(path.to_path_buf())
            .or_insert_with(|| path.canonicalize().unwrap_or_else(|_| path.to_path_buf()))
            .clone()
    }

    fn file(&mut self, identity: &Path) -> Result<std::sync::Arc<muz_syntax::SourceFile>, String> {
        self.files
            .entry(identity.to_path_buf())
            .or_insert_with(|| {
                let src = std::fs::read_to_string(identity).map_err(|err| err.to_string())?;
                let parsed = muz_syntax::parse(&identity.to_string_lossy(), &src);
                match parsed
                    .diagnostics
                    .into_iter()
                    .find(|d| d.severity == muz_types::DiagnosticSeverity::Error)
                {
                    Some(diag) => Err(diag.message),
                    None => Ok(std::sync::Arc::new(parsed.file)),
                }
            })
            .clone()
    }

    fn import(
        &mut self,
        importer: &Path,
        root: &Path,
        import: &muz_syntax::UseDecl,
    ) -> Result<PathBuf, String> {
        let parent = importer.parent().unwrap_or(root);
        self.imports
            .entry((
                root.to_path_buf(),
                parent.to_path_buf(),
                import.path.clone(),
            ))
            .or_insert_with(|| {
                muz_score::resolve_source_import(import, importer, root)
                    .map_err(|diagnostic| diagnostic.message)
            })
            .clone()
    }
}

fn probe_target_ast(
    target: &Path,
    dir: &Path,
    dir_files: &[PathBuf],
    cache: &mut AstCache,
) -> TargetProbe {
    use muz_syntax::Item;

    let spine = dir.join("spine.mz");
    let mut queue = Vec::new();
    if target == dir {
        let piece = dir.join("piece.mz");
        queue.extend(
            dir_files
                .iter()
                .rev()
                .filter(|path| **path != spine && **path != piece)
                .cloned()
                .map(|path| (path, true)),
        );
        if dir_files.contains(&piece) {
            queue.push((piece, true));
        }
    } else {
        let identity = cache.identity(target);
        let ast = match cache.file(&identity) {
            Ok(ast) => ast,
            Err(reason) => return TargetProbe::Entry(EntryHealth::Broken(reason)),
        };
        if !ast.items.iter().any(|item| {
            matches!(
                item,
                Item::Form(_)
                    | Item::Use(_)
                    | Item::Part(_)
                    | Item::Track(_)
                    | Item::Override(_)
                    | Item::Automate(_)
                    | Item::Mute(_)
                    | Item::Bus(_)
            )
        }) {
            return TargetProbe::Invalid;
        }
        queue.push((target.to_path_buf(), true));
    }
    if target != spine && dir_files.contains(&spine) {
        queue.push((spine, target == dir));
    }

    let mut visited = HashMap::new();
    let mut has_form = false;
    let mut part_names = HashSet::new();
    let mut track_names = HashSet::new();
    let mut bus_names = HashSet::new();
    let mut track_refs = Vec::new();
    let mut has_explicit_music = false;
    let mut has_target_music = false;

    while let Some((path, explicit)) = queue.pop() {
        let identity = cache.identity(&path);
        let previous = visited.get(&identity).copied();
        if previous == Some(true) || (previous.is_some() && !explicit) {
            continue;
        }
        visited.insert(identity.clone(), explicit);
        let ast = match cache.file(&identity) {
            Ok(ast) => ast,
            Err(reason) => return TargetProbe::Entry(EntryHealth::Broken(reason)),
        };
        let mut imports = Vec::new();
        for item in &ast.items {
            has_explicit_music |= explicit && matches!(item, Item::Part(_) | Item::Track(_));
            has_target_music |= path == target
                && matches!(
                    item,
                    Item::Override(_) | Item::Automate(_) | Item::Mute(_) | Item::Bus(_)
                );
            if let Item::Use(import) = item {
                match cache.import(&path, dir, import) {
                    Ok(dep) => imports.push((dep, explicit)),
                    Err(reason) => return TargetProbe::Entry(EntryHealth::Broken(reason)),
                }
            }
            if previous.is_some() {
                continue;
            }
            match item {
                Item::Form(_) => has_form = true,
                Item::Part(part) => {
                    part_names.insert(part.name.name.clone());
                }
                Item::Track(track) => {
                    if !track_names.insert(track.name.name.clone()) {
                        return TargetProbe::Invalid;
                    }
                    track_refs.push((
                        track.part.as_ref().map(|id| id.name.clone()),
                        track.output_bus.name.clone(),
                    ));
                }
                Item::Bus(bus) if !bus_names.insert(bus.name.name.clone()) => {
                    return TargetProbe::Invalid;
                }
                _ => {}
            }
        }
        queue.extend(imports.into_iter().rev());
    }

    if !has_form {
        return TargetProbe::Invalid;
    }
    if track_names.is_empty() && part_names.is_empty() {
        return TargetProbe::FormOnly;
    }
    if !(has_explicit_music || has_target_music) {
        return TargetProbe::Invalid;
    }
    if track_refs.iter().any(|(part, bus)| {
        part.as_ref().is_some_and(|p| !part_names.contains(p))
            || (bus != "master" && !bus_names.contains(bus))
    }) {
        return TargetProbe::Invalid;
    }
    TargetProbe::Entry(EntryHealth::Playable)
}

/// Canonicalize the containing directory of a file target. The final component is
/// retained because the compiler resolves a file's implicit spine and relative uses
/// at the link's location.
pub fn canonical_target(path: &Path) -> PathBuf {
    if path.is_dir() {
        return path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    }
    path.file_name()
        .and_then(|name| {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            Some(parent.canonicalize().ok()?.join(name))
        })
        .unwrap_or_else(|| path.to_path_buf())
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

/// Clean root category prefix for a library directory.
pub fn root_category_label(root: &Path) -> String {
    let base = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("library");
    if base.ends_with("-projects") || base == "projects" {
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
    pub health: EntryHealth,
}

/// Return `true` when `haystack_lower` matches all whitespace-separated terms,
/// with slash-delimited components inside each term occurring in path order.
pub fn matches_path_query_lower(haystack_lower: &str, terms: &[&str]) -> bool {
    terms.iter().all(|term| {
        let mut rest = haystack_lower;
        term.split('/').filter(|part| !part.is_empty()).all(|part| {
            if let Some((_, suffix)) = rest.split_once(part) {
                rest = suffix;
                true
            } else {
                false
            }
        })
    })
}

/// Shared case-insensitive path-ordered matcher used by both the Library tree filter
/// and the `Ctrl+K` Piece Switcher.
pub fn matches_path_query(searchable_path: &str, query: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return true;
    }
    let terms: Vec<&str> = q.split_whitespace().collect();
    matches_path_query_lower(&searchable_path.to_ascii_lowercase(), &terms)
}

#[derive(Clone, Debug)]
pub struct PickerState {
    pub query: TextEdit,
    pub filtered: Vec<usize>,
    pub selected: usize,
    last_query: String,
}

impl PickerState {
    pub fn empty() -> Self {
        Self {
            query: TextEdit::new(""),
            filtered: Vec::new(),
            selected: 0,
            last_query: String::new(),
        }
    }

    pub fn new(entries: &[LibraryEntry]) -> Self {
        let mut p = Self {
            query: TextEdit::new(""),
            filtered: (0..entries.len()).collect(),
            selected: 0,
            last_query: String::new(),
        };
        p.refilter(entries);
        p
    }

    pub fn refilter(&mut self, entries: &[LibraryEntry]) {
        if self.query.text != self.last_query {
            self.last_query = self.query.text.clone();
            self.selected = 0;
        }
        let q = self.query.text.trim().to_ascii_lowercase();
        let terms: Vec<_> = q.split_whitespace().collect();
        let mut ranked: Vec<(u8, usize)> = Vec::new();
        for (i, e) in entries.iter().enumerate() {
            let name = e.name.to_ascii_lowercase();
            let cat = e.category.to_ascii_lowercase();
            let path = format!("{cat}/{name}");
            // Within a slash-delimited term the components must occur in path order.
            if matches_path_query_lower(&path, &terms) {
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
        self.scan_until(&AtomicBool::new(false))
            .expect("synchronous library scan completes")
    }

    pub fn scan_until(&self, cancel: &AtomicBool) -> Option<(LibraryIndex, ResolvedLaunch)> {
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
        roots.extend(primary.map(|path| (path.to_owned(), true)));
        roots.extend(default.iter().cloned().map(|path| (path, true)));
        roots.extend(
            self.config
                .extra_library_paths()
                .into_iter()
                .map(|path| (path, true)),
        );
        roots.extend(env_roots.iter().cloned().map(|path| (path, true)));
        if dir_has_direct_mz(base) {
            roots.push((base.to_owned(), false));
        }
        roots.push((base.join("examples"), false));
        if let Some(dir) = explicit.filter(|p| p.is_file()).and_then(Path::parent) {
            roots.push((
                if dir.as_os_str().is_empty() {
                    base
                } else {
                    dir
                }
                .to_owned(),
                false,
            ));
        }
        let index = LibraryIndex::discover(roots, cancel)?;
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
    pub tree_focused: bool,
    pub pending_scroll_row_key: Option<String>,
    pub pending_blur_after_open: bool,
    pub cursor_moved_during_switch: bool,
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
        let path = canonical_target(path);
        let move_focus = !self.cursor_moved_during_switch;
        if let Some(row_key) = self.tree.reveal_entry(&path, move_focus)
            && move_focus
        {
            self.pending_scroll_row_key = Some(row_key);
        }
        if move_focus {
            self.pending_blur_after_open = true;
        }
        self.cursor_moved_during_switch = false;
        self.active_path = Some(path);
        self.update_active_label();
    }

    pub fn refilter_picker(&mut self) {
        if let Some(picker) = &mut self.picker {
            picker.refilter(&self.entries);
        }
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
    pub watched_dirs: std::collections::BTreeMap<PathBuf, SystemTime>,
}

impl LibraryIndex {
    fn directory_launch(&self, path: &Path) -> ResolvedLaunch {
        let dir = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        let valid = self
            .entries
            .iter()
            .any(|e| e.path == dir && e.health == EntryHealth::Playable);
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

    fn discover(roots: Vec<(PathBuf, bool)>, cancel: &AtomicBool) -> Option<Self> {
        const IMPLICIT_DEPTH_LIMIT: usize = 10;
        const IMPLICIT_ENTRY_LIMIT: usize = 10_000;

        let mut index = Self::default();
        let mut seen = BTreeSet::new();
        let mut ast_cache = AstCache::default();
        for (root, explicit) in roots {
            let Ok(root) = root.canonicalize() else {
                continue;
            };
            let archived = root.ancestors().any(is_archive_folder);
            let mut pending = vec![(root.clone(), 0, archived)];
            let mut remaining = if explicit {
                usize::MAX
            } else {
                IMPLICIT_ENTRY_LIMIT
            };
            while let Some((dir, depth, archived)) = pending.pop() {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                if remaining == 0 {
                    break;
                }
                let identity = if depth == 0 {
                    dir.clone()
                } else {
                    ast_cache.identity(&dir)
                };
                if !seen.insert(identity.clone()) {
                    continue;
                }
                let scanned_at = modified(&dir);
                let Ok(children) = std::fs::read_dir(&dir) else {
                    continue;
                };
                index.watched_dirs.insert(identity, scanned_at);
                let mut files = Vec::new();
                for child in children.flatten() {
                    if cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    if remaining == 0 {
                        break;
                    }
                    remaining -= 1;
                    let path = child.path();
                    let Ok(kind) = std::fs::metadata(&path) else {
                        continue;
                    };
                    if kind.is_dir() && (explicit || depth < IMPLICIT_DEPTH_LIMIT) {
                        let name = child.file_name();
                        let name = name.to_string_lossy();
                        if !name.starts_with('.') && !SKIP_DIRS.contains(&name.as_ref()) {
                            let archived = archived || is_archive_folder(&path);
                            pending.push((path, depth + 1, archived));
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
                    let health = match probe_target_ast(path, &dir, &files, &mut ast_cache) {
                        TargetProbe::Entry(health) => health,
                        TargetProbe::FormOnly => {
                            if path == &dir && is_piece_dir(&dir) {
                                index.folders.push((root.clone(), dir.clone()));
                            }
                            continue;
                        }
                        TargetProbe::Invalid => continue,
                    };
                    let is_dir = path == &dir;
                    let relative = path.strip_prefix(&root).unwrap_or(path);
                    let parent = relative.parent().unwrap_or(Path::new(""));
                    let mut category = root_category_label(&root);
                    if !parent.as_os_str().is_empty() {
                        category.push('/');
                        category.push_str(&parent.to_string_lossy().replace('\\', "/"));
                    }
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
                        open_requests: if is_dir && !archived {
                            count_open_requests(&dir)
                        } else {
                            0
                        },
                        health,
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
    entries
        .filter(|entry| entry.health == EntryHealth::Playable)
        .max_by(|a, b| {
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
    fn probe_uses_compiler_resolution_for_extensionless_project_and_ancestor_imports() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join("project");
        let target = dir.join("piece.mz");
        write(&root.join("ancestor_helper.mz"), "let external = 2\n");
        write(&dir.join("project_helper.mz"), "let local = 3\n");
        write(&dir.join("sub/helpers.mz"), "let nearby = 4\n");
        write(
            &dir.join("sub/nested.mz"),
            r#"
use "./helpers"
use "project_helper"
use "ancestor_helper"
"#,
        );
        write(
            &target,
            &format!("use \"./sub/nested\"\n{SPINE}{PART}{TRACK}"),
        );
        assert!(muz_score::compile_target(&target).is_ok());
        let (index, _) = library_query(root).scan();
        assert!(
            index
                .entries
                .iter()
                .any(|row| row.path == target && row.health == EntryHealth::Playable)
        );
        assert!(!index.entries.iter().any(|row| row.name == "helpers.mz"));
    }

    #[cfg(unix)]
    #[test]
    fn discovered_symlink_targets_keep_their_spine_and_cycles_terminate() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("library");
        let actual = temp.path().join("external");
        let target = root.join("variant.mz");
        write(&actual.join("form.mz"), SPINE);
        write(&actual.join("music.mz"), &format!("{PART}{TRACK}"));
        fs::create_dir_all(&root).unwrap();
        symlink(actual.join("form.mz"), root.join("spine.mz")).unwrap();
        symlink(actual.join("music.mz"), &target).unwrap();
        symlink(&root, root.join("cycle")).unwrap();
        let (index, _) = library_query(&root).scan();
        assert_eq!(index.watched_dirs.len(), 1);
        assert!(
            index
                .entries
                .iter()
                .any(|row| row.path == target && row.health == EntryHealth::Playable)
        );
        let mut state = DeskState::load_project_dir(&target, true);
        assert_eq!(state.document.compile_target_path.as_ref(), Some(&target));
        assert!(state.document.workspace.parts.contains_key("tone"));
        state.shutdown();
    }

    #[test]
    fn probe_exposes_variant_only_and_broken_rows() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        write(&dir.join("spine.mz"), &format!("{SPINE}{PART}{TRACK}"));
        for (name, source) in [
            (
                "override.mz",
                "override main#1 / tone [bars 1..2] { score { | D4:w | } }\n",
            ),
            (
                "automation.mz",
                "automate lead.gain_db in main [bars 1..2]: -8dB -> -4dB\n",
            ),
            ("bus.mz", "bus parallel = [hp(80Hz)] -> master\n"),
        ] {
            write(&dir.join(name), source);
            muz_score::compile_target(&dir.join(name)).unwrap();
        }
        write(&dir.join("helper.mz"), "let helper = 2\n");
        write(&dir.join("broken.mz"), "part }\n");
        let (index, _) = library_query(dir).scan();
        let mut library = LibraryState::default();
        library.install(index, None);
        let health = |name: &str| {
            library
                .entries
                .iter()
                .find(|entry| entry.name == name)
                .map(|entry| &entry.health)
        };
        for name in ["override.mz", "automation.mz", "bus.mz"] {
            assert_eq!(health(name), Some(&EntryHealth::Playable), "{name}");
        }
        assert_eq!(health("helper.mz"), None);
        assert!(
            matches!(health("broken.mz"), Some(EntryHealth::Broken(reason)) if !reason.is_empty())
        );
        assert!(
            library
                .tree
                .visible_rows()
                .iter()
                .any(|row| row.label == "broken.mz"
                    && matches!(row.health, Some(EntryHealth::Broken(_))))
        );
    }

    #[test]
    fn broken_direct_launch_attempts_one_compile_and_preserves_all_diagnostics() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        write(&dir.join("spine.mz"), SPINE);
        write(
            &dir.join("piece.mz"),
            "use \"./missing_a\"\nuse \"./missing_b\"\n",
        );
        let mut state = DeskState::load_shell_for_interactive(Some(dir), true);
        assert!(state.library_scanning);
        state.start_runtime(None, false);
        assert_eq!(state.pending_compile_seq, 1);
        assert_eq!(state.pending_switch_target.as_deref(), Some(dir));
        let deadline = Instant::now() + Duration::from_secs(8);
        while state.is_piece_loading() || state.library_scanning {
            assert!(Instant::now() < deadline);
            state.poll_background_jobs();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(state.pending_compile_seq, 1);
        assert_eq!(state.compile_diagnostics.len(), 2);
        assert_eq!(
            state.failed_library_targets.get(dir),
            Some(&state.compile_diagnostics)
        );
        assert!(state.pending_switch_target.is_none());
        state.shutdown();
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
        assert!([&a, &b].contains(&st.document.compile_target_path.as_ref().unwrap()));
        let first = st.document.compile_target_path.clone();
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
        assert_eq!(st.document.compile_target_path, first);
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
        assert_eq!(
            rt.state.document.compile_target_path.as_ref(),
            Some(&archive)
        );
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
        assert_eq!(state.document.compile_target_path.as_ref(), Some(&b));
        assert!(state.document.workspace.parts.contains_key("tone_b"));
        assert_eq!(state.playhead_tick(), tick);
        let engine = state.services.engine.as_ref().unwrap();
        assert_eq!(engine.telemetry().current_tick, tick.0);
        assert_eq!(engine.telemetry().playing, 0);

        let (other, _) = mixes(&temp.path().join("other"));
        state.play();
        state.open_piece_path(&other);
        state.open_piece_path(&a);
        wait_for_load(state);
        assert_eq!(state.document.compile_target_path.as_ref(), Some(&a));
        assert!(state.document.workspace.parts.contains_key("tone_a"));
        assert!(state.transport.playing);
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
        assert!(!state.transport.playing);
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
        assert_eq!(state.document.compile_target_path.as_ref(), Some(&b));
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
        assert!(!state.transport.playing);
        state.shutdown();
    }
    #[test]
    fn sibling_sketch_drafts_and_layout_memory_are_target_local() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        write(&dir.join("spine.mz"), SPINE);
        let a = dir.join("a.mz");
        let b = dir.join("b.mz");
        write(&a, &format!("{PART}{TRACK}"));
        write(&b, &format!("{PART}{TRACK}").replace("C4:w", "E4:w"));
        let baseline = DeskState::load_project_dir(&b, true).sketch.notes;
        let mut state = DeskState::load_project_dir(&a, true);
        assert_ne!(state.sketch.notes, baseline);
        state.sketch.notes.pop().unwrap();
        let draft = state.sketch.notes.clone();
        state.set_lane_height("lead", 92.0);
        state.toggle_bus_collapsed("master");
        assert!(state.is_sketch_dirty());
        state.open_piece_path_sync(&b);
        wait_for_load(&mut state);
        assert!(!state.is_sketch_dirty());
        assert_eq!(state.sketch.notes, baseline);
        assert_eq!(state.sketch_view.kept_draft_target.as_ref(), Some(&a));
        assert!(state.lane_heights.is_empty());
        assert!(!state.collapsed_buses.contains("master"));
        state.switch_to_previous_target();
        wait_for_load(&mut state);
        assert!(state.is_sketch_dirty());
        assert_eq!(state.sketch.notes, draft);
        assert_eq!(state.lane_heights["lead"], 92.0);
        assert!(state.collapsed_buses.contains("master"));
        assert_eq!(state.previous_target_path.as_ref(), Some(&b));
        state.shutdown();
    }

    #[test]
    fn live_sibling_switch_keeps_playing_and_failed_compile_keeps_the_active_graph() {
        use muz_types::TickSpan;

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        write(&dir.join("spine.mz"), SPINE);
        let a = dir.join("a.mz");
        let b = dir.join("b.mz");
        let broken = dir.join("broken.mz");
        write(&a, &format!("{PART}{TRACK}"));
        write(&b, &format!("{PART}{TRACK}").replace("C4:w", "E4:w"));
        write(&broken, "use \"./missing_a\"\nuse \"./missing_b\"\n");
        let mut state = DeskState::load_project_dir(&a, true);
        state.start_runtime(None, false);
        wait_for_load(&mut state);
        let span = TickSpan {
            start: ScoreTick::ZERO,
            end: ScoreTick(CANONICAL_PPQ * 12),
        };
        state.selection.bars = Some(span);
        state.toggle_solo(0);
        state.selection.device = Some(state.strips[0].node_id);
        let flow_node = state.selection.device;
        state.play();
        let engine = state.services.engine.clone().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while engine.telemetry().playing == 0 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        let mut previous_tick = engine.telemetry().current_tick;
        let seq = engine.loaded_seq();
        state.open_piece_path(&b);
        assert!(state.is_compatible_switch);
        assert_eq!(state.pending_switch_target.as_ref(), Some(&b));
        while state.is_piece_loading() {
            assert!(Instant::now() < deadline);
            state.poll_background_jobs();
            let next = engine.telemetry();
            assert_ne!(next.playing, 0);
            assert!(next.current_tick >= previous_tick);
            previous_tick = next.current_tick;
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(engine.loaded_seq() > seq);
        assert_eq!(state.document.compile_target_path.as_ref(), Some(&b));
        assert_eq!(state.selection.bars, Some(span));
        assert_eq!(state.selection.track, 0);
        assert_eq!(state.selection.device, flow_node);
        assert!(state.strips[0].solo);
        let seq = engine.loaded_seq();

        state.open_piece_path(&broken);
        while state.is_piece_loading() {
            assert!(Instant::now() < deadline);
            state.poll_background_jobs();
            assert_ne!(engine.telemetry().playing, 0);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(state.document.compile_target_path.as_ref(), Some(&b));
        assert!(state.pending_switch_target.is_none());
        assert_eq!(engine.loaded_seq(), seq);
        assert_eq!(state.failed_library_targets[&broken].len(), 2);
        assert!(state.transport.playing);
        state.shutdown();
    }

    #[test]
    fn archive_switch_keeps_exact_tick_and_loop_for_matching_bars() {
        use muz_types::TickSpan;

        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("piece.mz");
        let b = temp.path().join("revisions/v1/piece.mz");
        write(&a, &format!("{SPINE}{PART}{TRACK}"));
        write(
            &b,
            &format!("{SPINE}{PART}{TRACK}").replace("120bpm", "110bpm"),
        );
        let mut state = DeskState::load_project_dir(&a, true);
        state.start_runtime(None, false);
        wait_for_load(&mut state);
        let tick = ScoreTick(CANONICAL_PPQ * 6 + 7);
        let span = TickSpan {
            start: ScoreTick(CANONICAL_PPQ * 4),
            end: ScoreTick(CANONICAL_PPQ * 12),
        };
        state.set_loop_span(Some(span));
        state.transport.looping = true;
        state.seek_to_tick(tick);
        state.open_piece_path(&b);
        wait_for_load(&mut state);
        let snap = state.services.engine.as_ref().unwrap().telemetry();
        assert_eq!(snap.current_tick, tick.0);
        assert_eq!(snap.playing, 0);
        assert_eq!(state.transport.loop_span, Some(span));
        assert!(state.transport.looping);
        assert_eq!(state.previous_target_path, Some(a));
        state.shutdown();
    }

    #[test]
    fn library_watch_rescans_on_directory_creation_and_source_removal() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let a = dir.join("piece.mz");
        write(&a, &format!("{SPINE}{PART}{TRACK}"));
        let mut state = DeskState::load_shell_for_interactive(Some(dir), true);
        state.start_runtime(None, false);
        wait_for_load(&mut state);
        let wait_for = |state: &mut DeskState, condition: &dyn Fn(&DeskState) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !condition(state) {
                assert!(Instant::now() < deadline);
                state.poll_background_jobs();
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait_for(&mut state, &|state| !state.library_scanning);
        let b = dir.join("other/piece.mz");
        write(&b, &format!("{SPINE}{PART}{TRACK}"));
        wait_for(&mut state, &|state| {
            state.library.entries.iter().any(|entry| entry.path == b)
        });
        fs::remove_file(&b).unwrap();
        wait_for(&mut state, &|state| {
            !state.library.entries.iter().any(|entry| entry.path == b)
        });
        state.shutdown();
    }
}
