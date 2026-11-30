//! Spine-first workspace loader and Layer `S` (`FormSpine`, `PartScore`, `SessionTopology`) compiler.

use crate::lyrics::align_lyrics_to_events;
use crate::{PartScore, PitchSpec, ScoreEvent, ToneAtom};
use muz_sema::{
    CompiledPatch, ModuleAnalysis, QueryDb, builtin_device_specs, expr_dotted_name,
    normalize_unit_value, resolve_builtin_type_id,
};
use muz_syntax::*;
use muz_types::{
    AudioEdge, AutomationSegment, BusBinding, ByteSpan, CANONICAL_PPQ, ChordSpec, DefId,
    DeviceCategory, DeviceInstanceSpec, DeviceSpec, Diagnostic, DiagnosticSeverity, FormSpine,
    GateDecl as TypeGateDecl, GateRule, KeySignature, LocalTonalScope, Meter, NodeId, ParamIdx,
    ScoreTick, Seconds, SectionSpine, SessionTopology, StrumDirection, TempoCurve, TickSpan,
    TieFrom, TrackBinding, VoiceMode,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct CompiledWorkspace {
    pub root_dir: PathBuf,
    pub target_path: PathBuf,
    pub loaded_files: Vec<PathBuf>,
    pub topology: SessionTopology,
    pub parts: BTreeMap<String, PartScore>,
    pub part_voice_modes: BTreeMap<String, VoiceMode>,
    pub patches: BTreeMap<String, CompiledPatch>,
    pub assets: BTreeMap<String, String>,
    pub sources: BTreeMap<PathBuf, String>,
    pub query_db: QueryDb,
}

/// Compiles a `.mz` file or multi-file piece directory using spine-first isolation.
///
/// - If `path` is a single part file (e.g. `bass.mz`) in a directory containing `spine.mz`,
///   loads ONLY `spine.mz`, `bass.mz`, and their transitive `use "..."` imports — never parsing
///   sibling part files in that directory.
/// - If `path` is `spine.mz`, checks `spine.mz` (and its imports) in isolation.
/// - If `path` is a directory, loads `spine.mz`, `piece.mz`, and all `.mz` files in the directory.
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
    let mut visited = BTreeSet::new();

    for seed in seed_files {
        load_file_recursive(
            &seed,
            &root_dir,
            &mut visited,
            &mut loaded_files,
            &mut sources,
            &mut diagnostics,
        );
    }

    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }

    compile_loaded_sources(root_dir, canonical_target, loaded_files, sources)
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

