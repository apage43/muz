//! File discovery, sibling route scans and import resolution.
//! Evaluation sees a single ordered input for disk and editor builds.
use super::*;

/// The files [`compile_target`] loads for `path`, in load order (imports before their
/// importers), library modules included, without compiling them. Fails as `compile_target`
/// does when a file cannot be read or an import does not resolve.
pub fn target_source_files(path: &Path) -> Result<Vec<PathBuf>, Vec<Diagnostic>> {
    load_target(
        path,
        &mut CompileCosts::default(),
        &mut muz_sema::QueryDb::new(),
    )
    .map(|loaded| loaded.loaded_files)
}

/// What loading a target produced: every file it reads, with their text and resolved imports.
pub(super) struct LoadedTarget {
    pub(super) target_path: PathBuf,
    pub(super) root_dir: PathBuf,
    pub(super) loaded_files: Vec<PathBuf>,
    pub(super) sources: SourceFiles,
    pub(super) import_map: BTreeMap<(PathBuf, String), PathBuf>,
    pub(super) context: LoadContext,
}

pub(super) fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(super) fn declares_own_piece_or_form(file: &SourceFile) -> bool {
    file.items
        .iter()
        .any(|item| matches!(item, Item::Piece(_) | Item::Form(_)))
}

pub(super) fn has_piece_items(file: &SourceFile) -> bool {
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

pub(super) fn top_level_value_names(file: &SourceFile) -> BTreeSet<String> {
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

pub(super) fn index_sibling_ast(file: &SourceFile, index: &mut SiblingIndex) {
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

/// One disk snapshot per discovery. Membership, import resolution and
/// external files are checked afresh on every compile, including retries.
struct Loader<'a> {
    costs: &'a mut CompileCosts,
    db: &'a mut muz_sema::QueryDb,
    reads: SourceFiles,
}

impl Loader<'_> {
    fn read_source(&mut self, path: &Path) -> std::io::Result<std::sync::Arc<str>> {
        if let Some(src) = self.reads.get(path) {
            return Ok(src.clone());
        }
        let src: std::sync::Arc<str> = std::fs::read_to_string(path)?.into();
        self.costs.source_bytes += src.len() as u64;
        self.reads.insert(path.to_owned(), src.clone());
        Ok(src)
    }

    fn scan(&mut self, path: &Path, src: &str) -> &SourceFile {
        self.db.scan_source(&path.to_string_lossy(), src)
    }
}

/// Reads `path` (a `.mz` file or a piece directory, spine-first) and its imports.
pub(super) fn load_target(
    path: &Path,
    costs: &mut CompileCosts,
    db: &mut muz_sema::QueryDb,
) -> Result<LoadedTarget, Vec<Diagnostic>> {
    let mut loader = Loader {
        costs,
        db,
        reads: BTreeMap::new(),
    };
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
        let standalone = loader
            .read_source(path)
            .ok()
            .map(|src| declares_own_piece_or_form(loader.scan(path, &src)))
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
            &mut loader,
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

    // A spine an imported part reads values from supplies the form too when a
    // file also imports it by name, unless a loaded file has its own header.
    if !context.external_spines.is_empty() {
        let has_own_header = loaded_files.iter().any(|file| {
            !context.external_spines.contains(&canonical_or_self(file))
                && declares_own_piece_or_form(loader.scan(file, &sources[file]))
        });
        if !has_own_header {
            for imported in import_map.values() {
                context.external_spines.remove(&canonical_or_self(imported));
            }
        }
    }

    // For a single-file check beside `spine.mz`, scan sibling `.mz` files in
    // the spine directory so sibling tracks, buses, parts, sidechain keys,
    // and automation/check targets resolve as routes. Record names for
    // diagnostics only. Sibling definitions require an explicit import.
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

        for sib in &sibling_paths {
            let Ok(src) = std::fs::read_to_string(sib) else {
                continue;
            };
            loader.costs.source_bytes += src.len() as u64;
            let start = Instant::now();
            let parsed = parse(&sib.to_string_lossy(), &src);
            loader.costs.parse += start.elapsed();
            context.index_sibling(sib, &parsed);
        }
    }

    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }
    Ok(LoadedTarget {
        target_path: path.to_owned(),
        root_dir,
        loaded_files,
        sources,
        import_map,
        context,
    })
}

