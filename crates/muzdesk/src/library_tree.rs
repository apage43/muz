//! Hierarchical Library tree state, inline filtering, virtualized row flattening,
//! focused keyboard navigation model, and distinct active target display helpers.

use crate::library::{
    EntryHealth, LibraryEntry, is_archive_folder, matches_path_query_lower, root_category_label,
};
use rune::TextEdit;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Key for the focusable, scrollable Library tree container.
pub const LIBRARY_TREE_KEY: &str = "lib-tree-scroll";

/// Key for the inline Library filter `TextEdit`.
pub const LIBRARY_FILTER_KEY: &str = "lib-tree-filter";

/// Key for the virtualized rows stack inside `LIBRARY_TREE_KEY`.
pub const LIBRARY_ROWS_KEY: &str = "lib-tree-rows";

/// Fixed row height (logical px) for virtualized Library tree rows.
pub const TREE_ROW_H: f32 = 28.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeNodeKind {
    /// Top-level scanned library root (may also be directly playable when launched on a piece dir).
    Root,
    /// Directory node (either directly playable when `entry_index.is_some()` or grouping-only).
    Folder,
    /// Standalone or nested `.mz` file target.
    File,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeNode {
    /// Canonical path uniquely identifying this node.
    pub path: PathBuf,
    /// Canonical display root this node belongs to.
    pub root: PathBuf,
    /// Parent index in `LibraryTree::nodes` (`None` for roots).
    pub parent: Option<usize>,
    /// Display label: full filename for files, folder name for folders, clean root label for roots.
    pub label: String,
    /// Forward-slash relative path from `root` (empty for root nodes).
    pub rel_path: String,
    /// Precomputed lowercase searchable text for inline filtering.
    pub search_text: String,
    /// Structural node kind.
    pub kind: TreeNodeKind,
    /// Index into `LibraryState::entries` when this node is directly openable/playable.
    pub entry_index: Option<usize>,
    pub health: Option<EntryHealth>,
    /// Child node indices in deterministic display order.
    pub children: Vec<usize>,
    /// True when this node or an ancestor under `root` is an archive/revisions folder.
    pub archived: bool,
    /// True for form-only structured piece directories supplied via `folders` that are not playable.
    pub form_only: bool,
    /// Direct unanswered `.muzdesk/requests` count on this node.
    pub open_requests: usize,
    /// Sum of unanswered requests across strict descendants.
    pub descendant_open_requests: usize,
    /// Total directly playable entries in this subtree (self + descendants).
    pub playable_count: usize,
}

/// One flattened visible row rendered inside the virtualized Library tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisibleTreeRow {
    pub node_idx: usize,
    pub path: PathBuf,
    pub depth: usize,
    pub label: String,
    pub rel_path: String,
    pub kind: TreeNodeKind,
    pub entry_index: Option<usize>,
    pub health: Option<EntryHealth>,
    pub has_children: bool,
    pub expanded: bool,
    pub archived: bool,
    pub form_only: bool,
    pub open_requests: usize,
    pub playable_count: usize,
    pub row_key: String,
}

/// Action returned when activating the currently focused tree row (e.g. `Enter`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeActivate {
    Open(PathBuf),
    Toggled(PathBuf, bool),
    None,
}

/// Stable virtual-row key derived from the full target path.
pub fn row_key_for_path(path: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("lib-row-{hash:016x}")
}

/// Retained UI model for the hierarchical Library tree drawer.
#[derive(Clone, Debug, Default)]
pub struct LibraryTree {
    /// Inline tree filter input state.
    pub filter: TextEdit,
    nodes: Vec<TreeNode>,
    roots: Vec<usize>,
    by_path: BTreeMap<PathBuf, usize>,
    expanded: BTreeSet<PathBuf>,
    known_folders: BTreeSet<PathBuf>,
    filter_collapsed: BTreeSet<PathBuf>,
    focused_path: Option<PathBuf>,
    last_revealed_active: Option<PathBuf>,
    visible: Vec<VisibleTreeRow>,
    version: u64,
}

impl LibraryTree {
    /// Rebuild the tree from canonical library entries and form-only grouping folders,
    /// preserving user expansion state and focused row across refreshes.
    pub fn rebuild(
        &mut self,
        entries: &[LibraryEntry],
        folders: &[(PathBuf, PathBuf)],
        active: Option<&Path>,
    ) {
        let prev_focused = self.focused_path.clone();

        self.nodes.clear();
        self.roots.clear();
        self.by_path.clear();

        let mut root_set = BTreeSet::new();
        for entry in entries {
            root_set.insert(entry.root.clone());
        }
        for (root, _) in folders {
            root_set.insert(root.clone());
        }

        let root_labels = build_root_labels(&root_set);
        for root in &root_set {
            let label = root_labels
                .get(root)
                .cloned()
                .unwrap_or_else(|| root_category_label(root));
            let archived = is_archive_folder(root);
            let idx = self.nodes.len();
            self.nodes.push(TreeNode {
                path: root.clone(),
                root: root.clone(),
                parent: None,
                search_text: label.to_ascii_lowercase(),
                label,
                rel_path: String::new(),
                kind: TreeNodeKind::Root,
                entry_index: None,
                health: None,
                children: Vec::new(),
                archived,
                form_only: false,
                open_requests: 0,
                descendant_open_requests: 0,
                playable_count: 0,
            });
            self.by_path.insert(root.clone(), idx);
            self.roots.push(idx);
        }

        for (root, folder) in folders {
            let idx = self.ensure_node(root, folder, TreeNodeKind::Folder);
            self.nodes[idx].form_only = true;
        }
        for (entry_idx, entry) in entries.iter().enumerate() {
            let kind = if entry.is_dir {
                TreeNodeKind::Folder
            } else {
                TreeNodeKind::File
            };
            let idx = self.ensure_node(&entry.root, &entry.path, kind);
            let node = &mut self.nodes[idx];
            node.health = Some(entry.health.clone());
            node.entry_index = Some(entry_idx);
            node.form_only = false;
            node.archived |= entry.archived;
            node.open_requests = entry.open_requests;
            append_search_term(&mut node.search_text, &entry.category);
        }

        self.sort_tree();
        // Every child was inserted after its parent, including for overlapping scan roots.
        for idx in (0..self.nodes.len()).rev() {
            let node = &mut self.nodes[idx];
            node.playable_count += usize::from(node.health == Some(EntryHealth::Playable));
            let playable = node.playable_count;
            let requests = node.descendant_open_requests + node.open_requests;
            if let Some(parent) = node.parent {
                self.nodes[parent].playable_count += playable;
                self.nodes[parent].descendant_open_requests += requests;
            }
        }
        for node in &self.nodes {
            if node.kind != TreeNodeKind::File
                && self.known_folders.insert(node.path.clone())
                && default_folder_expanded(node, Path::new(&node.rel_path).components().count())
            {
                self.expanded.insert(node.path.clone());
            }
        }
        // Keep `known_folders` and `expanded` intact across transient parse breaks so
        // user expansion choices survive temporary edits; only prune transient filter collapses.
        self.filter_collapsed
            .retain(|p| self.by_path.contains_key(p));

        if let Some(active_path) = active
            && self.by_path.contains_key(active_path)
            && self.last_revealed_active.as_deref() != Some(active_path)
        {
            self.expand_ancestors_of(active_path);
            self.last_revealed_active = Some(active_path.to_path_buf());
        }

        self.recompute_visible();
        self.restore_focus(prev_focused.as_deref(), active);
        self.bump_version();
    }