fn load_file_recursive(
    path: &Path,
    root_dir: &Path,
    visited: &mut BTreeSet<PathBuf>,
    loaded_files: &mut Vec<PathBuf>,
    sources: &mut BTreeMap<PathBuf, String>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let norm = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(norm) {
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

    // Load `use "..."` dependencies before the importing file so definitions are in scope.
    for item in &parsed.file.items {
        if let Item::Use(u) = item {
            if let Some(resolved) = resolve_import_path(&u.path, importer_dir, root_dir) {
                load_file_recursive(
                    &resolved,
                    root_dir,
                    visited,
                    loaded_files,
                    sources,
                    diagnostics,
                );
            } else {
                diagnostics.push(Diagnostic {
                    code: "E0301".to_owned(),
                    severity: DiagnosticSeverity::Error,
                    file: path.to_string_lossy().to_string(),
                    span: u.span,
                    message: format!("could not resolve imported `.mz` module `{}`", u.path),
                });
            }
        }
    }

    loaded_files.push(path.to_path_buf());
    sources.insert(path.to_path_buf(), src);
}

fn resolve_import_path(rel: &str, importer_dir: &Path, root_dir: &Path) -> Option<PathBuf> {
    let candidate = importer_dir.join(rel);
    if candidate.is_file() {
        return Some(candidate);
    }
    let candidate2 = root_dir.join(rel);
    if candidate2.is_file() {
        return Some(candidate2);
    }
    // Walk up ancestor directories to locate repo-root `std/` or `packs/`.
    let mut cur = std::fs::canonicalize(root_dir).ok()?;
    for _ in 0..8 {
        let probe = cur.join(rel);
        if probe.is_file() {
            return Some(probe);
        }
        if !cur.pop() {
            break;
        }
    }
    None
}

pub(crate) fn compile_loaded_sources(
    root_dir: PathBuf,
    target_path: PathBuf,
    loaded_files: Vec<PathBuf>,
    sources: BTreeMap<PathBuf, String>,
) -> Result<CompiledWorkspace, Vec<Diagnostic>> {
    let mut query_db = QueryDb::new();
    let mut diagnostics = Vec::new();
    let mut analyses: Vec<ModuleAnalysis> = Vec::with_capacity(loaded_files.len());
    let mut patches: BTreeMap<String, CompiledPatch> = BTreeMap::new();
    let mut assets: BTreeMap<String, String> = BTreeMap::new();
    let mut fn_wrappers: BTreeMap<String, FnDecl> = BTreeMap::new();

    for path in &loaded_files {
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
        for item in &analysis.ast.items {
            if let Item::Fn(fd) = item {
                fn_wrappers.insert(fd.name.name.clone(), fd.clone());
            }
        }
        analyses.push(analysis);
    }

    if !diagnostics.is_empty() {
        return Err(diagnostics);
    }

    // Gather all items across loaded modules in dependency order.
    let mut piece_name = target_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("untitled")
        .to_owned();
    let mut meter_decl: Option<MeterDecl> = None;
    let mut tempo_decl: Option<TempoDecl> = None;
    let mut key_decl: Option<KeyDecl> = None;
    let mut form_decl: Option<FormDecl> = None;
    let mut harmonies: Vec<HarmonyDecl> = Vec::new();
    let mut part_decls: Vec<PartDecl> = Vec::new();
    let mut override_decls: Vec<OverrideDecl> = Vec::new();
    let mut track_decls: Vec<TrackDecl> = Vec::new();
    let mut bus_decls: Vec<BusDecl> = Vec::new();
    let mut automate_decls: Vec<AutomateDecl> = Vec::new();
    let mut gate_decls: Vec<GateDecl> = Vec::new();

    for analysis in &analyses {
        for item in &analysis.ast.items {
            match item {
                Item::Piece(p) => piece_name = p.name.name.clone(),
                Item::Meter(m) => meter_decl = Some(m.clone()),
                Item::Tempo(t) => tempo_decl = Some(t.clone()),
                Item::Key(k) => key_decl = Some(k.clone()),
                Item::Form(f) => form_decl = Some(f.clone()),
                Item::Harmony(h) => harmonies.push(h.clone()),
                Item::Part(p) => part_decls.push(p.clone()),
                Item::Override(o) => override_decls.push(o.clone()),
                Item::Track(tr) => track_decls.push(tr.clone()),
                Item::Bus(b) => bus_decls.push(b.clone()),
                Item::Automate(a) => automate_decls.push(a.clone()),
                Item::Gate(g) => gate_decls.push(g.clone()),
                _ => {}
            }
        }
    }

    // 1. Build `FormSpine`.
    let mut spine = build_form_spine(
        meter_decl.as_ref(),
        tempo_decl.as_ref(),
        key_decl.as_ref(),
        form_decl.as_ref(),
        &harmonies,
        &part_decls,
    );

    // 2. Register part-local polymetric / polychordal `LocalTonalScope`s before lowering events.
    let mut part_voice_modes: BTreeMap<String, VoiceMode> = BTreeMap::new();
    for p in &part_decls {
        part_voice_modes.insert(p.name.name.clone(), part_kind_to_voice_mode(&p.kind));
        if p.body.local_meter.is_some() || p.body.local_harmony.is_some() {
            let matching_secs = matching_sections(&spine, p.section.as_ref());
            for sec in matching_secs {
                let local_meter = p.body.local_meter;
                let bar_ticks = local_meter.unwrap_or(sec.meter).bar_ticks();
                let local_harmony = if let Some((bars, rep)) = &p.body.local_harmony {
                    lower_harmony_for_span(bars, *rep, sec.span, bar_ticks)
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
    }

    // 3. Lower all `PartDecl`s and apply `OverrideDecl`s.
    let mut parts: BTreeMap<String, PartScore> = BTreeMap::new();
    let mut next_def_id: u64 = 1;

    for p in &part_decls {
        let entry = parts
            .entry(p.name.name.clone())
            .or_insert_with(|| PartScore {
                part_id: p.name.name.clone(),
                events: Vec::new(),
                syllables: Vec::new(),
            });
        let secs = matching_sections(&spine, p.section.as_ref());
        for sec in secs {
            let local_meter = spine
                .meter_at(&p.name.name, sec.span.start)
                .unwrap_or(sec.meter);
            let (evs, syls) = lower_part_body(
                &p.name.name,
                &p.body,
                sec.span.start,
                sec.span.end,
                local_meter,
                &spine,
                &mut next_def_id,
            );
            entry.events.extend(evs);
            entry.syllables.extend(syls);
        }
    }

    for ov in &override_decls {
        let secs = matching_sections(&spine, Some(&ov.section));
        for sec in secs {
            let bar_ticks = spine
                .meter_at(&ov.part.name, sec.span.start)
                .unwrap_or(sec.meter)
                .bar_ticks();
            let (win_start, win_end) = match &ov.bars {
                Some(r) => {
                    let s = ScoreTick(
                        sec.span.start.0 + (r.start_bar.saturating_sub(1) as i64) * bar_ticks.0,
                    );
                    let e = ScoreTick(
                        sec.span.start.0 + (r.end_bar.saturating_sub(1) as i64) * bar_ticks.0,
                    );
                    (s, e.max(s))
                }
                None => (sec.span.start, sec.span.end),
            };
            let entry = parts
                .entry(ov.part.name.clone())
                .or_insert_with(|| PartScore {
                    part_id: ov.part.name.clone(),
                    events: Vec::new(),
                    syllables: Vec::new(),
                });
            // Remove base events starting inside `[win_start, win_end)`
            entry.events.retain(|ev| match ev {
                ScoreEvent::Voicing { at, .. } => *at < win_start || *at >= win_end,
            });
            let local_meter = spine
                .meter_at(&ov.part.name, win_start)
                .unwrap_or(sec.meter);
            let (evs, syls) = lower_part_body(
                &ov.part.name,
                &ov.body,
                win_start,
                win_end,
                local_meter,
                &spine,
                &mut next_def_id,
            );
            entry.events.extend(evs);
            if !syls.is_empty() {
                entry
                    .syllables
                    .retain(|s| s.span.start < win_start || s.span.start >= win_end);
                entry.syllables.extend(syls);
            }
        }
    }

    for part in parts.values_mut() {
        part.events.sort_by_key(|ev| match ev {
            ScoreEvent::Voicing { at, .. } => *at,
        });
        part.syllables.sort_by_key(|s| s.span.start);
    }

    // 4. Build `SessionTopology` (devices, tracks, buses, edges, automations, gates).
    let topology = build_session_topology(
        piece_name,
        spine,
        &track_decls,
        &bus_decls,
        &automate_decls,
        &gate_decls,
        &part_voice_modes,
        &patches,
        &assets,
        &fn_wrappers,
    );

    Ok(CompiledWorkspace {
        root_dir,
        target_path,
        loaded_files,
        topology,
        parts,
        part_voice_modes,
        patches,
        assets,
        sources,
        query_db,
    })
}

fn build_form_spine(
    meter_decl: Option<&MeterDecl>,
    tempo_decl: Option<&TempoDecl>,
    key_decl: Option<&KeyDecl>,
    form_decl: Option<&FormDecl>,
    harmonies: &[HarmonyDecl],
    part_decls: &[PartDecl],
) -> FormSpine {
    let default_meter = meter_decl.map_or(Meter { beats: 4, unit: 4 }, |m| m.default);
    let default_tempo = tempo_decl.map_or(TempoCurve::ConstantBpm(120.0), |t| {
        tempo_spec_to_curve(&t.default)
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

            let meter = meter_decl
                .and_then(|m| {
                    m.overrides
                        .iter()
                        .find(|o| o.section.display_key() == sec_id)
                        .or_else(|| {
                            m.overrides
                                .iter()
                                .find(|o| o.section.occurrence.is_none() && o.section.name == entry.section.name)
                        })
                        .map(|o| o.meter)
                })
                .unwrap_or(default_meter);

            let tempo = tempo_decl
                .and_then(|t| {
                    t.overrides
                        .iter()
                        .find(|o| o.section.display_key() == sec_id)
                        .or_else(|| {
                            t.overrides
                                .iter()
                                .find(|o| o.section.occurrence.is_none() && o.section.name == entry.section.name)
                        })
                        .map(|o| tempo_spec_to_curve(&o.tempo))
                })
                .unwrap_or_else(|| default_tempo.clone());

            let bar_ticks = meter.bar_ticks();
            let span = TickSpan {
                start: cursor,
                end: ScoreTick(cursor.0 + bar_ticks.0 * entry.bars as i64),
            };
            cursor = span.end;

            let harmony = harmonies
                .iter()
                .find(|h| h.section.display_key() == sec_id)
                .or_else(|| {
                    harmonies
                        .iter()
                        .find(|h| h.section.occurrence.is_none() && h.section.name == entry.section.name)
                })
                .map(|h| lower_harmony_for_span(&h.bars, h.repeat, span, bar_ticks))
                .unwrap_or_default();

            sections.push(SectionSpine {
                id: sec_id,
                span,
                meter,
                tempo,
                harmony,
                meter_changes: Vec::new(),
            });
        }
    } else {
        // Synthesize a single default section covering the maximum bar count in parts (min 4 bars).
        let max_bars = part_decls
            .iter()
            .map(estimate_part_bars)
            .max()
            .unwrap_or(4)
            .max(1);
        let bar_ticks = default_meter.bar_ticks();
        let span = TickSpan {
            start: ScoreTick::ZERO,
            end: ScoreTick(bar_ticks.0 * max_bars as i64),
        };
        let harmony = harmonies
            .first()
            .map(|h| lower_harmony_for_span(&h.bars, h.repeat, span, bar_ticks))
            .unwrap_or_default();
        sections.push(SectionSpine {
            id: "main#1".to_owned(),
            span,
            meter: default_meter,
            tempo: default_tempo,
            harmony,
            meter_changes: Vec::new(),
        });
    }

    FormSpine {
        key,
        sections,
        part_overrides: BTreeMap::new(),
        pickup_ticks: ScoreTick::ZERO,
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
            let count = bar.atoms.len().max(1) as i64;
            let step = bar_ticks.0 / count;
            for (i, atom) in bar.atoms.iter().enumerate() {
                let tick = ScoreTick(cursor.0 + i as i64 * step);
                if tick >= span.end {
                    break;
                }
                match atom {
                    HarmonyAtom::Chord(spec, _) => {
                        last_chord = Some(spec.clone());
                        out.push((tick, spec.clone()));
                    }
                    HarmonyAtom::RepeatPrev(_) => {
                        if let Some(prev) = &last_chord {
                            out.push((tick, prev.clone()));
                        }
                    }
                    HarmonyAtom::NoChord(_) | HarmonyAtom::Interpolation(_) => {}
                }
            }
            cursor = ScoreTick(cursor.0 + bar_ticks.0);
        }
    }
    out
}

fn matching_sections(spine: &FormSpine, sec_ref: Option<&SectionRef>) -> Vec<SectionSpine> {
    match sec_ref {
        None => spine.sections.first().cloned().into_iter().collect(),
        Some(sr) => match sr.occurrence {
            Some(k) => {
                let target = format!("{}#{k}", sr.name);
                spine
                    .sections
                    .iter()
                    .filter(|s| s.id == target)
                    .cloned()
                    .collect()
            }
            None => {
                let prefix = format!("{}#", sr.name);
                let found: Vec<SectionSpine> = spine
                    .sections
                    .iter()
                    .filter(|s| s.id == sr.name || s.id.starts_with(&prefix))
                    .cloned()
                    .collect();
                if found.is_empty() {
                    spine.sections.first().cloned().into_iter().collect()
                } else {
                    found
                }
            }
        },
    }
}

fn lower_part_body(
    part_id: &str,
    body: &PartBody,
    section_start: ScoreTick,
    section_end: ScoreTick,
    meter: Meter,
    spine: &FormSpine,
    next_def_id: &mut u64,
) -> (Vec<ScoreEvent>, Vec<crate::SyllableSpan>) {
    let mut events = Vec::new();
    let (strum, default_gate) = extract_part_modifiers(&body.modifiers);
    let bar_ticks = meter.bar_ticks();

    if let Some(score) = &body.score {
        let mut cursor = section_start;
        let mut current_dur = ScoreTick(CANONICAL_PPQ); // default `:q`
        let mut current_vel = 0.80_f32;
        let mut in_slur = false;
        let mut prev_tone_ids: Vec<DefId> = Vec::new();
        let mut pending_tie = false;

        for seg in &score.segments {
            for _ in 0..seg.repeat.max(1) {
                for bar in &seg.bars {
                    if cursor >= section_end {
                        break;
                    }
                    let bar_start = cursor;
                    for item in &bar.items {
                        if cursor >= section_end {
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
                                let (vel, glide_s) =
                                    extract_note_annotations(annotations, current_vel);
                                current_vel = vel;

                                let tie_from = if pending_tie || in_slur {
                                    prev_tone_ids.first().map(|&prev_tone| TieFrom {
                                        prev_tone,
                                        glide: Seconds(glide_s),
                                    })
                                } else {
                                    None
                                };

                                let new_ids = emit_gliding_voicing(
                                    part_id,
                                    std::slice::from_ref(pitch),
                                    cursor,
                                    current_dur,
                                    vel,
                                    glide_s,
                                    strum,
                                    default_gate,
                                    if tie_from.is_some() { &prev_tone_ids } else { &[] },
                                    spine,
                                    next_def_id,
                                    &mut events,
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
                                let (vel, glide_s) =
                                    extract_note_annotations(annotations, current_vel);
                                current_vel = vel;

                                let tie_slice = if pending_tie || in_slur {
                                    prev_tone_ids.as_slice()
                                } else {
                                    &[]
                                };
                                let new_ids = emit_gliding_voicing(
                                    part_id,
                                    pitches,
                                    cursor,
                                    current_dur,
                                    vel,
                                    glide_s,
                                    strum,
                                    default_gate,
                                    tie_slice,
                                    spine,
                                    next_def_id,
                                    &mut events,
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
                            ScoreItem::Interpolation { .. } => {}
                        }
                    }
                    // Advance cursor to next bar boundary if bar underfilled slightly
                    let expected_bar_end = ScoreTick(bar_start.0 + bar_ticks.0);
                    if cursor < expected_bar_end {
                        cursor = expected_bar_end;
                    }
                }
            }
        }
    }

    if let Some(drums) = &body.drums {
        let mut cursor = section_start;
        for group in &drums.groups {
            for _ in 0..group.repeat.max(1) {
                if cursor >= section_end {
                    break;
                }
                // Group simultaneous drum hits at the same tick into a single Voicing!
                let mut hits_by_tick: BTreeMap<ScoreTick, (ScoreTick, Vec<(f64, f32)>)> =
                    BTreeMap::new();
                for lane in &group.lanes {
                    let n_steps = lane.steps.len().max(1) as i64;
                    let step_ticks = ScoreTick((bar_ticks.0 / n_steps).max(1));
                    let base_midi = drum_lane_midi(&lane.name.name);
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
                        .map(|(midi, velocity)| ToneAtom {
                            id: alloc_def_id(next_def_id),
                            pitch: PitchSpec::Midi(midi),
                            velocity,
                            tie_from: None,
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
    }

    let syllables = if let Some((lyr, _)) = &body.lyrics {
        align_lyrics_to_events(lyr, &events, bar_ticks, section_start)
    } else {
        Vec::new()
    };

    (events, syllables)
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
    spine: &FormSpine,
    next_def_id: &mut u64,
    events: &mut Vec<ScoreEvent>,
) -> Vec<DefId> {
    let is_mute = pitches.len() == 1 && matches!(pitches[0].from, PitchAtom::Mute(_));
    let has_inline_glide = pitches.iter().any(|p| p.to.is_some());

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
            first_tones.push(ToneAtom {
                id,
                pitch: lower_pitch_atom(&gp.from, part_id, at, spine),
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
            second_tones.push(ToneAtom {
                id,
                pitch: lower_pitch_atom(target_atom, part_id, second_at, spine),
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
    for (i, gp) in pitches.iter().enumerate() {
        let id = alloc_def_id(next_def_id);
        let tie_from = prev_tone_ids.get(i).map(|&prev_tone| TieFrom {
            prev_tone,
            glide: Seconds(glide_s),
        });
        out_ids.push(id);
        tones.push(ToneAtom {
            id,
            pitch: lower_pitch_atom(&gp.from, part_id, at, spine),
            velocity: if is_mute { velocity * 0.3 } else { velocity },
            tie_from,
        });
    }
    events.push(ScoreEvent::Voicing {
        voicing_id,
        at,
        dur,
        tones,
        strum: if is_mute { None } else { strum },
        gate: if is_mute { 0.15 } else { gate },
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
            // Map musical tertian chord degrees `^1, ^3, ^5, ^7, ^9, ^11, ^13` to `PitchSpec::ChordDegree`
            // when unaltered and an active chord exists; otherwise resolve against key/chord root.
            if *accidental == 0 && (*degree == 1 || *degree == 3 || *degree == 5 || *degree == 7 || *degree == 9) {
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
            // Fallback: major scale from C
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

fn extract_part_modifiers(modifiers: &[Expr]) -> (Option<(StrumDirection, Seconds)>, f32) {
    let mut strum = None;
    let mut gate = 0.92_f32;
    for m in modifiers {
        if let ExprKind::Call { callee, args } = &m.kind {
            let name = expr_dotted_name(callee).unwrap_or_default();
            match name.as_str() {
                "strum" => {
                    let mut dir = StrumDirection::Down;
                    let mut dt = 0.004_f64;
                    for a in args {
                        match &a.value.kind {
                            ExprKind::Ident(s) if s == "up" => dir = StrumDirection::Up,
                            ExprKind::Ident(s) if s == "down" => dir = StrumDirection::Down,
                            ExprKind::Number { value, unit, .. } => {
                                dt = normalize_unit_value(*value, *unit);
                            }
                            _ => {}
                        }
                    }
                    strum = Some((dir, Seconds(dt)));
                }
                "gate" => {
                    if let Some(a) = args.first() {
                        if let Some(v) = eval_const_expr(&a.value) {
                            gate = (v as f32).clamp(0.05, 1.0);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    (strum, gate)
}

fn extract_note_annotations(anns: &[NoteAnnotation], default_vel: f32) -> (f32, f64) {
    let mut vel = default_vel;
    let mut glide = 0.0;
    for ann in anns {
        match ann {
            NoteAnnotation::Dynamic { velocity, .. } => vel = *velocity,
            NoteAnnotation::Velocity { expr, .. } => {
                if let Some(v) = eval_const_expr(expr) {
                    vel = (v as f32).clamp(0.0, 1.0);
                }
            }
            NoteAnnotation::Glide { expr, .. } => {
                if let Some(v) = eval_const_expr(expr) {
                    glide = v.max(0.0);
                }
            }
            NoteAnnotation::Articulation { name, .. } => {
                if name == "accent" {
                    vel = (vel * 1.15).min(1.0);
                }
            }
        }
    }
    (vel, glide)
}

fn drum_lane_midi(name: &str) -> f64 {
    match name.to_ascii_lowercase().as_str() {
        "kick" | "bd" | "bass_drum" => 36.0,
        "rim" | "sidestick" | "rimshot" => 37.0,
        "snare" | "sd" => 38.0,
        "clap" | "handclap" => 39.0,
        "low_tom" | "tom_low" | "floor_tom" | "ftom" => 41.0,
        "hat" | "hh" | "chh" | "closed_hat" | "hihat" => 42.0,
        "mid_tom" | "tom_mid" | "tom2" => 45.0,
        "open_hat" | "ohh" | "open_hihat" => 46.0,
        "high_tom" | "tom_high" | "tom1" => 48.0,
        "crash" | "crash1" => 49.0,
        "ride" | "ride1" => 51.0,
        "bell" | "ride_bell" => 53.0,
        "cowbell" => 56.0,
        "splash" => 55.0,
        _ => 60.0,
    }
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

fn tempo_spec_to_curve(spec: &TempoSpec) -> TempoCurve {
    match *spec {
        TempoSpec::Constant(bpm) => TempoCurve::ConstantBpm(bpm),
        TempoSpec::Ramp { start_bpm, end_bpm } => TempoCurve::LinearRamp { start_bpm, end_bpm },
    }
}

fn alloc_def_id(next: &mut u64) -> DefId {
    let id = *next;
    *next += 1;
    DefId(id)
}

// ============================================================================
// SessionTopology Builder (Tracks, Buses, Devices, Sidechains, Automation, Gates)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn build_session_topology(
    piece_name: String,
    spine: FormSpine,
    track_decls: &[TrackDecl],
    bus_decls: &[BusDecl],
    automate_decls: &[AutomateDecl],
    gate_decls: &[GateDecl],
    part_voice_modes: &BTreeMap<String, VoiceMode>,
    patches: &BTreeMap<String, CompiledPatch>,
    assets: &BTreeMap<String, String>,
    fn_wrappers: &BTreeMap<String, FnDecl>,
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

    // Reserve bus nodes first so track edges and sidechains can resolve targets.
    let mut bus_nodes: BTreeMap<String, NodeId> = BTreeMap::new();
    let mut bus_names_seen: BTreeSet<String> = BTreeSet::new();
    for b in bus_decls {
        bus_names_seen.insert(b.name.name.clone());
        if let Some(ob) = &b.output_bus {
            bus_names_seen.insert(ob.name.clone());
        }
    }
    for t in track_decls {
        bus_names_seen.insert(t.output_bus.name.clone());
    }
    bus_names_seen.insert("master".to_owned());

    let bus_spec = builtins
        .get("bus.stereo")
        .cloned()
        .expect("bus.stereo builtin exists");
    for bname in &bus_names_seen {
        let nid = alloc_node();
        bus_nodes.insert(bname.clone(), nid);
        devices.push(DeviceInstanceSpec {
            node_id: nid,
            path: bname.clone(),
            spec: bus_spec.clone(),
            param_values: vec![(ParamIdx(0), 0.0)],
            voice_mode: VoiceMode::Poly,
            patch: None,
            asset_path: None,
            plugin_bundle_id: None,
            extra: None,
        });
    }

    // Track output node map (for sidechain lookups like `sidechain = vocal @ -6dB`)
    let mut track_out_nodes: BTreeMap<String, NodeId> = BTreeMap::new();
    let mut pending_sidechains: Vec<(NodeId, String, f32)> = Vec::new();

    // Lower tracks
    for tr in track_decls {
        let part_id = tr.part.as_ref().map(|i| i.name.clone());
        let mut voice_mode = part_id
            .as_ref()
            .and_then(|pid| part_voice_modes.get(pid))
            .cloned()
            .unwrap_or(VoiceMode::Poly);

        let inst_id = alloc_node();
        let inst_path = format!("{}.instrument", tr.name.name);
        let (inst_dev, override_vm) = lower_device_expr(
            inst_id,
            &inst_path,
            &tr.device,
            &builtins,
            patches,
            assets,
            fn_wrappers,
            &mut pending_sidechains,
        );
        if let Some(vm) = override_vm {
            voice_mode = vm;
        }
        let mut inst_dev = inst_dev;
        inst_dev.voice_mode = voice_mode;
        devices.push(inst_dev);

        let mut prev_node = inst_id;
        let mut insert_nodes = Vec::new();
        for (idx, ins_expr) in tr.inserts.iter().enumerate() {
            let fx_id = alloc_node();
            let fx_short = call_short_name(ins_expr, idx);
            let fx_path = format!("{}.{fx_short}", tr.name.name);
            let (fx_dev, _) = lower_device_expr(
                fx_id,
                &fx_path,
                ins_expr,
                &builtins,
                patches,
                assets,
                fn_wrappers,
                &mut pending_sidechains,
            );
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

        let send_gain_db = tr.gain_db.map_or(0.0, |(db, _)| db);
        let target_bus_node = *bus_nodes
            .get(&tr.output_bus.name)
            .unwrap_or_else(|| bus_nodes.get("master").unwrap());
        edges.push(AudioEdge {
            from: prev_node,
            to: target_bus_node,
            gain_db: send_gain_db,
            is_sidechain: false,
        });
        track_out_nodes.insert(tr.name.name.clone(), prev_node);

        tracks.push(TrackBinding {
            track_id: tr.name.name.clone(),
            part_id,
            instrument_node: Some(inst_id),
            insert_nodes,
            output_bus: tr.output_bus.name.clone(),
            send_gain_db,
            pan: 0.0,
            mute: false,
            solo: false,
            extra_sends: Vec::new(),
        });
    }

    // Lower explicit buses
    let mut explicit_buses: BTreeSet<String> = BTreeSet::new();
    for b in bus_decls {
        explicit_buses.insert(b.name.name.clone());
        let bus_nid = bus_nodes[&b.name.name];
        let mut prev_node = bus_nid;
        let mut insert_nodes = Vec::new();
        for (idx, ins_expr) in b.inserts.iter().enumerate() {
            let fx_id = alloc_node();
            let fx_short = call_short_name(ins_expr, idx);
            let fx_path = format!("{}.{fx_short}", b.name.name);
            let (fx_dev, _) = lower_device_expr(
                fx_id,
                &fx_path,
                ins_expr,
                &builtins,
                patches,
                assets,
                fn_wrappers,
                &mut pending_sidechains,
            );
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
        let gain_db = b.gain_db.map_or(0.0, |(db, _)| db);
        let out_bus = b.output_bus.as_ref().map(|i| i.name.clone());
        if let Some(target_name) = &out_bus {
            if let Some(&target_nid) = bus_nodes.get(target_name) {
                edges.push(AudioEdge {
                    from: prev_node,
                    to: target_nid,
                    gain_db,
                    is_sidechain: false,
                });
            }
        }
        buses.push(BusBinding {
            bus_id: b.name.name.clone(),
            node_id: bus_nid,
            insert_nodes,
            output_bus: out_bus,
            gain_db,
            pan: 0.0,
        });
    }

    // Add implicit buses (e.g. `master` if not explicitly declared)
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

    // Resolve sidechain edges
    for (dest_node, src_name, sc_gain_db) in pending_sidechains {
        if let Some(&src_node) = track_out_nodes
            .get(&src_name)
            .or_else(|| bus_nodes.get(&src_name))
        {
            edges.push(AudioEdge {
                from: src_node,
                to: dest_node,
                gain_db: sc_gain_db,
                is_sidechain: true,
            });
        }
    }

    // Lower automations
    let mut automations = Vec::new();
    for auto in automate_decls {
        let full_path: Vec<&str> = auto.target_path.iter().map(|i| i.name.as_str()).collect();
        if full_path.len() < 2 {
            continue;
        }
        let param_name = *full_path.last().unwrap();
        let node_prefix = full_path[..full_path.len() - 1].join(".");
        let matched_dev = devices
            .iter()
            .find(|d| d.path == node_prefix)
            .or_else(|| {
                devices.iter().find(|d| {
                    d.path == format!("{}.inst", full_path[0])
                        || d.path == format!("{}.instrument", full_path[0])
                })
            })
            .or_else(|| {
                devices
                    .iter()
                    .find(|d| d.path.starts_with(&format!("{node_prefix}.")) || d.path == full_path[0])
            });
        let (target_node, param) = if let Some(dev) = matched_dev {
            let pidx = resolve_device_param_idx(&dev.spec, param_name).unwrap_or(ParamIdx(0));
            (dev.node_id, pidx)
        } else {
            (NodeId(1), ParamIdx(0))
        };

        let from_value = eval_const_expr(&auto.from).unwrap_or(0.0) as f32;
        let to_value = eval_const_expr(&auto.to).unwrap_or(1.0) as f32;
        for sec in matching_sections(&spine, Some(&auto.section)) {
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
                smooth: auto.smooth,
                waypoints: Vec::new(),
            });
        }
    }

    // Lower gates
    let gates = gate_decls.iter().map(lower_gate_decl).collect();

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

#[allow(clippy::too_many_arguments)]
fn lower_device_expr(
    node_id: NodeId,
    path: &str,
    expr: &Expr,
    builtins: &BTreeMap<String, DeviceSpec>,
    patches: &BTreeMap<String, CompiledPatch>,
    assets: &BTreeMap<String, String>,
    fn_wrappers: &BTreeMap<String, FnDecl>,
    pending_sidechains: &mut Vec<(NodeId, String, f32)>,
) -> (DeviceInstanceSpec, Option<VoiceMode>) {
    let (callee_name, args): (String, Vec<CallArg>) = match &expr.kind {
        ExprKind::Call { callee, args } => (
            expr_dotted_name(callee).unwrap_or_else(|| "synth.studio".to_owned()),
            args.clone(),
        ),
        ExprKind::Ident(id) => (id.clone(), Vec::new()),
        ExprKind::Field { .. } => (
            expr_dotted_name(expr).unwrap_or_else(|| "synth.studio".to_owned()),
            Vec::new(),
        ),
        _ => ("synth.studio".to_owned(), Vec::new()),
    };

    // Unwrap single-expression `fn` pack wrappers (e.g. `fn piano() : Instrument { sampler.sfz(piano_asset) }`)
    if let Some(wrapper) = fn_wrappers.get(&callee_name) {
        if let Some(tail) = &wrapper.tail {
            if !patches.contains_key(&callee_name) && resolve_builtin_type_id(&callee_name).is_none() {
                return lower_device_expr(
                    node_id,
                    path,
                    tail,
                    builtins,
                    patches,
                    assets,
                    fn_wrappers,
                    pending_sidechains,
                );
            }
        }
    }

    let (spec, patch_program) = if let Some(cp) = patches.get(&callee_name) {
        (cp.device_spec.clone(), Some(cp.program.clone()))
    } else if let Some(type_id) = resolve_builtin_type_id(&callee_name) {
        (
            builtins
                .get(type_id)
                .cloned()
                .unwrap_or_else(|| builtins["synth.studio"].clone()),
            None,
        )
    } else {
        (
            DeviceSpec {
                type_id: callee_name.clone(),
                category: DeviceCategory::Instrument,
                audio_in_channels: 0,
                audio_out_channels: 2,
                sidechain_in_channels: 0,
                params: Vec::new(),
                supports_exact_checkpoint: true,
            },
            None,
        )
    };

    let mut param_values: Vec<(ParamIdx, f32)> = spec
        .params
        .iter()
        .map(|p| (p.index, p.default_value))
        .collect();
    let mut voice_mode_override = None;
    let mut asset_path = None;

    let mut pos_idx = 0usize;
    for arg in &args {
        if let Some(name) = &arg.name {
            match name.name.as_str() {
                "voice_mode" => {
                    if let ExprKind::Ident(vm) = &arg.value.kind {
                        voice_mode_override = match vm.as_str() {
                            "Poly" => Some(VoiceMode::Poly),
                            "Mono" => Some(VoiceMode::Mono),
                            "MonoLegato" => Some(VoiceMode::MonoLegato),
                            "PolyLegato" => Some(VoiceMode::PolyLegato),
                            _ => None,
                        };
                    }
                }
                "sidechain" => match &arg.value.kind {
                    ExprKind::Binary {
                        op: BinaryOp::SendAt,
                        lhs,
                        rhs,
                    } => {
                        if let Some(src_name) = expr_dotted_name(lhs) {
                            let gain_db = eval_const_expr(rhs).unwrap_or(0.0) as f32;
                            pending_sidechains.push((node_id, src_name, gain_db));
                        }
                    }
                    ExprKind::Ident(src_name) => {
                        pending_sidechains.push((node_id, src_name.clone(), 0.0));
                    }
                    _ => {}
                },
                "asset" | "sfz" | "path" => {
                    asset_path = resolve_asset_arg(&arg.value, assets);
                }
                other => {
                    if let Some(val) = eval_const_expr(&arg.value) {
                        if let Some(pidx) = resolve_device_param_idx(&spec, other) {
                            set_param_value(&mut param_values, pidx, val as f32);
                        }
                    }
                }
            }
        } else {
            // Positional argument: check if it's an asset ref/string first, else map to param index
            if let Some(resolved_asset) = resolve_asset_arg(&arg.value, assets) {
                asset_path = Some(resolved_asset);
            } else if let Some(val) = eval_const_expr(&arg.value) {
                if pos_idx == 0
                    && matches!(spec.type_id.as_str(), "synth.studio" | "sampler.clean_strat")
                    && spec.params.len() > 1
                {
                    // Positional arg 0 on `hp(85Hz)` is ParamIdx(0), whereas `synth.studio(800Hz)` targets cutoff_hz if > 20
                    let idx = if val > 24.0 { ParamIdx(1) } else { spec.params[0].index };
                    set_param_value(&mut param_values, idx, val as f32);
                } else if let Some(p) = spec.params.get(pos_idx) {
                    set_param_value(&mut param_values, p.index, val as f32);
                }
                pos_idx += 1;
            }
        }
    }

    (
        DeviceInstanceSpec {
            node_id,
            path: path.to_owned(),
            spec,
            param_values,
            voice_mode: voice_mode_override.clone().unwrap_or(VoiceMode::Poly),
            patch: patch_program,
            asset_path,
            plugin_bundle_id: None,
            extra: None,
        },
        voice_mode_override,
    )
}

fn call_short_name(expr: &Expr, idx: usize) -> String {
    match &expr.kind {
        ExprKind::Call { callee, .. } => {
            let full = expr_dotted_name(callee).unwrap_or_else(|| format!("fx{idx}"));
            full.split('.').next().unwrap_or(&full).to_owned()
        }
        ExprKind::Ident(id) => id.clone(),
        _ => format!("fx{idx}"),
    }
}

fn resolve_asset_arg(expr: &Expr, assets: &BTreeMap<String, String>) -> Option<String> {
    match &expr.kind {
        ExprKind::StringLit(s) => Some(s.clone()),
        ExprKind::Ident(id) => assets.get(id).cloned(),
        _ => None,
    }
}

fn resolve_device_param_idx(spec: &DeviceSpec, name: &str) -> Option<ParamIdx> {
    if let Some(p) = spec.params.iter().find(|p| p.id == name) {
        return Some(p.index);
    }
    let canonical = match (spec.type_id.as_str(), name) {
        ("fx.amp_crunch", "gain") => "drive",
        ("fx.amp_crunch", "tone") => "tone_hz",
        ("fx.amp_crunch", "level" | "output") => "output_db",
        (_, "cutoff" | "freq") => {
            if spec.type_id == "fx.eq" {
                "frequency_hz"
            } else {
                "cutoff_hz"
            }
        }
        (_, "q" | "res") => "resonance",
        (_, "gain" | "level") => "gain_db",
        (_, "thresh" | "threshold") => "threshold_db",
        (_, "makeup") => "makeup_db",
        ("fx.comp", "attack") => "attack_ms",
        ("fx.comp", "release") => "release_ms",
        (_, "attack") => "attack_s",
        (_, "decay") => "decay_s",
        (_, "release") => "release_s",
        (_, "time") => "time_s",
        _ => return None,
    };
    spec.params.iter().find(|p| p.id == canonical).map(|p| p.index)
}

fn set_param_value(list: &mut Vec<(ParamIdx, f32)>, idx: ParamIdx, val: f32) {
    if let Some((_, existing)) = list.iter_mut().find(|(i, _)| *i == idx) {
        *existing = val;
    } else {
        list.push((idx, val));
    }
}

fn lower_gate_decl(decl: &GateDecl) -> TypeGateDecl {
    let mut rules = Vec::new();
    for r in &decl.rules {
        match r.name.name.as_str() {
            "prosody" => {
                let max_phrase_s = r
                    .args
                    .first()
                    .and_then(|a| eval_const_expr(&a.value))
                    .unwrap_or(5.5);
                rules.push(GateRule::Prosody { max_phrase_s });
            }
            "range" => {
                if let Some(arg) = r.args.first() {
                    if let ExprKind::Binary {
                        op: BinaryOp::Range,
                        lhs,
                        rhs,
                    } = &arg.value.kind
                    {
                        let min_midi = eval_pitch_or_num(lhs).unwrap_or(48.0);
                        let max_midi = eval_pitch_or_num(rhs).unwrap_or(84.0);
                        rules.push(GateRule::PitchRange { min_midi, max_midi });
                    }
                }
            }
            "overrun" | "sample_overrun" => {
                rules.push(GateRule::SampleOverrun);
            }
            "lufs" => {
                if let Some(arg) = r.args.first() {
                    if let ExprKind::Binary {
                        op: BinaryOp::Range,
                        lhs,
                        rhs,
                    } = &arg.value.kind
                    {
                        let min_lufs = eval_const_expr(lhs).unwrap_or(-14.0);
                        let max_lufs = eval_const_expr(rhs).unwrap_or(-8.0);
                        rules.push(GateRule::LufsRange { min_lufs, max_lufs });
                    }
                }
            }
            "lra" => {
                let max_lu = r
                    .args
                    .first()
                    .and_then(|a| eval_cmp_or_const(&a.value))
                    .unwrap_or(10.0);
                rules.push(GateRule::LraMax { max_lu });
            }
            "true_peak" => {
                let max_dbtp = r
                    .args
                    .first()
                    .and_then(|a| eval_cmp_or_const(&a.value))
                    .unwrap_or(-1.0);
                rules.push(GateRule::TruePeakMax { max_dbtp });
            }
            "crest" => {
                let min_db = r
                    .args
                    .first()
                    .and_then(|a| eval_cmp_or_const(&a.value))
                    .unwrap_or(8.0);
                rules.push(GateRule::CrestFactorMin { min_db });
            }
            "ltas" => {
                let (low_hz, high_hz) = r
                    .args
                    .first()
                    .and_then(|a| match &a.value.kind {
                        ExprKind::Binary {
                            op: BinaryOp::Range,
                            lhs,
                            rhs,
                        } => Some((
                            eval_const_expr(lhs).unwrap_or(60.0) as f32,
                            eval_const_expr(rhs).unwrap_or(200.0) as f32,
                        )),
                        _ => None,
                    })
                    .unwrap_or((60.0, 200.0));
                let (min_db, max_db) = r
                    .args
                    .get(1)
                    .and_then(|a| match &a.value.kind {
                        ExprKind::Binary {
                            op: BinaryOp::Range,
                            lhs,
                            rhs,
                        } => Some((
                            eval_const_expr(lhs).unwrap_or(-24.0),
                            eval_const_expr(rhs).unwrap_or(-6.0),
                        )),
                        _ => None,
                    })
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
                    .and_then(|a| match &a.value.kind {
                        ExprKind::Binary {
                            op: BinaryOp::Range,
                            lhs,
                            rhs,
                        } => Some((
                            eval_const_expr(lhs).unwrap_or(-6.0),
                            eval_const_expr(rhs).unwrap_or(0.0),
                        )),
                        _ => None,
                    })
                    .unwrap_or((-6.0, 0.0));
                rules.push(GateRule::MidSideRatio { min_db, max_db });
            }
            "sub_mono_corr" => {
                let cutoff_hz = r
                    .args
                    .first()
                    .and_then(|a| eval_cmp_or_const(&a.value))
                    .unwrap_or(150.0) as f32;
                let min_corr = r
                    .args
                    .get(1)
                    .and_then(|a| eval_cmp_or_const(&a.value))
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
                    .and_then(|a| eval_cmp_or_const(&a.value))
                    .unwrap_or(-90.0);
                rules.push(GateRule::StemNull { max_diff_db });
            }
            _ => {}
        }
    }
    TypeGateDecl {
        target: decl.target.name.clone(),
        rules,
    }
}

fn eval_const_expr(expr: &Expr) -> Option<f64> {
    match &expr.kind {
        ExprKind::Number { value, unit, .. } => Some(normalize_unit_value(*value, *unit)),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr,
        } => eval_const_expr(expr).map(|v| -v),
        ExprKind::Unary {
            op: UnaryOp::Pos,
            expr,
        } => eval_const_expr(expr),
        _ => None,
    }
}

fn eval_cmp_or_const(expr: &Expr) -> Option<f64> {
    match &expr.kind {
        ExprKind::PrefixCmp { rhs, .. } => eval_const_expr(rhs),
        _ => eval_const_expr(expr),
    }
}

fn eval_pitch_or_num(expr: &Expr) -> Option<f64> {
    match &expr.kind {
        ExprKind::PitchLit { midi, .. } => Some(*midi),
        ExprKind::Ident(s) => parse_scientific_pitch(s),
        _ => eval_const_expr(expr),
    }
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