#[allow(clippy::too_many_arguments)]
fn load_file_recursive(
    loader: &mut Loader<'_>,
    path: &Path,
    root_dir: &Path,
    active_spine_canon: Option<&Path>,
    is_imported: bool,
    visited: &mut BTreeSet<PathBuf>,
    import_stack: &mut Vec<PathBuf>,
    loaded_files: &mut Vec<PathBuf>,
    sources: &mut SourceFiles,
    import_map: &mut BTreeMap<(PathBuf, String), PathBuf>,
    context: &mut LoadContext,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let norm = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(norm.clone()) {
        return;
    }
    let src = match loader.read_source(path) {
        Ok(s) => s,
        Err(e) => {
            diagnostics.push(io_diag(path, format!("failed to read source file: {e}")));
            return;
        }
    };
    // A seed without the import keyword cannot add dependencies. Its
    // syntax is still checked during analysis. Imported modules need a
    // free-variable scan even without a use, for their neighboring spine.
    if !is_imported && !src.contains("use") {
        loaded_files.push(path.to_path_buf());
        sources.insert(path.to_path_buf(), src);
        return;
    }
    let parsed = loader.scan(path, &src);
    let needs_spine_scan = is_imported && !declares_own_piece_or_form(parsed);
    let imports: Vec<_> = parsed
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Use(u) => Some(u.clone()),
            _ => None,
        })
        .collect();
    let importer_dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(root_dir);
    let file = path.to_string_lossy().to_string();

    let mut explicit_imports: BTreeSet<PathBuf> = BTreeSet::new();
    let mut bare_import_exports: BTreeSet<String> = BTreeSet::new();
    import_stack.push(norm.clone());
    for u in &imports {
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
        let resolved_norm = std::fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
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
            loader,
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
            let imp_ast = loader.scan(&resolved, imp_src);
            bare_import_exports.extend(top_level_value_names(imp_ast));
        }
    }

    // When a file is imported via `use` from outside its spine directory (or by
    // a standalone bench file that did not adopt that directory's `spine.mz`),
    // only pull in its neighboring `spine.mz` as a value-only provider if the
    // imported file actually references names exported by that `spine.mz`.
    // Library-only helpers sitting next to a `spine.mz` stay completely
    // decoupled from it (`E0384` avoided).
    if needs_spine_scan {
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
                && let Ok(spine_src) = loader.read_source(&neighbor_spine)
            {
                let spine_ast = loader.scan(&neighbor_spine, &spine_src);
                let spine_exports = top_level_value_names(spine_ast);
                let free = module_unresolved_free_vars(loader.scan(path, &src));
                let needs_neighbor_spine = free
                    .iter()
                    .any(|n| !bare_import_exports.contains(n) && spine_exports.contains(n));
                if needs_neighbor_spine {
                    context.external_spines.insert(neighbor_norm.clone());
                    context
                        .external_spine_for
                        .insert(norm.clone(), neighbor_norm);
                    load_file_recursive(
                        loader,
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
pub(super) fn display_in_root(path: &Path, root_dir: &Path) -> String {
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

pub(super) fn resolve_import_path(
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

impl LoadedTarget {
    pub(super) fn single(file: &str, text: &str) -> Self {
        let path = PathBuf::from(file);
        let root_dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_owned();
        Self {
            root_dir,
            target_path: path.clone(),
            loaded_files: vec![path.clone()],
            sources: BTreeMap::from([(path, text.into())]),
            import_map: BTreeMap::new(),
            context: LoadContext::default(),
        }
    }

    pub(super) fn from_snapshot(source: &SourceSnapshot) -> Self {
        Self {
            root_dir: source.root_dir.clone(),
            target_path: source.target_path.clone(),
            loaded_files: source.loaded_files.clone(),
            sources: source.files.clone(),
            context: source.context.clone(),
            import_map: source.import_map.clone(),
        }
    }

    pub(super) fn snapshot(
        &self,
        membership: LoadReport,
        analyses: &[(PathBuf, &ModuleAnalysis)],
    ) -> SourceSnapshot {
        SourceSnapshot {
            root_dir: self.root_dir.clone(),
            target_path: self.target_path.clone(),
            loaded_files: self.loaded_files.clone(),
            files: self.sources.clone(),
            declarations: analyses
                .iter()
                .map(|(file, module)| (file.clone(), SourceDeclaration::collect(&module.ast)))
                .collect(),
            context: self.context.clone(),
            import_map: self.import_map.clone(),
            membership: std::sync::Arc::new(membership),
        }
    }
}
