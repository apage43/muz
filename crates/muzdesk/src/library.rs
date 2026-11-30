//! Recursive piece library scanner (`desk.toml`, `$MUZ_LIBRARY`, `../muz2-projects`,
//! CWD, `examples/`, `revisions/v*`), multi-piece library launch resolver, and
//! searchable `Ctrl+K` piece switcher modal state.

use rune::TextEdit;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Directories skipped during recursive library discovery (up to depth 4).
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "revisions",
    "out",
    "stems",
    "vocals",
    ".muzdesk",
    "node_modules",
    "__pycache__",
];

/// Maximum recursion depth for library discovery.
pub const MAX_SCAN_DEPTH: usize = 4;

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

/// Read `$MUZ_LIBRARY` (falling back to `$MUZDESK_LIBRARY` for v1 compatibility).
pub fn env_library_var() -> Option<String> {
    std::env::var("MUZ_LIBRARY")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("MUZDESK_LIBRARY")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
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
    pub revisions: Vec<PathBuf>,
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
        let terms: Vec<&str> = q
            .split(|c: char| c.is_whitespace() || c == '/')
            .filter(|t| !t.is_empty())
            .collect();
        let mut ranked: Vec<(u8, usize)> = Vec::new();
        for (i, e) in entries.iter().enumerate() {
            let name = e.name.to_ascii_lowercase();
            let cat = e.category.to_ascii_lowercase();
            if terms.iter().all(|t| name.contains(t) || cat.contains(t)) {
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
        ranked.sort_by_key(|&(rank, idx)| (rank, idx));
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
    /// Short startup status message describing why this target was selected.
    pub status_hint: Option<String>,
}

/// Resolve the piece and library root for `mz desk [explicit_path]`.
///
/// Priority when `explicit_path` is `None`:
/// 1. `default_library` in `$XDG_CONFIG_HOME/mz/desk.toml` (most recently modified piece)
/// 2. `$MUZ_LIBRARY` (most recently modified piece)
/// 3. Current working directory if it is a piece (`spine.mz`, `piece.mz`, `song.mz`, or `*.mz`)
/// 4. `examples/centrifuge_band.mz` if present
/// 5. Embedded fallback (`compile_target = None`)
pub fn resolve_launch_target(
    explicit_path: Option<&Path>,
    config: &DeskConfig,
    env_library: Option<&str>,
    cwd: Option<&Path>,
) -> ResolvedLaunch {
    if let Some(p) = explicit_path {
        if p.is_file() {
            return ResolvedLaunch {
                compile_target: Some(p.to_path_buf()),
                primary_library_root: None,
                launched_on_library_dir: false,
                status_hint: None,
            };
        }
        if p.is_dir() {
            if is_piece_dir(p) || dir_has_direct_mz(p) {
                return ResolvedLaunch {
                    compile_target: Some(p.to_path_buf()),
                    primary_library_root: None,
                    launched_on_library_dir: false,
                    status_hint: None,
                };
            }
            // Multi-piece library directory! Scan recursively and pick most recently modified piece.
            let label = root_category_label(p);
            let mut seen = BTreeSet::new();
            let mut entries = Vec::new();
            walk_library_root(&label, p, p, 0, &mut seen, &mut entries);
            if let Some(best) = most_recent_entry(&entries) {
                let root_name = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("library");
                return ResolvedLaunch {
                    compile_target: Some(best.path.clone()),
                    primary_library_root: Some(p.to_path_buf()),
                    launched_on_library_dir: true,
                    status_hint: Some(format!(
                        "Loaded {} from {} ({} pieces)",
                        best.name,
                        root_name,
                        entries.len()
                    )),
                };
            }
            // Empty or non-piece dir (e.g., isolated `.muzdesk/` test fixture)
            return ResolvedLaunch {
                compile_target: Some(p.to_path_buf()),
                primary_library_root: None,
                launched_on_library_dir: false,
                status_hint: None,
            };
        }
        return ResolvedLaunch {
            compile_target: Some(p.to_path_buf()),
            primary_library_root: None,
            launched_on_library_dir: false,
            status_hint: None,
        };
    }

    // 1. default_library in $XDG_CONFIG_HOME/mz/desk.toml
    if let Some(lib_dir) = config.default_library_path()
        && lib_dir.is_dir()
    {
        let label = root_category_label(&lib_dir);
        let mut seen = BTreeSet::new();
        let mut entries = Vec::new();
        walk_library_root(&label, &lib_dir, &lib_dir, 0, &mut seen, &mut entries);
        if let Some(best) = most_recent_entry(&entries) {
            return ResolvedLaunch {
                compile_target: Some(best.path.clone()),
                primary_library_root: Some(lib_dir),
                launched_on_library_dir: false,
                status_hint: Some(format!(
                    "Loaded {} from default_library ({} pieces)",
                    best.name,
                    entries.len()
                )),
            };
        }
    }

    // 2. $MUZ_LIBRARY (colon-separated roots)
    if let Some(raw_env) = env_library {
        let mut seen = BTreeSet::new();
        let mut entries = Vec::new();
        let mut first_dir: Option<PathBuf> = None;
        for part in raw_env.split(':') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let dir = expand_tilde(trimmed);
            if dir.is_dir() {
                if first_dir.is_none() {
                    first_dir = Some(dir.clone());
                }
                let label = root_category_label(&dir);
                walk_library_root(&label, &dir, &dir, 0, &mut seen, &mut entries);
            }
        }
        if let Some(best) = most_recent_entry(&entries) {
            return ResolvedLaunch {
                compile_target: Some(best.path.clone()),
                primary_library_root: first_dir,
                launched_on_library_dir: false,
                status_hint: Some(format!(
                    "Loaded {} from MUZ_LIBRARY ({} pieces)",
                    best.name,
                    entries.len()
                )),
            };
        }
    }

    // 3. Current working directory piece
    let cwd_path = cwd.unwrap_or_else(|| Path::new("."));
    if is_piece_dir(cwd_path) || dir_has_direct_mz(cwd_path) {
        return ResolvedLaunch {
            compile_target: Some(cwd_path.to_path_buf()),
            primary_library_root: None,
            launched_on_library_dir: false,
            status_hint: None,
        };
    }

    // 4. examples/centrifuge_band.mz on disk
    let example = cwd_path.join("examples/centrifuge_band.mz");
    if example.is_file() {
        return ResolvedLaunch {
            compile_target: Some(example),
            primary_library_root: None,
            launched_on_library_dir: false,
            status_hint: None,
        };
    }

    // 5. Embedded fallback
    ResolvedLaunch {
        compile_target: None,
        primary_library_root: None,
        launched_on_library_dir: false,
        status_hint: None,
    }
}

#[derive(Clone, Debug, Default)]
pub struct LibraryState {
    pub entries: Vec<LibraryEntry>,
    pub primary_root_label: Option<String>,
    pub drawer_open: bool,
    pub picker: Option<PickerState>,
}

impl LibraryState {
    /// Scan library roots using current environment and `$XDG_CONFIG_HOME/mz/desk.toml`.
    pub fn scan(current_root: Option<&Path>) -> Self {
        let cfg = DeskConfig::load();
        let env_lib = env_library_var();
        let cwd = std::env::current_dir().ok();
        Self::scan_with_roots(
            None,
            current_root,
            &cfg,
            env_lib.as_deref(),
            cwd.as_deref(),
        )
    }

    /// Scan library roots with an optional explicit primary library directory (e.g. from `mz desk <dir>`).
    pub fn scan_for_launch(
        primary_library_root: Option<&Path>,
        current_piece_root: Option<&Path>,
    ) -> Self {
        let cfg = DeskConfig::load();
        let env_lib = env_library_var();
        let cwd = std::env::current_dir().ok();
        Self::scan_with_roots(
            primary_library_root,
            current_piece_root,
            &cfg,
            env_lib.as_deref(),
            cwd.as_deref(),
        )
    }

    /// Fully parameterized recursive scanner (ideal for deterministic unit tests).
    pub fn scan_with_roots(
        primary_library_root: Option<&Path>,
        current_piece_root: Option<&Path>,
        config: &DeskConfig,
        env_library: Option<&str>,
        cwd: Option<&Path>,
    ) -> Self {
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();
        let mut scan_roots: Vec<(String, PathBuf)> = Vec::new();

        let primary_root_label = primary_library_root.map(|r| {
            r.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("library")
                .to_owned()
        });

        // 1. Primary library root (explicit `mz desk <lib-dir>` or configured root)
        if let Some(r) = primary_library_root
            && r.is_dir()
        {
            scan_roots.push((root_category_label(r), r.to_path_buf()));
        }

        // 2. Configured default_library & extra libraries from desk.toml
        if let Some(def_lib) = config.default_library_path()
            && def_lib.is_dir()
        {
            scan_roots.push((root_category_label(&def_lib), def_lib));
        }
        for extra in config.extra_library_paths() {
            if extra.is_dir() {
                scan_roots.push((root_category_label(&extra), extra));
            }
        }

        // 3. $MUZ_LIBRARY (colon-separated)
        if let Some(env_roots) = env_library {
            for part in env_roots.split(':') {
                let p = part.trim();
                if !p.is_empty() {
                    let dir = expand_tilde(p);
                    if dir.is_dir() {
                        scan_roots.push((root_category_label(&dir), dir));
                    }
                }
            }
        }

        // 4. Sibling ../muz2-projects (relative to CWD)
        let base_cwd = cwd.unwrap_or_else(|| Path::new("."));
        let sibling_projects = base_cwd.join("../muz2-projects");
        if sibling_projects.is_dir() {
            scan_roots.push(("projects".into(), sibling_projects));
        }

        // 5. Currently open piece / workspace root (if not already covered)
        if let Some(r) = current_piece_root
            && r.is_dir()
        {
            let lbl = if is_piece_dir(r) {
                r.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .map(|s| {
                        if s == "muz2-projects" {
                            "projects".to_owned()
                        } else {
                            s.to_owned()
                        }
                    })
                    .unwrap_or_else(|| "workspace".to_owned())
            } else {
                root_category_label(r)
            };
            scan_roots.push((lbl, r.to_path_buf()));
        }

        // 6. CWD (if CWD itself is a piece dir or has direct .mz files)
        if let Some(cwd_dir) = cwd
            && cwd_dir.is_dir()
            && (is_piece_dir(cwd_dir) || dir_has_direct_mz(cwd_dir))
        {
            scan_roots.push(("workspace".into(), cwd_dir.to_path_buf()));
        }

        // 7. examples/
        let examples_dir = base_cwd.join("examples");
        if examples_dir.is_dir() {
            scan_roots.push(("examples".into(), examples_dir));
        }

        for (cat, root) in scan_roots {
            if !root.is_dir() {
                continue;
            }
            walk_library_root(&cat, &root, &root, 0, &mut seen, &mut entries);
        }

        // Sort cleanly: non-examples categories first (e.g., projects/*), then examples, then by name.
        entries.sort_by(|a, b| {
            let a_ex = a.category == "examples" || a.category.starts_with("examples/");
            let b_ex = b.category == "examples" || b.category.starts_with("examples/");
            a_ex.cmp(&b_ex)
                .then_with(|| a.category.cmp(&b.category))
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });

        Self {
            entries,
            primary_root_label,
            drawer_open: false,
            picker: None,
        }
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

/// Recursively discover pieces inside `dir` up to `MAX_SCAN_DEPTH` (depth 4).
pub fn walk_library_root(
    base_label: &str,
    root: &Path,
    dir: &Path,
    depth: usize,
    seen: &mut BTreeSet<PathBuf>,
    out: &mut Vec<LibraryEntry>,
) {
    // 1. If `dir` itself is a structured piece directory (`spine.mz`, `piece.mz`, or `song.mz`),
    // record it as a single piece and do not recurse into its internal subdirectories.
    if is_piece_dir(dir) {
        let canon = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        if seen.insert(canon.clone()) {
            let name = dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("piece")
                .to_owned();
            let category = category_for_piece_dir(base_label, root, dir);
            let revisions = scan_revisions(dir);
            let modified = latest_mz_mtime(dir);
            let open_requests = count_open_requests(dir);
            out.push(LibraryEntry {
                name,
                category,
                path: canon,
                revisions,
                modified,
                open_requests,
            });
        }
        return;
    }

    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = Vec::new();
    let mut subdirs: Vec<PathBuf> = Vec::new();

    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_file() && p.extension().is_some_and(|e| e == "mz") {
            files.push(p);
        } else if ft.is_dir()
            && let Some(name) = p.file_name().and_then(|s| s.to_str())
            && !name.starts_with('.')
            && !SKIP_DIRS.contains(&name)
        {
            subdirs.push(p);
        }
    }
    files.sort();
    subdirs.sort();

    // 2. Standalone `.mz` files in this folder (e.g., `examples/centrifuge_band.mz`)
    let file_cat = category_for_container_dir(base_label, root, dir);
    for f in files {
        let canon = f.canonicalize().unwrap_or_else(|_| f.clone());
        if seen.insert(canon.clone()) {
            let name = f
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("piece")
                .to_owned();
            let modified = f
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            out.push(LibraryEntry {
                name,
                category: file_cat.clone(),
                path: canon,
                revisions: Vec::new(),
                modified,
                open_requests: 0,
            });
        }
    }

    // 3. Recurse into non-skipped subdirectories up to depth 4
    if depth >= MAX_SCAN_DEPTH {
        return;
    }
    for sub in subdirs {
        walk_library_root(base_label, root, &sub, depth + 1, seen, out);
    }
}

fn category_for_piece_dir(base_label: &str, root: &Path, piece_dir: &Path) -> String {
    let rel = piece_dir.strip_prefix(root).ok();
    let parent = rel
        .and_then(|r| r.parent())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    if parent.is_empty() {
        base_label.to_owned()
    } else {
        format!("{base_label}/{parent}")
    }
}

fn category_for_container_dir(base_label: &str, root: &Path, dir: &Path) -> String {
    let rel = dir
        .strip_prefix(root)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    if rel.is_empty() {
        base_label.to_owned()
    } else {
        format!("{base_label}/{rel}")
    }
}

/// Pick the most recently modified entry in a library scan (deterministic tie-break).
pub fn most_recent_entry(entries: &[LibraryEntry]) -> Option<&LibraryEntry> {
    entries.iter().max_by(|a, b| {
        a.modified
            .cmp(&b.modified)
            .then_with(|| b.category.cmp(&a.category))
            .then_with(|| b.name.cmp(&a.name))
    })
}

/// Latest modification time across any `.mz` file directly inside `dir`.
fn latest_mz_mtime(dir: &Path) -> SystemTime {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "mz"))
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .max()
        .unwrap_or(SystemTime::UNIX_EPOCH)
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

/// Scan `revisions/v*` directories inside a piece directory (sorted newest first).
pub fn scan_revisions(piece_dir: &Path) -> Vec<PathBuf> {
    let rev_dir = piece_dir.join("revisions");
    let Ok(rd) = std::fs::read_dir(&rev_dir) else {
        return Vec::new();
    };
    let mut revs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with('v'))
        })
        .collect();
    revs.sort();
    revs.reverse();
    revs
}