    /// Expand all ancestors of `path` so the target is visible, optionally moving keyboard focus
    /// (skipped when the user moved their tree cursor during an async compile).
    /// Returns the row key to scroll into view when present in the tree.
    pub fn reveal_entry(&mut self, path: &Path, move_focus: bool) -> Option<String> {
        if !self.by_path.contains_key(path) {
            return None;
        }
        self.last_revealed_active = Some(path.to_path_buf());
        self.expand_ancestors_of(path);
        self.recompute_visible();
        if self.is_filtering() && !self.visible.iter().any(|r| r.path == path) {
            self.clear_filter();
        }
        if move_focus || self.focused_path.is_none() {
            self.focused_path = Some(path.to_path_buf());
        }
        self.bump_version();
        Some(row_key_for_path(path))
    }

    /// Expand all ancestors of `path` so the newly active piece is visible, and focus it.
    pub fn reveal(&mut self, path: &Path) {
        let _ = self.reveal_entry(path, true);
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn visible_rows(&self) -> &[VisibleTreeRow] {
        &self.visible
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn filter_text(&self) -> &str {
        &self.filter.text
    }

    pub fn is_filtering(&self) -> bool {
        !self.filter.text.trim().is_empty()
    }

    pub fn focused_path(&self) -> Option<&Path> {
        self.focused_path.as_deref()
    }

    pub fn focused_index(&self) -> Option<usize> {
        let fp = self.focused_path.as_deref()?;
        self.visible.iter().position(|r| r.path == fp)
    }

    pub fn focused_row(&self) -> Option<&VisibleTreeRow> {
        let idx = self.focused_index()?;
        self.visible.get(idx)
    }

    pub fn set_focused_path(&mut self, path: &Path) {
        if self.focused_path.as_deref() != Some(path) {
            self.focused_path = Some(path.to_path_buf());
            self.bump_version();
        }
    }

    pub fn is_expanded(&self, path: &Path) -> bool {
        if self.is_filtering() {
            !self.filter_collapsed.contains(path)
        } else {
            self.expanded.contains(path)
        }
    }

    /// Re-run inline filtering after `self.filter` changes.
    pub fn refilter(&mut self) {
        self.filter_collapsed.clear();
        self.recompute_visible();
        let query = self.filter.text.trim().to_ascii_lowercase();
        let terms: Vec<&str> = query.split_whitespace().collect();
        let matches = |row: &VisibleTreeRow| {
            matches_path_query_lower(&self.nodes[row.node_idx].search_text, &terms)
        };
        self.focused_path = self
            .visible
            .iter()
            .find(|row| Some(&row.path) == self.focused_path.as_ref() && matches(row))
            .or_else(|| {
                self.visible
                    .iter()
                    .find(|row| row.entry_index.is_some() && matches(row))
            })
            .or_else(|| self.visible.iter().find(|row| matches(row)))
            .map(|row| row.path.clone());
        self.bump_version();
    }

    pub fn set_filter_text(&mut self, text: &str) {
        self.filter = TextEdit::new(text);
        self.refilter();
    }

    pub fn clear_filter(&mut self) {
        self.filter = TextEdit::new("");
        self.refilter();
    }

    /// Toggle expansion of folder `path`. Returns the new expanded state.
    pub fn toggle_expand(&mut self, path: &Path) -> bool {
        if !self.node_has_children(path) {
            return false;
        }
        let now_open = if self.is_filtering() {
            if self.filter_collapsed.contains(path) {
                self.filter_collapsed.remove(path);
                true
            } else {
                self.filter_collapsed.insert(path.to_path_buf());
                false
            }
        } else if self.expanded.contains(path) {
            self.expanded.remove(path);
            false
        } else {
            self.expanded.insert(path.to_path_buf());
            true
        };
        self.recompute_visible();
        self.ensure_focus_visible(Some(path));
        self.bump_version();
        now_open
    }

    pub fn expand(&mut self, path: &Path) -> bool {
        if !self.node_has_children(path) || self.is_expanded(path) {
            return false;
        }
        if self.is_filtering() {
            self.filter_collapsed.remove(path);
        } else {
            self.expanded.insert(path.to_path_buf());
        }
        self.recompute_visible();
        self.bump_version();
        true
    }

    pub fn collapse(&mut self, path: &Path) -> bool {
        if !self.node_has_children(path) || !self.is_expanded(path) {
            return false;
        }
        if self.is_filtering() {
            self.filter_collapsed.insert(path.to_path_buf());
        } else {
            self.expanded.remove(path);
        }
        self.recompute_visible();
        self.ensure_focus_visible(Some(path));
        self.bump_version();
        true
    }

    /// Move focus vertically through visible rows (clamped at ends).
    pub fn move_focus(&mut self, delta: isize) -> Option<&VisibleTreeRow> {
        if self.visible.is_empty() {
            self.focused_path = None;
            return None;
        }
        let len = self.visible.len() as isize;
        let next = match self.focused_index() {
            Some(cur) => (cur as isize + delta).clamp(0, len - 1) as usize,
            None => {
                if delta < 0 {
                    self.visible.len() - 1
                } else {
                    0
                }
            }
        };
        let path = self.visible[next].path.clone();
        if self.focused_path.as_deref() != Some(path.as_path()) {
            self.focused_path = Some(path);
            self.bump_version();
        }
        self.visible.get(next)
    }

    pub fn focus_first(&mut self) -> Option<&VisibleTreeRow> {
        let first = self.visible.first()?.path.clone();
        if self.focused_path.as_deref() != Some(first.as_path()) {
            self.focused_path = Some(first);
            self.bump_version();
        }
        self.visible.first()
    }

    pub fn focus_last(&mut self) -> Option<&VisibleTreeRow> {
        let last = self.visible.last()?.path.clone();
        if self.focused_path.as_deref() != Some(last.as_path()) {
            self.focused_path = Some(last);
            self.bump_version();
        }
        self.visible.last()
    }

    /// Standard tree Right-arrow behavior:
    /// - Collapsed folder with children -> expand it.
    /// - Expanded folder with visible children -> move focus to its first child.
    /// - Leaf -> keep focus on current row.
    pub fn handle_right(&mut self) -> Option<&VisibleTreeRow> {
        let idx = match self.focused_index() {
            Some(i) => i,
            None => return self.focus_first(),
        };
        let row = self.visible[idx].clone();
        if row.has_children {
            if !row.expanded {
                self.expand(&row.path);
                return self.focused_row();
            }
            if let Some(next) = self.visible.get(idx + 1)
                && self.nodes[next.node_idx].parent == Some(row.node_idx)
            {
                let child_path = next.path.clone();
                self.set_focused_path(&child_path);
                return self.focused_row();
            }
        }
        self.visible.get(idx)
    }

    /// Standard tree Left-arrow behavior:
    /// - Expanded folder with children -> collapse it.
    /// - Collapsed folder or leaf -> move focus to its parent folder (if visible).
    pub fn handle_left(&mut self) -> Option<&VisibleTreeRow> {
        let idx = match self.focused_index() {
            Some(i) => i,
            None => return self.focus_first(),
        };
        let row = self.visible[idx].clone();
        if row.has_children && row.expanded {
            self.collapse(&row.path);
            return self.focused_row();
        }
        if let Some(parent_idx) = self.nodes[row.node_idx].parent {
            let parent_path = self.nodes[parent_idx].path.clone();
            if self.visible.iter().any(|r| r.path == parent_path) {
                self.set_focused_path(&parent_path);
                return self.focused_row();
            }
        }
        self.visible.get(idx)
    }

    /// Activate the focused row (`Enter`):
    /// - Playable file or playable folder -> `TreeActivate::Open(path)`.
    /// - Grouping-only folder with children -> toggle expand/collapse.
    /// - Empty form-only folder -> `TreeActivate::None`.
    pub fn activate_focused(&mut self) -> TreeActivate {
        let Some(row) = self.focused_row().cloned() else {
            return TreeActivate::None;
        };
        if row.entry_index.is_some() {
            return TreeActivate::Open(row.path);
        }
        if row.has_children {
            let expanded = self.toggle_expand(&row.path);
            return TreeActivate::Toggled(row.path, expanded);
        }
        TreeActivate::None
    }

    /// Look up a tree node by canonical path (useful for diagnostics & tests).
    pub fn node(&self, path: &Path) -> Option<&TreeNode> {
        let &idx = self.by_path.get(path)?;
        self.nodes.get(idx)
    }

    // ---- Internals ----

    fn bump_version(&mut self) {
        self.version = self.version.wrapping_add(1);
    }

    fn node_has_children(&self, path: &Path) -> bool {
        self.by_path
            .get(path)
            .is_some_and(|&idx| !self.nodes[idx].children.is_empty())
    }

    /// The scanner supplies canonical paths below roots already registered by `rebuild`.
    fn ensure_node(&mut self, root: &Path, path: &Path, kind: TreeNodeKind) -> usize {
        if let Some(&idx) = self.by_path.get(path) {
            return idx;
        }
        let parent_path = path.parent().expect("non-root library path has a parent");
        let parent = self.ensure_node(root, parent_path, TreeNodeKind::Folder);
        let rel_path = relative_slash_path(root, path);
        let label = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let root_label = &self.nodes[self.by_path[root]].label;
        let idx = self.nodes.len();
        self.nodes.push(TreeNode {
            path: path.to_owned(),
            root: root.to_owned(),
            parent: Some(parent),
            label,
            search_text: format!("{root_label}/{rel_path}").to_ascii_lowercase(),
            rel_path,
            kind,
            entry_index: None,
            health: None,
            children: Vec::new(),
            archived: self.nodes[parent].archived || is_archive_folder(path),
            form_only: false,
            open_requests: 0,
            descendant_open_requests: 0,
            playable_count: 0,
        });
        self.by_path.insert(path.to_owned(), idx);
        self.nodes[parent].children.push(idx);
        idx
    }

    fn sort_tree(&mut self) {
        let nodes = &self.nodes;
        self.roots.sort_by(|&a, &b| {
            let na = &nodes[a];
            let nb = &nodes[b];
            let a_ex = na.label.eq_ignore_ascii_case("examples");
            let b_ex = nb.label.eq_ignore_ascii_case("examples");
            (a_ex, na.archived, na.label.to_ascii_lowercase(), &na.path).cmp(&(
                b_ex,
                nb.archived,
                nb.label.to_ascii_lowercase(),
                &nb.path,
            ))
        });

        let count = self.nodes.len();
        for i in 0..count {
            let mut kids = std::mem::take(&mut self.nodes[i].children);
            kids.sort_by(|&a, &b| {
                let na = &self.nodes[a];
                let nb = &self.nodes[b];
                let a_file = na.kind == TreeNodeKind::File;
                let b_file = nb.kind == TreeNodeKind::File;
                (na.archived, a_file, na.label.to_ascii_lowercase(), &na.path).cmp(&(
                    nb.archived,
                    b_file,
                    nb.label.to_ascii_lowercase(),
                    &nb.path,
                ))
            });
            kids.dedup();
            self.nodes[i].children = kids;
        }
    }

    fn expand_ancestors_of(&mut self, path: &Path) {
        let Some(&idx) = self.by_path.get(path) else {
            return;
        };
        let mut cur = self.nodes[idx].parent;
        while let Some(pidx) = cur {
            let ppath = self.nodes[pidx].path.clone();
            self.expanded.insert(ppath.clone());
            self.filter_collapsed.remove(&ppath);
            cur = self.nodes[pidx].parent;
        }
    }

    fn recompute_visible(&mut self) {
        self.visible.clear();
        if self.nodes.is_empty() {
            return;
        }

        let q = self.filter.text.trim().to_ascii_lowercase();
        let terms: Vec<&str> = q.split_whitespace().collect();

        let mut include = vec![terms.is_empty(); self.nodes.len()];
        if !terms.is_empty() {
            for idx in (0..self.nodes.len()).rev() {
                let node = &self.nodes[idx];
                include[idx] |= matches_path_query_lower(&node.search_text, &terms);
                if include[idx]
                    && let Some(parent) = node.parent
                {
                    include[parent] = true;
                }
            }
        }
        for idx in self.roots.clone() {
            if include[idx] {
                self.push_visible(idx, 0, &include);
            }
        }
    }

    fn push_visible(&mut self, idx: usize, depth: usize, include: &[bool]) {
        let node = &self.nodes[idx];
        let has_children = node.children.iter().any(|&kid| include[kid]);
        let expanded = has_children && self.is_expanded(&node.path);
        let badge_reqs = if !expanded && node.open_requests == 0 {
            node.descendant_open_requests
        } else {
            node.open_requests
        };
        self.visible.push(VisibleTreeRow {
            node_idx: idx,
            path: node.path.clone(),
            depth,
            label: node.label.clone(),
            rel_path: node.rel_path.clone(),
            kind: node.kind,
            entry_index: node.entry_index,
            health: node.health.clone(),
            has_children,
            expanded,
            archived: node.archived,
            form_only: node.form_only,
            open_requests: badge_reqs,
            playable_count: node.playable_count,
            row_key: row_key_for_path(&node.path),
        });
        if expanded {
            for kid in self.nodes[idx].children.clone() {
                if include[kid] {
                    self.push_visible(kid, depth + 1, include);
                }
            }
        }
    }

    fn restore_focus(&mut self, prev_focused: Option<&Path>, active: Option<&Path>) {
        if let Some(prev) = prev_focused {
            if self.visible.iter().any(|r| r.path == prev) {
                self.focused_path = Some(prev.to_path_buf());
                return;
            }
            // If previously focused node is hidden inside a collapsed ancestor, focus that ancestor.
            if let Some(anc) = self.nearest_visible_ancestor(prev) {
                self.focused_path = Some(anc);
                return;
            }
        }
        if let Some(act) = active
            && self.visible.iter().any(|r| r.path == act)
        {
            self.focused_path = Some(act.to_path_buf());
            return;
        }
        self.focused_path = self.visible.first().map(|r| r.path.clone());
    }

    fn ensure_focus_visible(&mut self, fallback: Option<&Path>) {
        if let Some(fp) = self.focused_path.as_deref()
            && self.visible.iter().any(|r| r.path == fp)
        {
            return;
        }
        if let Some(fb) = fallback
            && self.visible.iter().any(|r| r.path == fb)
        {
            self.focused_path = Some(fb.to_path_buf());
            return;
        }
        if let Some(fp) = self.focused_path.clone()
            && let Some(anc) = self.nearest_visible_ancestor(&fp)
        {
            self.focused_path = Some(anc);
            return;
        }
        self.focused_path = self.visible.first().map(|r| r.path.clone());
    }

    fn nearest_visible_ancestor(&self, path: &Path) -> Option<PathBuf> {
        let mut cur = self
            .by_path
            .get(path)
            .copied()
            .and_then(|i| self.nodes[i].parent);
        while let Some(pidx) = cur {
            let ppath = &self.nodes[pidx].path;
            if self.visible.iter().any(|r| r.path == *ppath) {
                return Some(ppath.clone());
            }
            cur = self.nodes[pidx].parent;
        }
        None
    }
}

/// Default initial expansion policy for newly discovered folder nodes:
/// - Archived/revisions folders start collapsed.
/// - Root folders start expanded.
/// - Playable piece directories start collapsed (except when they are a root or active ancestor).
/// - Form-only grouping folders with children start expanded so their playable `.mz` mixes show.
/// - Intermediate grouping folders start expanded up to depth 2.
fn default_folder_expanded(node: &TreeNode, depth: usize) -> bool {
    if node.archived {
        return false;
    }
    match node.kind {
        TreeNodeKind::Root => true,
        TreeNodeKind::File => false,
        TreeNodeKind::Folder => {
            if node.entry_index.is_some() {
                false
            } else if node.form_only {
                !node.children.is_empty()
            } else {
                depth <= 2
            }
        }
    }
}

fn build_root_labels(roots: &BTreeSet<PathBuf>) -> BTreeMap<PathBuf, String> {
    let mut base_counts: BTreeMap<String, usize> = BTreeMap::new();
    for root in roots {
        let base = root_category_label(root);
        *base_counts.entry(base).or_default() += 1;
    }
    let mut labels = BTreeMap::new();
    for root in roots {
        let base = root_category_label(root);
        let label = if base_counts.get(&base).copied().unwrap_or(0) > 1 {
            if let Some(parent) = root
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
            {
                format!("{base} ({parent})")
            } else {
                base
            }
        } else {
            base
        };
        labels.insert(root.clone(), label);
    }
    labels
}

fn relative_slash_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .ok()
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default()
}

fn append_search_term(dst: &mut String, extra: &str) {
    let lower = extra.to_ascii_lowercase();
    if !lower.is_empty() && !dst.contains(&lower) {
        if !dst.is_empty() {
            dst.push(' ');
        }
        dst.push_str(&lower);
    }
}

/// Middle-truncate long `.mz` filenames so trailing variant suffixes (e.g. `_v3.mz`,
/// `_mix_b.mz`) remain legible in narrow Library drawer widths.
pub fn middle_truncate_filename(name: &str, max_chars: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= max_chars || max_chars < 8 {
        return name.to_owned();
    }
    // Prefer preserving from the last `_` or `-` variant separator when it fits cleanly.
    let max_tail = ((max_chars * 2) / 3).min(max_chars.saturating_sub(4));
    let tail_len = chars
        .iter()
        .rposition(|&c| c == '_' || c == '-')
        .map(|pos| chars.len() - pos)
        .filter(|&len| len >= 5 && len <= max_tail)
        .unwrap_or_else(|| (max_chars / 2).clamp(6, 10).min(max_tail));
    let head_len = max_chars.saturating_sub(tail_len + 1).max(2);
    let head: String = chars[..head_len].iter().collect();
    let tail: String = chars[chars.len() - tail_len..].iter().collect();
    format!("{head}…{tail}")
}

/// Open `path` unless it is already the active target and no piece switch is currently loading.
/// Clicking or pressing Enter on the current active target while a different switch is in flight
/// intentionally supersedes that pending switch.
pub fn open_library_target(st: &mut crate::state::DeskState, path: &Path) {
    let already_active = st.library.active_path.as_deref() == Some(path);
    if already_active && !st.is_piece_loading() {
        return;
    }
    st.open_piece_path(path);
}

/// Compute a distinct, full-filename top-bar label and clean relative tooltip for the active piece.
///
/// - For file targets, always shows the full filename (`mix_radio.mz`, `spine.mz`, `centrifuge_band.mz`).
/// - When multiple library entries share the same name or the target is archived, appends a concise
///   disambiguator (`spine.mz · pulse_study`, `spine.mz · v1`) after the filename so narrow top bars
///   never truncate the filename away.
/// - Never leaks full OS filesystem paths (like `/home/...`).
pub fn active_target_display(
    entries: &[LibraryEntry],
    active_path: Option<&Path>,
    compile_target_path: Option<&Path>,
    fallback_piece_name: &str,
) -> (String, String) {
    let matched = active_path
        .and_then(|ap| entries.iter().find(|e| e.path == ap))
        .or_else(|| compile_target_path.and_then(|cp| entries.iter().find(|e| e.path == cp)));

    if let Some(entry) = matched {
        let same_name: Vec<&LibraryEntry> = entries
            .iter()
            .filter(|e| e.name.eq_ignore_ascii_case(&entry.name))
            .collect();
        let needs_disambig = same_name.len() > 1 || entry.archived;
        let label = if needs_disambig {
            let short = entry_disambiguator(entry, 1);
            let collides = !short.is_empty()
                && same_name.iter().any(|other| {
                    other.path != entry.path && entry_disambiguator(other, 1) == short
                });
            let disambig = if collides {
                entry_disambiguator(entry, 2)
            } else {
                short
            };
            if disambig.is_empty() {
                entry.name.clone()
            } else {
                format!("{} · {disambig}", entry.name)
            }
        } else {
            entry.name.clone()
        };

        let rel = relative_slash_path(&entry.root, &entry.path);
        let root_lbl = root_category_label(&entry.root);
        let full_rel = if rel.is_empty() {
            root_lbl
        } else {
            format!("{root_lbl}/{rel}")
        };
        let suffix = match (entry.archived, entry.is_dir) {
            (true, true) => " (archived piece folder)",
            (true, false) => " (archived)",
            (false, true) => " (piece folder)",
            (false, false) => "",
        };
        return (label, format!("Switch piece · Active: {full_rel}{suffix}"));
    }

    if let Some(path) = active_path.or(compile_target_path)
        && let Some(fname) = path.file_name().and_then(|s| s.to_str())
        && !fname.is_empty()
    {
        return (fname.to_owned(), format!("Switch piece · Active: {fname}"));
    }

    (fallback_piece_name.to_owned(), "Switch piece".to_owned())
}

fn entry_disambiguator(entry: &LibraryEntry, segments: usize) -> String {
    let rel = entry.path.strip_prefix(&entry.root).ok();
    let parent_comps: Vec<String> = rel
        .and_then(|r| r.parent())
        .map(|p| {
            p.components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    if parent_comps.is_empty() {
        return root_category_label(&entry.root);
    }
    let take = segments.min(parent_comps.len());
    parent_comps[parent_comps.len() - take..].join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys;
    use crate::state::{DeskState, Dock};
    use crate::view;
    use rune::runtime::{Env, Runtime};
    use rune::{Key, KeyEvent, Mods};
    use std::time::SystemTime;

    fn make_entry(
        root: &Path,
        rel: &str,
        is_dir: bool,
        archived: bool,
        open_requests: usize,
    ) -> LibraryEntry {
        let path = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let parent = Path::new(rel).parent().unwrap_or(Path::new(""));
        let cat = Path::new(&root_category_label(root)).join(parent);
        LibraryEntry {
            name,
            category: cat.to_string_lossy().replace('\\', "/"),
            path,
            root: root.to_path_buf(),
            is_dir,
            archived,
            modified: SystemTime::UNIX_EPOCH,
            open_requests,
            health: EntryHealth::Playable,
        }
    }

    fn key_ev(key: Key) -> KeyEvent {
        KeyEvent {
            key,
            mods: Mods::default(),
        }
    }

    fn click_center(rt: &mut Runtime<DeskState>, key: &str) {
        let (rect, _) = rt
            .presented(key)
            .unwrap_or_else(|| panic!("expected presented element `{key}`"));
        let cx = rect[0] + rect[2] * 0.5;
        let cy = rect[1] + rect[3] * 0.5;
        rt.pointer_move(cx, cy);
        rt.pointer_down(cx, cy);
        rt.pointer_up(cx, cy);
        rt.frame(0.016);
        rt.frame(0.016);
    }

    #[test]
    fn tree_groups_entries_form_only_ancestors_empty_form_dirs_and_archives() {
        let proj = PathBuf::from("/virtual/muz2-projects");
        let examples = PathBuf::from("/virtual/examples");

        let entries = vec![
            make_entry(&proj, "electronic/pulse_study", true, false, 2),
            make_entry(&proj, "electronic/pulse_study/spine.mz", false, false, 0),
            make_entry(&proj, "electronic/pulse_study/mix_club.mz", false, false, 0),
            make_entry(&proj, "electronic/pulse_study/revisions/v1", true, true, 0),
            make_entry(
                &proj,
                "electronic/pulse_study/revisions/v1/spine.mz",
                false,
                true,
                0,
            ),
            make_entry(&proj, "studio/form_host/alt_mix.mz", false, false, 0),
            make_entry(&examples, "centrifuge_band.mz", false, false, 0),
        ];
        let folders = vec![
            (proj.clone(), proj.join("electronic/pulse_study")),
            (proj.clone(), proj.join("studio/form_host")),
            (proj.clone(), proj.join("studio/empty_form_only")),
        ];

        let mut tree = LibraryTree::default();
        tree.rebuild(&entries, &folders, None);

        // Roots order: projects before examples
        let visible_labels: Vec<&str> = tree
            .visible_rows()
            .iter()
            .map(|r| r.label.as_str())
            .collect();
        assert_eq!(visible_labels[0], "projects");
        assert!(visible_labels.contains(&"electronic"));
        assert!(visible_labels.contains(&"pulse_study"));
        // Playable piece dir starts collapsed so its internal spine.mz/revisions aren't cluttering initial view
        assert!(!visible_labels.contains(&"mix_club.mz"));
        assert!(!visible_labels.contains(&"revisions"));
        // Form-only host with playable mix starts expanded so alt_mix.mz is visible
        assert!(visible_labels.contains(&"form_host"));
        assert!(visible_labels.contains(&"alt_mix.mz"));
        // Empty form-only directory is still exposed as a grouping-only node!
        let empty_row = tree
            .visible_rows()
            .iter()
            .find(|r| r.label == "empty_form_only")
            .expect("empty form-only dir must appear in tree");
        assert!(empty_row.form_only);
        assert!(empty_row.entry_index.is_none());
        assert!(!empty_row.has_children);

        // Playable piece dir is NOT marked form_only, while form_host IS marked form_only
        assert!(
            !tree
                .node(&proj.join("electronic/pulse_study"))
                .unwrap()
                .form_only
        );
        assert!(tree.node(&proj.join("studio/form_host")).unwrap().form_only);
        assert!(
            tree.node(&proj.join("studio/form_host"))
                .unwrap()
                .entry_index
                .is_none()
        );

        // Expanding pulse_study shows non-archived files BEFORE archived revisions/
        assert!(tree.expand(&proj.join("electronic/pulse_study")));
        let pulse_pos = tree
            .visible_rows()
            .iter()
            .position(|r| r.label == "pulse_study")
            .unwrap();
        let after_pulse: Vec<&str> = tree.visible_rows()[pulse_pos + 1..pulse_pos + 4]
            .iter()
            .map(|r| r.label.as_str())
            .collect();
        assert_eq!(after_pulse, vec!["mix_club.mz", "spine.mz", "revisions"]);
        // Revisions folder itself starts collapsed
        assert!(!tree.visible_rows()[pulse_pos + 3].expanded);
        assert!(tree.visible_rows()[pulse_pos + 3].archived);
    }

    #[test]
    fn rebuild_preserves_user_expansion_and_focus_and_reveal_expands_ancestors() {
        let proj = PathBuf::from("/virtual/muz2-projects");
        let entries = vec![
            make_entry(&proj, "electronic/pulse_study", true, false, 0),
            make_entry(&proj, "electronic/pulse_study/mix_club.mz", false, false, 0),
            make_entry(
                &proj,
                "electronic/pulse_study/revisions/v1/spine.mz",
                false,
                true,
                0,
            ),
            make_entry(&proj, "studio/quartet.mz", false, false, 0),
        ];
        let folders = vec![(proj.clone(), proj.join("electronic/pulse_study"))];
        let active_a = proj.join("electronic/pulse_study");
        let archived_target = proj.join("electronic/pulse_study/revisions/v1/spine.mz");

        let mut tree = LibraryTree::default();
        tree.rebuild(&entries, &folders, Some(&active_a));

        // User manually collapses `studio` and expands `pulse_study`, and focuses `mix_club.mz`
        assert!(tree.collapse(&proj.join("studio")));
        assert!(tree.expand(&active_a));
        let mix_path = proj.join("electronic/pulse_study/mix_club.mz");
        tree.set_focused_path(&mix_path);

        // Refresh (`rebuild` with same active): user expansion and focus are preserved!
        tree.rebuild(&entries, &folders, Some(&active_a));
        assert!(!tree.is_expanded(&proj.join("studio")));
        assert!(tree.is_expanded(&active_a));
        assert_eq!(tree.focused_path(), Some(mix_path.as_path()));

        // Switching to a deeply nested archived target calls `reveal`: expands all ancestors & focuses it!
        tree.reveal(&archived_target);
        assert!(tree.is_expanded(&proj.join("electronic/pulse_study/revisions")));
        assert!(tree.is_expanded(&proj.join("electronic/pulse_study/revisions/v1")));
        assert_eq!(tree.focused_path(), Some(archived_target.as_path()));
        assert!(
            tree.visible_rows()
                .iter()
                .any(|r| r.path == archived_target)
        );

        // Async startup order: `reveal` called on empty tree before `rebuild` still reveals on first scan!
        let mut async_tree = LibraryTree::default();
        async_tree.reveal(&archived_target);
        async_tree.rebuild(&entries, &folders, Some(&archived_target));
        assert!(async_tree.is_expanded(&proj.join("electronic/pulse_study")));
        assert!(async_tree.is_expanded(&proj.join("electronic/pulse_study/revisions")));
        assert!(async_tree.is_expanded(&proj.join("electronic/pulse_study/revisions/v1")));
        assert!(
            async_tree
                .visible_rows()
                .iter()
                .any(|r| r.path == archived_target)
        );
    }

    #[test]
    fn inline_filter_matches_and_restores_expansion_when_cleared() {
        let proj = PathBuf::from("/virtual/muz2-projects");
        let entries = vec![
            make_entry(&proj, "electronic/pulse_study", true, false, 0),
            make_entry(&proj, "electronic/pulse_study/mix_club.mz", false, false, 0),
            make_entry(&proj, "studio/quartet.mz", false, false, 0),
        ];
        let mut tree = LibraryTree::default();
        tree.rebuild(&entries, &[], None);

        // Initially pulse_study is collapsed so mix_club.mz is hidden
        assert!(!tree.is_expanded(&proj.join("electronic/pulse_study")));
        assert!(!tree.visible_rows().iter().any(|r| r.label == "mix_club.mz"));

        // Filtering for "club" auto-expands ancestors and surfaces mix_club.mz
        tree.set_filter_text("club");
        let labels: Vec<&str> = tree
            .visible_rows()
            .iter()
            .map(|r| r.label.as_str())
            .collect();
        assert_eq!(
            labels,
            vec!["projects", "electronic", "pulse_study", "mix_club.mz"]
        );
        assert_eq!(
            tree.focused_path(),
            Some(proj.join("electronic/pulse_study/mix_club.mz").as_path())
        );

        // Clearing filter restores the original collapsed state of pulse_study!
        tree.clear_filter();
        assert!(!tree.is_expanded(&proj.join("electronic/pulse_study")));
        assert!(!tree.visible_rows().iter().any(|r| r.label == "mix_club.mz"));
        assert!(tree.visible_rows().iter().any(|r| r.label == "quartet.mz"));
    }

    #[test]
    fn active_target_display_uses_full_filenames_and_disambiguates_duplicates() {
        let proj = PathBuf::from("/virtual/muz2-projects");
        let examples = PathBuf::from("/virtual/examples");
        let entries = vec![
            make_entry(&proj, "pulse_study", true, false, 0),
            make_entry(&proj, "pulse_study/spine.mz", false, false, 0),
            make_entry(&proj, "pulse_study/mix_club.mz", false, false, 0),
            make_entry(&proj, "pulse_study/revisions/v1/spine.mz", false, true, 0),
            make_entry(&proj, "quartet/spine.mz", false, false, 0),
            make_entry(&examples, "centrifuge_band.mz", false, false, 0),
        ];

        let (lbl_dir, _) = active_target_display(
            &entries,
            Some(&proj.join("pulse_study")),
            None,
            "pulse_study",
        );
        let (lbl_spine, _) = active_target_display(
            &entries,
            Some(&proj.join("pulse_study/spine.mz")),
            None,
            "pulse_study",
        );
        let (lbl_mix, _) = active_target_display(
            &entries,
            Some(&proj.join("pulse_study/mix_club.mz")),
            None,
            "pulse_study",
        );
        let (lbl_rev, tip_rev) = active_target_display(
            &entries,
            Some(&proj.join("pulse_study/revisions/v1/spine.mz")),
            None,
            "pulse_study",
        );
        let (lbl_quartet, _) = active_target_display(
            &entries,
            Some(&proj.join("quartet/spine.mz")),
            None,
            "quartet",
        );
        let (lbl_ex, _) = active_target_display(
            &entries,
            Some(&examples.join("centrifuge_band.mz")),
            None,
            "centrifuge_band",
        );

        assert_eq!(lbl_dir, "pulse_study");
        assert_eq!(lbl_mix, "mix_club.mz");
        assert_eq!(lbl_ex, "centrifuge_band.mz");
        assert_eq!(lbl_spine, "spine.mz · pulse_study");
        assert_eq!(lbl_rev, "spine.mz · v1");
        assert_eq!(lbl_quartet, "spine.mz · quartet");
        assert!(tip_rev.contains("archived"));
        assert!(!tip_rev.contains("/virtual/"));
        // All 4 targets inside pulse_study have completely distinct display labels!
        let set: BTreeSet<_> = [&lbl_dir, &lbl_spine, &lbl_mix, &lbl_rev]
            .into_iter()
            .collect();
        assert_eq!(set.len(), 4);
    }

    #[test]
    fn headless_ui_clicks_focused_tree_arrows_preserves_space_and_shortcuts() {
        let proj = PathBuf::from("/virtual/muz2-projects");
        let entries = vec![
            make_entry(&proj, "electronic/pulse_study", true, false, 1),
            make_entry(&proj, "electronic/pulse_study/mix_club.mz", false, false, 0),
            make_entry(&proj, "electronic/pulse_study/spine.mz", false, false, 0),
            make_entry(&proj, "studio/quartet.mz", false, false, 0),
        ];
        let folders = vec![
            (proj.clone(), proj.join("electronic/pulse_study")),
            (proj.clone(), proj.join("studio/empty_form")),
        ];

        let mut st = DeskState::demo_session(true);
        st.viewport = (1280.0, 800.0);
        st.library.entries = entries;
        st.library.folders = folders;
        st.library.active_path = Some(proj.join("electronic/pulse_study/mix_club.mz"));
        st.library.tree.rebuild(
            &st.library.entries,
            &st.library.folders,
            st.library.active_path.as_deref(),
        );
        st.library.drawer_open = true;

        let mut rt = Runtime::new(st, view::desk_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.on_key = Some(keys::on_key);
        rt.frame(0.0);
        rt.frame(0.016);

        // Top bar displays distinct full filename of active target
        let elems = rt.elements();
        assert!(
            elems
                .iter()
                .any(|e| e.text.as_deref() == Some("mix_club.mz")),
            "top bar / tree must render full filename `mix_club.mz`"
        );

        let pulse_path = proj.join("electronic/pulse_study");
        let pulse_chev_key = format!("{}-chev", row_key_for_path(&pulse_path));
        let seq_before = rt.state.pending_compile_seq;
        assert!(rt.state.library.tree.is_expanded(&pulse_path));
        click_center(&mut rt, &pulse_chev_key);
        assert!(
            !rt.state.library.tree.is_expanded(&pulse_path),
            "clicking chevron must collapse playable folder"
        );
        assert_eq!(
            rt.state.pending_compile_seq, seq_before,
            "clicking chevron must NOT switch pieces"
        );
        assert_eq!(
            rt.state.library.tree.focused_path(),
            Some(pulse_path.as_path())
        );

        let tick_before = rt.state.playhead_tick();
        rt.key(key_ev(Key::Right));
        rt.frame(0.016);
        assert!(
            rt.state.library.tree.is_expanded(&pulse_path),
            "Right arrow on focused collapsed folder must expand it"
        );
        assert_eq!(
            rt.state.playhead_tick(),
            tick_before,
            "Right arrow while tree focused must NOT scrub timeline"
        );

        rt.key(key_ev(Key::Down));
        rt.frame(0.016);
        assert_eq!(
            rt.state.library.tree.focused_path(),
            Some(proj.join("electronic/pulse_study/mix_club.mz").as_path())
        );

        assert!(!rt.state.transport.playing);
        rt.key(key_ev(Key::Text(" ".into())));
        rt.frame(0.016);
        assert!(
            rt.state.transport.playing,
            "Space must toggle playback even while Library tree is focused"
        );
        rt.key(key_ev(Key::Text(" ".into())));
        rt.frame(0.016);
        assert!(!rt.state.transport.playing);

        assert_eq!(rt.state.shell.dock, None);
        rt.key(key_ev(Key::Text("2".into())));
        rt.frame(0.016);
        assert_eq!(
            rt.state.shell.dock,
            Some(Dock::Mix),
            "number shortcut `2` must still open Mix while Library tree is focused"
        );
        assert!(!rt.state.transport.looping);
        rt.key(key_ev(Key::Text("l".into())));
        rt.frame(0.016);
        assert!(
            rt.state.transport.looping,
            "letter shortcut `l` must still toggle Loop while Library tree is focused"
        );

        let focus_before_blur = rt.state.library.tree.focused_path().map(Path::to_path_buf);
        rt.key(key_ev(Key::Escape));
        rt.frame(0.016);
        // Pressing Right now steps bars rather than touching tree focus!
        rt.key(key_ev(Key::Right));
        rt.frame(0.016);
        assert!(
            rt.state.playhead_tick() > tick_before,
            "after blurring tree, Right arrow must step arrangement bars"
        );
        assert_eq!(
            rt.state.library.tree.focused_path().map(Path::to_path_buf),
            focus_before_blur
        );

        //    but supersedes a pending switch when another target is loading!
        let active_mix = proj.join("electronic/pulse_study/mix_club.mz");
        let active_body_key = format!("{}-body", row_key_for_path(&active_mix));
        let seq_idle = rt.state.pending_compile_seq;
        assert!(!rt.state.is_piece_loading());
        click_center(&mut rt, &active_body_key);
        assert_eq!(
            rt.state.pending_compile_seq, seq_idle,
            "clicking already-active leaf while idle must skip redundant open"
        );
        rt.state.loading_piece_label = Some("quartet".into());
        assert!(rt.state.is_piece_loading());
        click_center(&mut rt, &active_body_key);
        assert_eq!(
            rt.state.pending_compile_seq,
            seq_idle + 1,
            "clicking current leaf while another target is loading must supersede the pending switch"
        );
    }

    #[test]
    fn headless_ui_inline_filter_typing_and_virtualized_large_tree() {
        let proj = PathBuf::from("/virtual/muz2-projects");
        let mut entries = Vec::new();
        for i in 0..240 {
            entries.push(make_entry(
                &proj,
                &format!("batch_{:02}/piece_{:03}.mz", i / 20, i),
                false,
                false,
                0,
            ));
        }
        let mut st = DeskState::demo_session(true);
        st.viewport = (1280.0, 800.0);
        st.library.entries = entries;
        st.library.tree.rebuild(&st.library.entries, &[], None);
        st.library.drawer_open = true;

        let mut rt = Runtime::new(st, view::desk_view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.on_key = Some(keys::on_key);
        rt.frame(0.0);
        rt.frame(0.016);

        // Virtualization: 253 visible rows exist, but Rune mounts only the windowed slice!
        assert!(rt.state.library.tree.visible_rows().len() > 240);
        let mounted_rows = rt
            .elements()
            .iter()
            .filter(|e| e.key.as_deref().is_some_and(|k| k.ends_with("-body")))
            .count();
        assert!(
            mounted_rows > 0 && mounted_rows < 120,
            "tree must virtualize rows instead of mounting all 253 (mounted {mounted_rows})"
        );

        // Click filter box, type "piece_199", verify live filtering & Down hands focus to tree!
        click_center(&mut rt, LIBRARY_FILTER_KEY);
        for ch in "piece_199".chars() {
            rt.key(key_ev(Key::Text(ch.to_string())));
        }
        rt.frame(0.016);
        rt.frame(0.016);
        assert_eq!(rt.state.library.tree.filter_text(), "piece_199");
        let visible_labels: Vec<String> = rt
            .state
            .library
            .tree
            .visible_rows()
            .iter()
            .map(|r| r.label.clone())
            .collect();
        assert_eq!(visible_labels, vec!["projects", "batch_09", "piece_199.mz"]);

        // Escape once while filter is non-empty clears the filter!
        rt.key(key_ev(Key::Escape));
        rt.frame(0.016);
        assert_eq!(rt.state.library.tree.filter_text(), "");
        assert!(rt.state.library.tree.visible_rows().len() > 240);

        // Click a playable row body -> focuses tree & triggers piece open!
        let target_path = proj.join("batch_00/piece_000.mz");
        let body_key = format!("{}-body", row_key_for_path(&target_path));
        let seq_before = rt.state.pending_compile_seq;
        click_center(&mut rt, &body_key);
        assert_eq!(
            rt.state.library.tree.focused_path(),
            Some(target_path.as_path())
        );
        assert_eq!(
            rt.state.pending_compile_seq,
            seq_before + 1,
            "clicking a playable row body must trigger open_piece_path"
        );
    }
}
