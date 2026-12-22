//! Resolve declarations and project scopes before evaluation starts.
use super::*;
use crate::binding::ImportedTiming;
use crate::compiler::loading::{
    declares_own_piece_or_form, has_piece_items, is_library_import, resolve_import_path,
};

pub(super) struct BoundProject<'a> {
    pub analyses: Vec<(PathBuf, &'a ModuleAnalysis)>,
    pub module_keys: Vec<String>,
    pub partial_project: bool,
    pub scopes: Scopes,
    pub scope_warnings: Vec<Diagnostic>,
    pub dep_graph: DepGraph,
    pub parts_read: BTreeSet<String>,
    pub decls: PieceDecls,
    pub patches: BTreeMap<String, CompiledPatch>,
    pub assets: BTreeMap<String, String>,
    pub membership: LoadReport,
}

pub(super) fn analyze<'a>(
    input: &LoadedTarget,
    query_db: &'a mut muz_sema::QueryDb,
    body_memo: &mut BodyMemo,
    costs: &mut CompileCosts,
) -> Result<BoundProject<'a>, Vec<Diagnostic>> {
    let analysis_start = Instant::now();
    let root_dir = input.root_dir.as_path();
    let target_path = input.target_path.as_path();
    let context = &input.context;
    let sources = &input.sources;
    let loaded_files = &input.loaded_files;
    let import_map = &input.import_map;
    let mut diagnostics = Vec::new();
    let mut scope_warnings: Vec<Diagnostic> = Vec::new();
    let mut analyses: Vec<(PathBuf, &ModuleAnalysis)> = Vec::with_capacity(loaded_files.len());
    let mut patches: BTreeMap<String, CompiledPatch> = BTreeMap::new();
    let mut assets: BTreeMap<String, String> = BTreeMap::new();

    let parse_before = query_db.parse_time();
    for path in loaded_files {
        let src = sources.get(path).map(AsRef::as_ref).unwrap_or("");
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
            let is_spine = spine_index == Some(i);
            let in_root = canon.starts_with(&root_canon);
            let is_target_file = !target_path.is_dir() && *canon == target_canon;
            let is_aliased_only = aliased_importers.contains(key) && !bare_importers.contains(key);
            let is_aliased_helper = is_aliased_only
                && !is_spine
                && !is_target_file
                && (!has_piece_items(&analysis.ast) || !in_root);
            let is_project = !is_lib && !is_ext_spine && !is_aliased_helper;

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
            ModuleInput {
                key: key.clone(),
                items: &analysis.ast.items,
                uses: module_uses[i]
                    .iter()
                    .map(|(e, _, _, _)| e.clone())
                    .collect(),
                is_project,
                is_spine,
                implicit_spine,
            }
        })
        .collect();

    // PieceDecls already selected the active clock. Check only defaults it
    // left implicit. An imported part may also bring in its neighboring
    // spine for values. Prefer a direct use of that spine when both exist.
    if (decls.tempo.is_none() || decls.meter.is_none())
        && let Some(i) = module_canons.iter().position(|c| *c == target_canon)
    {
        let mut providers = BTreeMap::new();
        for (edge, is_library, path, span) in &module_uses[i] {
            if *is_library {
                continue;
            }
            let imported = key_index[edge.target.as_str()];
            providers.insert(imported, (path.clone(), *span));
            if let Some(spine) = context.external_spine_for.get(&module_canons[imported])
                && let Some(key) = canonical_to_key.get(spine)
            {
                providers.entry(key_index[key.as_str()]).or_insert_with(|| {
                    (
                        Path::new(path)
                            .with_file_name("spine.mz")
                            .to_string_lossy()
                            .into_owned(),
                        *span,
                    )
                });
            }
        }
        for (index, (provider, span)) in providers {
            if let Some(timing) = ignored_timing(&decls, module_inputs[index].items) {
                scope_warnings.push(
                    BindIssue::IgnoredImportedTiming { provider, timing }
                        .diagnostic(&module_keys[i], span),
                );
            }
        }
    }

    let mut binding_warnings = Vec::new();
    let scopes = Scopes::build(&module_inputs, &mut diagnostics, &mut binding_warnings);
    // Parts read as values anywhere: by other parts, `let`s, checks or routing.
    let mut parts_read: BTreeSet<String> = BTreeSet::new();
    let mut providers = context.providers.clone();
    if spine_index.is_some() {
        for (path, analysis) in &analyses {
            if path.parent() == Some(root_dir) && canonical_or_self(path) != spine_canon {
                membership::index_values(&mut providers, path, &analysis.ast);
            }
        }
    }
    let sibling = &context.sibling_index;
    let mut routing_ids: BTreeSet<&str> = BTreeSet::from(["master"]);
    routing_ids.extend(
        [&sibling.tracks, &sibling.buses, &sibling.parts]
            .into_iter()
            .flatten()
            .map(String::as_str),
    );
    for input in &module_inputs {
        routing_ids.extend(input.items.iter().filter_map(|item| match item {
            Item::Track(t) => Some(t.name.name.as_str()),
            Item::Bus(b) => Some(b.name.name.as_str()),
            Item::Part(p) => Some(p.name.name.as_str()),
            _ => None,
        }));
    }
    for (i, input) in module_inputs.iter().enumerate() {
        // The implicit spine supplies its declarations, but only a use
        // declaration can bind a namespace for qualified access.
        let mut redundant: Vec<_> = module_uses[i]
            .iter()
            .filter(|(edge, _, _, _)| {
                input.implicit_spine.as_ref() == Some(&edge.target)
                    && spine_index.is_some_and(|si| module_keys[si] == edge.target)
            })
            .collect();
        for item in input.items {
            let mut free = FreeVars::default();
            free.item(item);
            redundant.retain(|(edge, _, _, _)| {
                edge.alias
                    .as_ref()
                    .is_none_or(|a| !free.names.contains_key(&a.name))
            });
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
            if input.is_project && !input.is_spine {
                membership::check_imports(input, &free, &scopes, &providers, &mut diagnostics);
            }
            if let Item::Fn(function) = item {
                let is_routing = |name: &str| routing_ids.contains(name);
                scopes.check_unbound(&input.key, function, is_routing, &mut diagnostics);
            }
        }
        for (edge, _, raw_path, span) in redundant {
            scope_warnings.push(
                BindIssue::RedundantSpineImport {
                    import: raw_path.clone(),
                    alias: edge.alias.as_ref().map(|a| a.name.clone()),
                }
                .diagnostic(&input.key, *span),
            );
        }
    }
    scope_warnings.extend(binding_warnings);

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
            if !has_piece_items(&analyses[i].1.ast) && !all_imported.contains(key.as_str()) {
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
    let membership = membership::report(target_path, &module_inputs, &library, context);
    Ok(BoundProject {
        analyses,
        module_keys,
        partial_project,
        scopes,
        scope_warnings,
        dep_graph,
        parts_read,
        decls,
        patches,
        assets,
        membership,
    })
}

