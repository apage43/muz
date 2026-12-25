//! Validate routes, attach declarative gates and publish the immutable products.
use super::*;

pub(super) fn publish(
    input: &LoadedTarget,
    project: BoundProject<'_>,
    result: Evaluated,
    costs: &mut CompileCosts,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let routing_start = Instant::now();
    let root_dir = input.root_dir.as_path();
    let sources = &input.sources;
    let context = &input.context;
    let BoundProject {
        analyses,
        partial_project,
        scopes,
        dep_graph,
        parts_read,
        decls,
        patches,
        assets,
        membership,
        ..
    } = project;
    let Evaluated {
        spine,
        lowered,
        mut eval,
        failed_lets,
        check_assertions,
        mut diagnostics,
    } = result;
    let held_by = Holds {
        scopes: &scopes,
        dep_graph: &dep_graph,
    };
    let mut check_errors = Vec::new();
    let blocked =
        |mod_key: &str, item: Item, failed: &BTreeSet<NodeKey>, missing: &BTreeSet<String>| {
            held_by.blocked(mod_key, item, failed, missing)
        };
    let PieceDecls {
        piece_name,
        parts: part_decls,
        tracks: mut track_decls,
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
        mut part_section_voice_modes,
        part_order,
        missing_parts,
        inline_sources,
        ..
    } = lowered;

    // A track that plays a pattern written in place plays the part made of it.
    let mut inline_origins = Vec::new();
    for (mod_key, tr) in &mut track_decls {
        if inline_sources.contains(&(mod_key.clone(), tr.name.name.clone())) {
            let source = std::mem::replace(&mut tr.device, tr.inserts.remove(0));
            let part = Ident {
                name: inline_part_id(&tr.name.name),
                span: source.span,
            };
            let site = SourceLocation {
                file: mod_key.clone(),
                span: source.span,
            };
            inline_origins.push((part.name.clone(), PartOrigin::Declared(vec![site])));
            tr.part = Some(part);
        }
    }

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
    let mut declarations = BTreeMap::<String, Vec<SourceLocation>>::new();
    for (file, part) in &part_decls {
        declarations
            .entry(part.name.name.clone())
            .or_default()
            .push(SourceLocation {
                file: file.clone(),
                span: part.span,
            });
    }
    let mut origins: BTreeMap<_, _> = declarations
        .into_iter()
        .map(|(name, spans)| (name, PartOrigin::Declared(spans)))
        .chain(inline_origins)
        .collect();
    for kit in kit_parts {
        let id = kit.part.part_id.clone();
        origins.insert(id.clone(), kit.origin);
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
            eval.eval_in_module(mod_key, expr, &Scope::new())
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

    let device_origins = std::sync::Arc::new(crate::lens::origins::collect(
        analyses
            .iter()
            .map(|(path, analysis)| (path, &analysis.ast)),
        sources,
        &topology,
        eval.current_bpm(),
    ));
    let parts = parts
        .into_iter()
        .map(|(id, score)| {
            let part = CompiledPart {
                score,
                performance: part_performance.remove(&id).unwrap_or_default(),
                voice_mode: part_voice_modes.remove(&id).expect("lowered voice"),
                section_voices: part_section_voice_modes.remove(&id).unwrap_or_default(),
                origin: origins.remove(&id).expect("lowered part origin"),
            };
            (id, std::sync::Arc::new(part))
        })
        .collect();
    costs.routing += routing_start.elapsed();
    Ok(CompiledWorkspace {
        source: std::sync::Arc::new(input.snapshot(membership, &analyses)),
        device_origins,
        topology: topology.into(),
        parts,
        device_vocal_opts,
        check_assertions,
        warnings: std::mem::take(&mut eval.warnings),
        patches,
        assets,
    })
}
