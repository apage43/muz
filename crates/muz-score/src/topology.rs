//! The `SessionTopology` of a piece: its tracks, buses, device chains, pan,
//! sends, automation and mutes, built from the routing declarations once
//! every part is lowered. A kit track whose pads need their own chains splits
//! its part into one synthetic part per pad, returned beside the topology.

use crate::binding::BindIssue;
use crate::compiler::{SiblingIndex, VocalSynthOptions, bar_window};
use crate::eval::{
    CurveInterp, DeviceVal, DimHint, Evaluator, KitPadSourceVal, KitPadVal, Scope, Value,
    resolve_param_idx,
};
use crate::perf_meta::PartPerformanceData;
use crate::{PartScore, PitchSpec, ScoreEvent, ToneAtom};
use muz_sema::builtin_device_specs;
use muz_syntax::*;
use muz_types::DiagCode;
use muz_types::devices::param::fx_gain;
use muz_types::{
    AudioEdge, AutomationSegment, Bar, BusBinding, ByteSpan, CANONICAL_PPQ, DefId, DeviceCategory,
    DeviceInstanceSpec, DeviceSpec, Diagnostic, DiagnosticSeverity, FormSpine,
    GateDecl as TypeGateDecl, NodeId, PICKUP_SECTION_ID, ParamIdx, ScoreTick, SectionSpine,
    SendRoute, SessionTopology, TickSpan, TrackBinding, VoiceMode,
};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
// ============================================================================
// SessionTopology Builder (Tracks, Buses, Chains, Pan, Sends, Automations, Checks)
// ============================================================================

/// A part made by splitting a kit track's part by pad: `<track>.<pad>`.
pub(crate) struct KitPadPart {
    pub origin: crate::PartOrigin,
    pub part: PartScore,
    pub performance: Option<PartPerformanceData>,
    pub voice_mode: VoiceMode,
}

/// What [`build_session_topology`] builds.
pub(crate) struct BuiltTopology {
    pub topology: SessionTopology,
    /// The parts of kit tracks split by pad, to add to the piece's parts.
    pub kit_parts: Vec<KitPadPart>,
    /// The vocal synthesis options of each `vocal.synth(...)` device.
    pub device_vocal_opts: BTreeMap<NodeId, VocalSynthOptions>,
}

/// The routing declarations that build a topology.
pub(crate) struct RoutingDecls<'a> {
    pub tracks: &'a [(String, TrackDecl)],
    pub buses: &'a [(String, BusDecl)],
    pub automations: &'a [(String, AutomateDecl)],
    pub mutes: &'a [(String, MuteDecl)],
}

