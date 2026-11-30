//! Piece library scanner (`examples/`, CWD, `MUZ_LIBRARY`, `../muz2-projects`,
//! `revisions/v*`) and searchable `Ctrl+K` piece switcher modal state.

use rune::TextEdit;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryEntry {
    pub name: String,
    pub category: String,
    pub path: PathBuf,
    pub revisions: Vec<PathBuf>,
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
        self.filtered.clear();
        for (i, e) in entries.iter().enumerate() {
            let name = e.name.to_ascii_lowercase();
            let cat = e.category.to_ascii_lowercase();
            if terms
                .iter()
                .all(|t| name.contains(t) || cat.contains(t))
            {
                self.filtered.push(i);
            }
        }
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

#[derive(Clone, Debug, Default)]
pub struct LibraryState {
    pub entries: Vec<LibraryEntry>,
    pub drawer_open: bool,
    pub picker: Option<PickerState>,
}

impl LibraryState {
    pub fn scan(current_root: Option<&Path>) -> Self {
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();

        let mut scan_roots: Vec<(String, PathBuf)> = Vec::new();
        if let Some(r) = current_root {
            scan_roots.push(("workspace".into(), r.to_path_buf()));
        }
        scan_roots.push(("examples".into(), PathBuf::from("examples")));
        if let Ok(cwd) = std::env::current_dir() {
            scan_roots.push(("cwd".into(), cwd));
        }
        if let Ok(env_roots) = std::env::var("MUZ_LIBRARY") {
            for part in env_roots.split(':') {
                let p = part.trim();
                if !p.is_empty() {
                    scan_roots.push(("library".into(), PathBuf::from(p)));
                }
            }
        }
        let sibling_projects = PathBuf::from("../muz2-projects");
        if sibling_projects.is_dir() {
            scan_roots.push(("projects".into(), sibling_projects));
        }

        for (cat, root) in scan_roots {
            if !root.is_dir() {
                continue;
            }
            // If root itself is a multi-file piece directory (has spine.mz or piece.mz)
            if root.join("spine.mz").is_file() || root.join("piece.mz").is_file() {
                let canon = root.canonicalize().unwrap_or_else(|_| root.clone());
                if seen.insert(canon.clone()) {
                    let name = root
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("workspace")
                        .to_owned();
                    let revisions = scan_revisions(&root);
                    entries.push(LibraryEntry {
                        name,
                        category: cat.clone(),
                        path: canon,
                        revisions,
                    });
                }
            }

            let Ok(rd) = std::fs::read_dir(&root) else {
                continue;
            };
            let mut items: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
            items.sort();
            for p in items {
                if p.is_file() && p.extension().is_some_and(|e| e == "mz") {
                    let canon = p.canonicalize().unwrap_or_else(|_| p.clone());
                    if seen.insert(canon.clone()) {
                        let name = p
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("piece")
                            .to_owned();
                        entries.push(LibraryEntry {
                            name,
                            category: cat.clone(),
                            path: canon,
                            revisions: Vec::new(),
                        });
                    }
                } else if p.is_dir() {
                    let has_piece = p.join("spine.mz").is_file() || p.join("piece.mz").is_file();
                    if has_piece {
                        let canon = p.canonicalize().unwrap_or_else(|_| p.clone());
                        if seen.insert(canon.clone()) {
                            let name = p
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("piece")
                                .to_owned();
                            let revisions = scan_revisions(&p);
                            entries.push(LibraryEntry {
                                name,
                                category: cat.clone(),
                                path: canon,
                                revisions,
                            });
                        }
                    }
                }
            }
        }

        Self {
            entries,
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