/// Compare declarations without evaluating a foreign curve or assuming its
/// section names apply to the target. A flat ramp is still a fixed tempo.
fn ignored_timing(decls: &PieceDecls, items: &[Item]) -> Option<ImportedTiming> {
    fn fixed(spec: &TempoSpec) -> Option<f64> {
        match spec {
            TempoSpec::Constant(bpm) => Some(*bpm),
            TempoSpec::Ramp {
                start_bpm, end_bpm, ..
            } if start_bpm == end_bpm => Some(*start_bpm),
            _ => None,
        }
    }

    let mut tempo = None;
    let mut meter = None;
    for item in items {
        match item {
            Item::Tempo(t) if decls.tempo.is_none() => {
                let bpm = fixed(&t.default)
                    .filter(|b| t.overrides.iter().all(|o| fixed(&o.tempo) == Some(*b)));
                if bpm != Some(DEFAULT_BPM) {
                    tempo = Some(bpm);
                }
            }
            Item::Meter(m) if decls.meter.is_none() => {
                let signature = m
                    .overrides
                    .iter()
                    .all(|o| o.meter == m.default)
                    .then_some(m.default);
                if signature != Some(DEFAULT_METER) {
                    meter = Some(signature);
                }
            }
            _ => {}
        }
    }
    match (tempo, meter) {
        (Some(t), Some(m)) => Some(ImportedTiming::Both(t, m)),
        (Some(t), None) => Some(ImportedTiming::Tempo(t)),
        (None, Some(m)) => Some(ImportedTiming::Meter(m)),
        (None, None) => None,
    }
}