/// Builds the topology of the piece from its routing declarations and its
/// lowered parts.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_session_topology(
    piece_name: String,
    spine: FormSpine,
    routing: RoutingDecls<'_>,
    gates: Vec<TypeGateDecl>,
    parts: &BTreeMap<String, PartScore>,
    part_performance: &BTreeMap<String, PartPerformanceData>,
    part_voice_modes: &BTreeMap<String, VoiceMode>,
    sibling_index: &SiblingIndex,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> BuiltTopology {
    let RoutingDecls {
        tracks: track_decls,
        buses: bus_decls,
        automations: automate_decls,
        mutes: mute_decls,
    } = routing;
    let mut device_vocal_opts: BTreeMap<NodeId, VocalSynthOptions> = BTreeMap::new();
    let mut kit_parts: Vec<KitPadPart> = Vec::new();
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
    // 1. Every bus an output or a track, bus or per-pad kit `sends:` names gets a node.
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

    // A track or bus output, and every send, names `master`, a declared bus, or (in
    // single-file checks beside `spine.mz`) a bus declared in a sibling file.
    let declared_buses: BTreeSet<&str> = bus_decls
        .iter()
        .map(|(_, b)| b.name.name.as_str())
        .chain(sibling_index.buses.iter().map(String::as_str))
        .chain(["master"])
        .collect();
    let outputs = track_decls.iter().map(|(mk, t)| (mk, &t.output_bus)).chain(
        bus_decls
            .iter()
            .filter_map(|(mk, b)| b.output_bus.as_ref().map(|o| (mk, o))),
    );
    let require_bus = |name: &str, mk: &str, span, diagnostics: &mut Vec<Diagnostic>| {
        if !declared_buses.contains(name) {
            let kind = crate::eval::EvalErrorKind::UndefinedName {
                name: name.to_owned(),
                candidates: crate::eval::nearest_names(name, declared_buses.iter().copied()),
            };
            diagnostics.push(automation_diagnostic(kind, mk, span));
        }
    };
    for (mk, out) in outputs {
        require_bus(&out.name, mk, out.span, diagnostics);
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
            let span = b.sends.as_ref().map_or(b.name.span, |e| e.span);
            require_bus(&sr.bus_id, mk, span, diagnostics);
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
                    require_bus(&sr.bus_id, mk, t.device.span, diagnostics);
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
            let span = t.sends.as_ref().map_or(t.name.span, |e| e.span);
            require_bus(&sr.bus_id, mk, span, diagnostics);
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
                kit_parts.extend(split_kit_part_by_pads(
                    &tr.name.name,
                    &source_part,
                    part_performance.get(pid),
                    &pads,
                ));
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

    // `master`, and the buses assumed to be declared in a sibling file.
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
        } else if sibling_index.has_route(&src_name) {
            // In single-file checks beside `spine.mz`, a sidechain targeting a
            // track, kit pad, or bus declared in a sibling file resolves
            // without forcing an explicit sibling import.
            continue;
        } else {
            let available_tracks: Vec<&str> = track_out_nodes.keys().map(String::as_str).collect();
            let available_buses: Vec<&str> = bus_out_nodes.keys().map(String::as_str).collect();
            diagnostics.push(Diagnostic {
                code: DiagCode::E0307,
                severity: DiagnosticSeverity::Error,
                file: sc_file,
                span: sc_span,
                message: format!(
                    "unknown sidechain target `{src_name}` (no track or bus with that name); available tracks: [{}]; available buses: [{}]",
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
                code: DiagCode::E0305,
                severity: DiagnosticSeverity::Error,
                file: mk.clone(),
                span: auto.span,
                message: format!(
                    "automation target `{}` must include a device or track and a parameter name",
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
        let auto_target_span = match (auto.target_path.first(), auto.target_path.last()) {
            (Some(a), Some(b)) => ByteSpan {
                start: a.span.start,
                end: b.span.end,
            },
            _ => auto.span,
        };
        let track_fader_target = if full_path.len() == 2
            && track_names.contains(full_path[0])
            && matches!(param_name, "gain" | "gain_db" | "level" | "pan")
        {
            if param_name == "gain"
                && devices
                    .iter()
                    .any(|d| d.path == format!("{}.gain", full_path[0]))
            {
                let warn = BindIssue::AmbiguousTrackGainTarget {
                    target: full_path[0].to_owned(),
                    kind: "track",
                }
                .diagnostic(mk, auto_target_span);
                if !eval.warnings.contains(&warn) {
                    eval.warnings.push(warn);
                }
            }
            let fader = track_out_nodes.get(full_path[0]);
            devices.iter().find(|d| Some(&d.node_id) == fader)
        } else if full_path.len() == 3
            && pad_keys.contains(&node_prefix)
            && matches!(param_name, "gain" | "gain_db" | "level" | "pan")
        {
            if param_name == "gain"
                && devices
                    .iter()
                    .any(|d| d.path == format!("{node_prefix}.gain"))
            {
                let warn = BindIssue::AmbiguousTrackGainTarget {
                    target: node_prefix.clone(),
                    kind: "track pad",
                }
                .diagnostic(mk, auto_target_span);
                if !eval.warnings.contains(&warn) {
                    eval.warnings.push(warn);
                }
            }
            let fader = track_out_nodes.get(&node_prefix);
            devices.iter().find(|d| Some(&d.node_id) == fader)
        } else {
            if full_path.len() == 2
                && bus_names_seen.contains(full_path[0])
                && param_name == "gain"
                && devices
                    .iter()
                    .any(|d| d.path == format!("{}.gain", full_path[0]))
            {
                let warn = BindIssue::AmbiguousTrackGainTarget {
                    target: full_path[0].to_owned(),
                    kind: "bus",
                }
                .diagnostic(mk, auto_target_span);
                if !eval.warnings.contains(&warn) {
                    eval.warnings.push(warn);
                }
            }
            None
        };
        // The devices that carry the written name: an insert, and the track's
        // instrument (`<track>.<patch_or_instrument_short_name>.<param>`).
        let instrument = track_inst_aliases.get(&node_prefix);
        let named: Vec<&DeviceInstanceSpec> = devices
            .iter()
            .filter(|d| d.path == node_prefix || Some(&d.node_id) == instrument)
            .collect();
        if track_fader_target.is_none() && named.len() > 1 {
            let types: Vec<String> = named
                .iter()
                .map(|d| format!("`{}`", d.spec.type_id))
                .collect();
            diagnostics.push(Diagnostic {
                code: DiagCode::E0305,
                severity: DiagnosticSeverity::Error,
                file: mk.clone(),
                span: auto_target_span,
                message: format!(
                    "ambiguous automation target `{}`: {} devices are named `{node_prefix}` ({}); give each a unique `.id(...)`",
                    full_path.join("."),
                    named.len(),
                    types.join(", ")
                ),
            });
            continue;
        }
        let matched_dev = track_fader_target
            .or_else(|| named.first().copied())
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
        // `<track>.<name>.<param>` or `<track>.<rack>.<name>.<param>`: a
        // device inside an `fx.rack`, automated through the rack's flattened
        // parameter index.
        let mut rack_route: Option<(NodeId, &muz_types::RackSpec, usize, usize)> = None;
        let mut rack_ambiguous: Vec<String> = Vec::new();
        let matched_dev = match matched_dev {
            Some(dev) => Some(dev),
            None if !is_send_shorthand && !is_pad_send_shorthand => {
                let found = rack_inner_devices(&devices, &full_path[..full_path.len() - 1]);
                match found.as_slice() {
                    [] => None,
                    [(rack, spec, b, d, inner)] => {
                        rack_route = Some((rack.node_id, *spec, *b, *d));
                        Some(*inner)
                    }
                    many => {
                        rack_ambiguous = many
                            .iter()
                            .map(|(rack, _, b, d, _)| {
                                format!("`{}` branch {b} device {d}", rack.path)
                            })
                            .collect();
                        None
                    }
                }
            }
            None => None,
        };
        let Some(dev) = matched_dev else {
            if rack_ambiguous.is_empty() && sibling_index.has_route(full_path[0]) {
                // Single-file check beside `spine.mz`: validate the window,
                // ambiguous `.gain` shorthand, and RHS expression against a
                // track or bus declared in a sibling file.
                if full_path.len() == 2 && param_name == "gain" {
                    let kind = if sibling_index.track_has_gain_insert.contains(full_path[0]) {
                        Some("track")
                    } else if sibling_index.bus_has_gain_insert.contains(full_path[0]) {
                        Some("bus")
                    } else {
                        None
                    };
                    if let Some(kind) = kind {
                        let warn = BindIssue::AmbiguousTrackGainTarget {
                            target: full_path[0].to_owned(),
                            kind,
                        }
                        .diagnostic(mk, auto_target_span);
                        if !eval.warnings.contains(&warn) {
                            eval.warnings.push(warn);
                        }
                    }
                }
                if let Err(kind) = automation_windows(&spine, auto) {
                    let span = auto
                        .bars
                        .as_ref()
                        .filter(|_| {
                            matches!(kind, crate::eval::EvalErrorKind::AutomationBars { .. })
                        })
                        .map(|b| b.span)
                        .or(auto.section.as_ref().map(|s| s.span))
                        .unwrap_or(auto.span);
                    diagnostics.push(automation_diagnostic(kind, mk, span));
                    continue;
                }
                match &auto.body {
                    AutomateBody::Ramp { from, to, .. } => {
                        for expr in [from, to] {
                            match eval.eval_in_module(mk, expr, &Scope::new()) {
                                Ok(Value::Num { value, .. }) if value.is_finite() => {}
                                Ok(Value::Num { .. }) => {
                                    diagnostics.push(automation_diagnostic(
                                        crate::eval::EvalErrorKind::AutomationEndpoint {
                                            found: "a non-finite number",
                                        },
                                        mk,
                                        expr.span,
                                    ));
                                }
                                Ok(Value::Str(_) | Value::Bool(_)) => {}
                                Ok(other) => {
                                    diagnostics.push(automation_diagnostic(
                                        crate::eval::EvalErrorKind::AutomationEndpoint {
                                            found: other.type_name(),
                                        },
                                        mk,
                                        expr.span,
                                    ));
                                }
                                Err(msg) => {
                                    diagnostics.push(eval.error_diagnostic(
                                        DiagCode::E0302,
                                        mk,
                                        expr.span,
                                        msg,
                                    ));
                                }
                            }
                        }
                    }
                    AutomateBody::Curve(curve_expr) => {
                        match eval.eval_in_module(mk, curve_expr, &Scope::new()) {
                            Ok(Value::Curve(c)) if !c.points.is_empty() => {
                                if c.points.windows(2).any(|w| w[1].0 < w[0].0) {
                                    diagnostics.push(automation_diagnostic(
                                        crate::eval::EvalErrorKind::AutomationOutOfOrder,
                                        mk,
                                        curve_expr.span,
                                    ));
                                } else if !matches!(c.x_dim, DimHint::Ticks | DimHint::None) {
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
                                }
                            }
                            Ok(Value::Curve(_)) => {
                                diagnostics.push(automation_diagnostic(
                                    crate::eval::EvalErrorKind::AutomationEmptyCurve,
                                    mk,
                                    curve_expr.span,
                                ));
                            }
                            Ok(other) => {
                                diagnostics.push(automation_diagnostic(
                                    crate::eval::EvalErrorKind::AutomationNotCurve {
                                        found: other.type_name(),
                                    },
                                    mk,
                                    curve_expr.span,
                                ));
                            }
                            Err(msg) => {
                                diagnostics.push(eval.error_diagnostic(
                                    DiagCode::E0302,
                                    mk,
                                    curve_expr.span,
                                    msg,
                                ));
                            }
                        }
                    }
                }
                continue;
            }
            let scope_prefix = format!("{}.", full_path[0]);
            if !rack_ambiguous.is_empty() {
                diagnostics.push(Diagnostic {
                    code: DiagCode::E0305,
                    severity: DiagnosticSeverity::Error,
                    file: mk.clone(),
                    span: auto.span,
                    message: format!(
                        "ambiguous automation target `{}`: multiple rack devices named `{}` at {}; give each a unique `.id(...)`",
                        full_path.join("."),
                        full_path[full_path.len() - 2],
                        rack_ambiguous.join(", ")
                    ),
                });
                continue;
            }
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
            // Devices inside racks are targets by name: list them.
            let inner: Vec<String> = devices
                .iter()
                .filter(|d| d.path.starts_with(&scope_prefix))
                .filter_map(|d| d.extra.as_ref()?.rack.as_ref())
                .flat_map(|rack| rack.branches.iter().flat_map(|b| &b.devices))
                .map(|d| format!("{}.{}", full_path[0], d.path))
                .collect();
            if !inner.is_empty() {
                hint.push_str(&format!(
                    "; devices inside racks under `{}`: {}",
                    full_path[0],
                    inner.join(", ")
                ));
            }
            diagnostics.push(Diagnostic {
                code: DiagCode::E0305,
                severity: DiagnosticSeverity::Error,
                file: mk.clone(),
                span: auto.span,
                message: format!(
                    "unknown automation target `{}` (no device `{}`){hint}",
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
                code: DiagCode::E0306,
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
                    muz_sema::automated_compile_time_param_error(mk, span, patch, &fixed.id)
                }
                None => fixed_param_automation(mk, auto, &fixed.id, &dev.path),
            };
            diagnostics.push(diagnostic);
            continue;
        }
        // `param` indexes `dev.spec`; the automation addresses `target_param`
        // of `target_node`, the rack's flattened index for a rack device.
        let param = pidx;
        let (target_node, target_param) = match rack_route {
            None => (dev.node_id, pidx),
            Some((rack_node, rack, b, d)) => match rack.inner_param(b, d, pidx) {
                Some(flat) => (rack_node, flat),
                None => {
                    diagnostics.push(Diagnostic {
                        code: DiagCode::E0305,
                        severity: DiagnosticSeverity::Error,
                        file: mk.clone(),
                        span: auto.span,
                        message: format!(
                            "automation target `{}` exceeds the maximum number of parameters a rack can address",
                            full_path.join(".")
                        ),
                    });
                    continue;
                }
            },
        };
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

        match &auto.body {
            AutomateBody::Ramp { from, to, shape } => {
                // An endpoint that fails to evaluate, or is not a number, is an
                // error: a ramp never falls back to a default level.
                let mut eval_endpoint = |expr: &Expr, eval: &mut Evaluator| -> Option<f32> {
                    let kind = match eval.eval_in_module(mk, expr, &Scope::new()) {
                        // Read in the parameter's unit, like a device argument.
                        Ok(v @ (Value::Num { .. } | Value::Str(_) | Value::Bool(_))) => {
                            match eval.automation_value(&dev.spec, param, param_name, alias, &v) {
                                Ok(x) if x.is_finite() => return Some(x),
                                Ok(_) => crate::eval::EvalErrorKind::AutomationEndpoint {
                                    found: "a non-finite number",
                                },
                                Err(msg) => {
                                    diagnostics.push(eval.error_diagnostic(
                                        DiagCode::E0302,
                                        mk,
                                        expr.span,
                                        msg,
                                    ));
                                    return None;
                                }
                            }
                        }
                        Ok(other) => crate::eval::EvalErrorKind::AutomationEndpoint {
                            found: other.type_name(),
                        },
                        Err(msg) => {
                            diagnostics.push(eval.error_diagnostic(
                                DiagCode::E0302,
                                mk,
                                expr.span,
                                msg,
                            ));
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
                // `linear` and `smooth` ramp across the span; `step` holds and jumps at its end;
                // `smooth_step` holds and transitions with a short click-free micro-ramp.
                let ramps = !matches!(*shape, RampShape::Step | RampShape::SmoothStep);
                for &span in &windows {
                    automations.push(AutomationSegment {
                        target_node,
                        node_path: full_path.join("."),
                        param: target_param,
                        span,
                        from_value,
                        to_value,
                        smooth: matches!(*shape, RampShape::Smooth | RampShape::SmoothStep),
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
                let c = match eval.eval_in_module(mk, curve_expr, &Scope::new()) {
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
                        diagnostics.push(eval.error_diagnostic(
                            DiagCode::E0302,
                            mk,
                            curve_expr.span,
                            msg,
                        ));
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
                let ramp = !matches!(c.interp, CurveInterp::Step | CurveInterp::SmoothStep);
                let is_smooth = matches!(c.interp, CurveInterp::Smooth | CurveInterp::SmoothStep);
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
                    let value = {
                        let v = Value::quantity(y, c.y_dim);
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
                                DiagCode::E0302,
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
                        param: target_param,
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
            let win_val = match eval.eval_in_module(mk, &md.window, &Scope::new()) {
                Ok(v) => v,
                Err(msg) => {
                    diagnostics.push(Diagnostic {
                        code: DiagCode::E0308,
                        severity: DiagnosticSeverity::Error,
                        file: mk.clone(),
                        span: md.window.span,
                        message: format!("cannot evaluate `mute` window: {msg}"),
                    });
                    continue;
                }
            };
            let parsed_windows = match parse_mute_windows(&win_val) {
                Ok(ws) => ws,
                Err(msg) => {
                    diagnostics.push(Diagnostic {
                        code: DiagCode::E0308,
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
                    if sibling_index.has_route(&target_name) {
                        continue;
                    }
                    let available_tracks: Vec<&str> =
                        track_out_nodes.keys().map(String::as_str).collect();
                    let available_buses: Vec<&str> =
                        bus_out_nodes.keys().map(String::as_str).collect();
                    diagnostics.push(Diagnostic {
                        code: DiagCode::E0308,
                        severity: DiagnosticSeverity::Error,
                        file: mk.clone(),
                        span: md.span,
                        message: format!(
                            "unknown `mute` target `{target_name}` (no track or bus with that name); available tracks: [{}]; available buses: [{}]",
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
                param_values: gain_spec
                    .params
                    .iter()
                    .map(|p| (p.index, p.default_value))
                    .collect(),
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

            for (silent, index) in [(false, fx_gain::GAIN_DB), (true, fx_gain::GAIN_LINEAR)] {
                let waypoints = build_mute_waypoints(&merged, silent);
                let (Some(first), Some(last)) = (waypoints.first(), waypoints.last()) else {
                    continue;
                };
                let param = &gain_spec.params[index];
                automations.push(AutomationSegment {
                    target_node: mute_nid,
                    node_path: format!("{target_name}.mute.{}", param.id),
                    param: param.index,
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

    BuiltTopology {
        topology: SessionTopology {
            piece_name,
            spine,
            devices,
            edges,
            tracks,
            buses,
            automations,
            gates,
        },
        kit_parts,
        device_vocal_opts,
    }
}

#[derive(Clone, Copy, Debug)]
struct MuteWindow {
    start_ticks: i64,
    end_ticks: i64,
    ramp_ticks: i64,
    floor_db: f32,
    silent: bool,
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

/// Devices inside the `fx.rack` inserts that `prefix` names, with the rack,
/// its spec and the device's branch and position: `[scope, name]` searches
/// every rack of a track or bus, `[scope, rack, name]` the one rack.
#[allow(clippy::type_complexity)]
fn rack_inner_devices<'a>(
    devices: &'a [DeviceInstanceSpec],
    prefix: &[&str],
) -> Vec<(
    &'a DeviceInstanceSpec,
    &'a muz_types::RackSpec,
    usize,
    usize,
    &'a DeviceInstanceSpec,
)> {
    let (scope, rack_name, name) = match prefix {
        [scope, name] => (*scope, None, *name),
        [scope, rack, name] => (*scope, Some(*rack), *name),
        _ => return Vec::new(),
    };
    let scope_prefix = format!("{scope}.");
    let mut found = Vec::new();
    for rack in devices {
        let in_scope = match rack_name {
            Some(r) => rack.path.strip_prefix(&scope_prefix) == Some(r),
            None => rack.path.starts_with(&scope_prefix),
        };
        let Some(spec) = rack.extra.as_ref().and_then(|e| e.rack.as_ref()) else {
            continue;
        };
        if !in_scope {
            continue;
        }
        for (b, branch) in spec.branches.iter().enumerate() {
            for (d, inner) in branch.devices.iter().enumerate() {
                if inner.path == name {
                    found.push((rack, spec, b, d, inner));
                }
            }
        }
    }
    found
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
        code: DiagCode::E0244,
        severity: DiagnosticSeverity::Error,
        file: file.to_owned(),
        span,
        message: format!(
            "`{param}` on `{device}` is fixed when the device is built and cannot be automated; set it where the device is declared"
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
        code: kind.code().unwrap_or(DiagCode::E0302).to_owned(),
        severity: DiagnosticSeverity::Error,
        file: file.to_owned(),
        span,
        message: kind.message(),
    }
}

fn parse_one_mute_window(val: &Value) -> Result<MuteWindow, String> {
    let default_ramp = (0.08 * CANONICAL_PPQ as f64).round() as i64;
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
            let floor_db =
                Value::window_floor_db(r.get("floor_db").or_else(|| r.get("floor")))? as f32;
            let silent = match r.get("silent") {
                Some(Value::Bool(silent)) => *silent,
                None | Some(Value::Null) => false,
                _ => return Err("mute window `silent` must be a boolean".into()),
            };
            Ok(MuteWindow {
                start_ticks: start.max(0),
                end_ticks: end.max(start.max(0)),
                ramp_ticks: ramp,
                floor_db,
                silent,
            })
        }
        Value::List(xs) if xs.len() == 2 => {
            let start = xs[0]
                .as_ticks()
                .ok_or_else(|| "`mute` window start must be a beat position".to_owned())?;
            let end = xs[1]
                .as_ticks()
                .ok_or_else(|| "`mute` window end must be a beat position".to_owned())?;
            Ok(MuteWindow {
                start_ticks: start.max(0),
                end_ticks: end.max(start.max(0)),
                ramp_ticks: default_ramp,
                floor_db: Value::DEFAULT_MUTE_FLOOR_DB as f32,
                silent: false,
            })
        }
        other => Err(format!(
            "`mute ... during ...` expects `(start, end)`, `window(start, end, ...)`, or a list of windows, found `{other:?}`"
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
            "`mute ... during ...` expects `(start, end)`, `window(start, end, ...)`, or a list of windows, found `{other:?}`"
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
            last.silent |= w.silent;
            last.ramp_ticks = last.ramp_ticks.min(w.ramp_ticks);
        } else {
            merged.push(w);
        }
    }
    merged
}

fn build_mute_waypoints(windows: &[MuteWindow], silent: bool) -> Vec<(ScoreTick, f32, bool)> {
    let mut pts = Vec::new();
    let unity = if silent { 1.0 } else { 0.0 };
    for w in windows.iter().filter(|w| w.silent == silent) {
        // Each flag describes the segment *leaving* the point. Hold unity
        // between windows, including before a cut with no ramp.
        if pts.is_empty() && w.start_ticks > 0 {
            pts.push((ScoreTick::ZERO, unity, false));
        }
        let floor = if silent { 0.0 } else { w.floor_db };
        let r = w.ramp_ticks.min((w.end_ticks - w.start_ticks) / 2);
        if r > 0 {
            pts.push((ScoreTick(w.start_ticks), unity, true));
            if w.start_ticks + r < w.end_ticks - r {
                pts.push((ScoreTick(w.start_ticks + r), floor, false));
            }
            pts.push((ScoreTick(w.end_ticks - r), floor, true));
        } else {
            pts.push((ScoreTick(w.start_ticks), floor, false));
        }
        pts.push((ScoreTick(w.end_ticks), unity, false));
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
) -> Vec<KitPadPart> {
    struct PadNoteItem {
        pad_idx: usize,
        choke_group: Option<u8>,
        voicing_id: DefId,
        at: ScoreTick,
        dur: ScoreTick,
        gate: f32,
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
            gate,
            ..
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
            gate: it.gate,
        });
    }

    let mut out = Vec::with_capacity(pads.len());
    for (idx, pad) in pads.iter().enumerate() {
        let pad_part_id = format!("{track_name}.{}", pad.name);
        let mut evs = std::mem::take(&mut per_pad_events[idx]);
        evs.sort_by_key(|ev| match ev {
            ScoreEvent::Voicing { at, .. } => *at,
        });
        let performance = source_perf.map(|perf| {
            let def_ids = &per_pad_def_ids[idx];
            let tone_meta = perf
                .tone_meta
                .iter()
                .filter(|(k, _)| def_ids.contains(k))
                .map(|(k, v)| (*k, v.clone()))
                .collect();
            PartPerformanceData {
                modifiers: perf.modifiers.clone(),
                scopes: perf.scopes.clone(),
                tone_meta,
                gestures: perf.gestures.clone(),
                sources: perf.sources.clone(),
                tone_sources: perf
                    .tone_sources
                    .iter()
                    .filter(|(id, _)| def_ids.contains(id))
                    .map(|(id, source)| (*id, source.clone()))
                    .collect(),
                tone_pitch_sources: perf
                    .tone_pitch_sources
                    .iter()
                    .filter(|(id, _)| def_ids.contains(id))
                    .map(|(id, source)| (*id, source.clone()))
                    .collect(),
                tone_calls: perf
                    .tone_calls
                    .iter()
                    .filter(|(id, _)| def_ids.contains(id))
                    .map(|(id, source)| (*id, source.clone()))
                    .collect(),
            }
        });
        out.push(KitPadPart {
            origin: crate::PartOrigin::KitPad {
                source_part: source_part.part_id.clone(),
                track: track_name.to_owned(),
                pad: pad.name.clone(),
            },
            part: PartScore {
                part_id: pad_part_id,
                events: evs,
                syllables: Vec::new(),
            },
            performance,
            voice_mode: VoiceMode::Poly,
        });
    }
    out
}

fn eval_track_device(
    mod_key: &str,
    expr: &Expr,
    eval: &mut Evaluator,
    diagnostics: &mut Vec<Diagnostic>,
) -> (DeviceVal, Option<VocalSynthOptions>) {
    let mut dev = eval_device_value(mod_key, expr, eval, diagnostics);
    if let Err(msg) = eval.check_device_role(&dev, crate::eval::DeviceRole::Instrument) {
        diagnostics.push(eval.error_diagnostic(DiagCode::E0351, mod_key, expr.span, msg));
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
    match eval.eval_in_module(mod_key, expr, &Scope::new()) {
        Ok(Value::Device(d)) => Rc::unwrap_or_clone(d),
        Ok(Value::PatchRef { name, compiled, .. }) => {
            DeviceVal::from_compiled_patch(name, Rc::unwrap_or_clone(compiled))
        }
        failed => {
            diagnostics.push(match failed {
                Err(msg) => eval.error_diagnostic(DiagCode::E0302, mod_key, expr.span, msg),
                Ok(other) => BindIssue::NotADevice {
                    expected: "an instrument",
                    found: crate::binding::value_kind(&other),
                }
                .diagnostic(mod_key, expr.span),
            });
            // Stands in so the rest of the routing is still checked.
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
    match eval.eval_in_module(mod_key, expr, &Scope::new()) {
        Ok(v) => Some(v),
        Err(msg) => {
            diagnostics.push(eval.error_diagnostic(DiagCode::E0302, mod_key, expr.span, msg));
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
    let (code, message) = match eval.eval_in_module(mod_key, expr, &Scope::new()) {
        Ok(Value::Num {
            value,
            dim: DimHint::Db | DimHint::None,
            ..
        }) if (value as f32).is_finite() => return value as f32,
        Ok(_) => (
            DiagCode::E0309,
            "fader after `@` must be a finite level in dB".to_owned(),
        ),
        Err(msg) => {
            diagnostics.push(eval.error_diagnostic(DiagCode::E0302, mod_key, expr.span, msg));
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
        .eval_in_module(mod_key, expr, &Scope::new())
        .and_then(|v| eval.pan_value(owner, "pan", &v));
    match pan {
        Ok(pan) => pan,
        Err(msg) => {
            diagnostics.push(eval.error_diagnostic(DiagCode::E0302, mod_key, expr.span, msg));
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
    match eval.eval_in_module(mod_key, expr, &Scope::new()) {
        Ok(v) => {
            if let Err(found) = collect_fx_values(v, &mut out) {
                let issue = BindIssue::NotADevice {
                    expected: "an effect",
                    found,
                };
                diagnostics.push(issue.diagnostic(mod_key, expr.span));
            }
            for dev in &out {
                if let Err(msg) = eval.check_device_role(dev, crate::eval::DeviceRole::Effect) {
                    diagnostics.push(eval.error_diagnostic(
                        DiagCode::E0351,
                        mod_key,
                        expr.span,
                        msg,
                    ));
                }
            }
        }
        Err(msg) => {
            diagnostics.push(eval.error_diagnostic(DiagCode::E0302, mod_key, expr.span, msg));
        }
    }
    out
}

/// Collects the devices of an insert stage: a device, a list of them, or
/// `null` for none. `Err` names a value that is no device.
fn collect_fx_values(val: Value, out: &mut Vec<DeviceVal>) -> Result<(), &'static str> {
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
                collect_fx_values(x.clone(), out)?;
            }
        }
        Value::Null => {}
        other => return Err(crate::binding::value_kind(&other)),
    }
    Ok(())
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
                if let Value::Record(r) = x
                    && let Some(bus_id) = r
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
        _ => {}
    }
    out
}
