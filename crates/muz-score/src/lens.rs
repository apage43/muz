//! Bidirectional `put` lenses (`Iso`, `Proj`, `Opaque`) and `muz_proto::ChangeRecord`
//! application onto `.mz` source files and `CompiledWorkspace`.

use crate::{CompiledWorkspace, check_control_edit_scope};
use muz_proto::{
    ChangeMutation, ChangeRecord, ParamOverrideOp, ScoreOverrideMode, ScoreOverrideOp,
    SketchCoordinateSpace, SketchNoteAtom,
};
use muz_syntax::{
    Expr, ExprKind, Item, SyntaxKind, UnitSuffix, parse, parse_number_with_unit, splice_token_span,
};
use muz_types::{
    BoundaryPolicy, ByteSpan, CANONICAL_PPQ, ControlOwner, FormSpine, LensError, LensKind,
    OccurrencePath, ScoreTick, SemanticHash,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LensPutResult {
    pub grade: LensKind,
    pub updated_source: String,
    pub needs_generalize: bool,
    pub expected_semantic_hash: Option<SemanticHash>,
}

/// `Iso` lens: splices a literal parameter token directly in the lossless CST,
/// preserving 100% of surrounding comments and whitespace trivia.
///
/// Guarded by `ControlOwner` so edits targeting a `SharedBus` from a single-part context
/// emit `LensError::SharedOwnerConflict`.
pub fn put_param_iso(
    src: &str,
    op: &ParamOverrideOp,
    owner: &ControlOwner,
    requested_part: Option<&str>,
) -> Result<LensPutResult, LensError> {
    if let Some(part) = requested_part {
        check_control_edit_scope(owner, part)?;
    }

    let parsed = parse("<lens>", src);
    let target_span = find_param_literal_span(&parsed.file, &op.node_path, &op.param_id)
        .ok_or_else(|| LensError::AmbiguousOccurrence(OccurrencePath(vec![op.node_path.clone(), op.param_id.clone()])))?;

    let existing = &src[target_span.start as usize..target_span.end as usize];
    // A fader written as an expression has no literal unit to match; faders are dB.
    let computed_fader = parsed.file.items.iter().any(|item| {
        let fader = match item {
            Item::Track(tr) => tr.gain_db.as_ref(),
            Item::Bus(bus) => bus.gain_db.as_ref(),
            _ => None,
        };
        fader.is_some_and(|g| {
            g.span == target_span && !matches!(g.kind, ExprKind::Number { .. } | ExprKind::Unary { .. })
        })
    });
    let replacement = if computed_fader {
        format!("{}dB", trim_float(op.to_value))
    } else {
        format_matching_unit(existing, op.to_value)
    };
    let updated_source = splice_token_span(src, target_span, &replacement)
        .map_err(|_| LensError::OpaqueTargetRequiresScopedOverride)?;

    Ok(LensPutResult {
        grade: LensKind::Iso,
        updated_source,
        needs_generalize: false,
        expected_semantic_hash: None,
    })
}

/// `Proj` lens: inserts or updates a scoped `override <sec#k> / <part> [bars a..b] { ... }` block,
/// guarded by `BoundaryPolicy` against `CrossingSustainAmbiguity`.
pub fn put_score_proj(
    src: &str,
    op: &ScoreOverrideOp,
    spine: &FormSpine,
    incoming_sustaining_tones: usize,
) -> Result<LensPutResult, LensError> {
    if incoming_sustaining_tones > 0 && op.boundary_policy == BoundaryPolicy::ForbidCrossingSustains {
        return Err(LensError::CrossingSustainAmbiguity {
            count: incoming_sustaining_tones,
        });
    }

    let section_id = op
        .occurrence
        .0
        .first()
        .cloned()
        .or_else(|| section_for_tick(spine, op.span.start))
        .unwrap_or_else(|| "main#1".to_owned());

    let (start_bar, end_bar, bar_ticks) = bar_range_for_span(spine, &section_id, op.span);
    let block_text = match op.mode {
        ScoreOverrideMode::QuantizedScore => {
            render_quantized_override_block(&section_id, &op.part_id, start_bar, end_bar, bar_ticks, op)
        }
        ScoreOverrideMode::AssetMidiTake | ScoreOverrideMode::AssetAudioTake => {
            let asset_rel = op
                .asset_rel_path
                .as_deref()
                .unwrap_or("takes/live_take.mid");
            let asset_ident = format!(
                "{}_{}_take",
                sanitize_ident(&op.part_id),
                sanitize_ident(&section_id)
            );
            let mut prefix_asset = String::new();
            if !src.contains(&format!("asset {asset_ident}")) {
                prefix_asset = format!("asset {asset_ident} = \"{asset_rel}\"\n");
            }
            let body = format!(
                "override {section_id} / {} [bars {start_bar}..{end_bar}] {{\n  // bound live take asset `{asset_ident}`\n  with take({asset_ident})\n}}\n",
                op.part_id
            );
            let updated = insert_or_replace_override(src, &section_id, &op.part_id, start_bar, end_bar, &body);
            return Ok(LensPutResult {
                grade: LensKind::Proj,
                updated_source: format!("{prefix_asset}{updated}"),
                needs_generalize: false,
                expected_semantic_hash: None,
            });
        }
    };

    let updated_source =
        insert_or_replace_override(src, &section_id, &op.part_id, start_bar, end_bar, &block_text);

    Ok(LensPutResult {
        grade: LensKind::Proj,
        updated_source,
        needs_generalize: false,
        expected_semantic_hash: None,
    })
}

/// `Opaque` lens: pins a scoped override against a `SemanticHash` precondition and
/// flags `needs_generalize: true` for optional agentic folding.
pub fn put_opaque_override(
    src: &str,
    op: &ScoreOverrideOp,
    spine: &FormSpine,
    expected_hash: SemanticHash,
    actual_hash: SemanticHash,
    incoming_sustaining_tones: usize,
) -> Result<LensPutResult, LensError> {
    if expected_hash != actual_hash {
        return Err(LensError::OpaqueTargetRequiresScopedOverride);
    }
    let mut proj = put_score_proj(src, op, spine, incoming_sustaining_tones)?;
    let marker = format!(
        "// @opaque-precondition hash=0x{:016x} needs_generalize=true\n",
        expected_hash.0
    );
    if !proj.updated_source.contains(&marker) {
        if let Some(pos) = proj.updated_source.rfind("override ") {
            proj.updated_source.insert_str(pos, &marker);
        } else {
            proj.updated_source.push_str(&marker);
        }
    }
    Ok(LensPutResult {
        grade: LensKind::Opaque,
        updated_source: proj.updated_source,
        needs_generalize: true,
        expected_semantic_hash: Some(expected_hash),
    })
}

/// Applies every mutation in a `muz_proto::ChangeRecord` directly to `.mz` source text.
pub fn apply_change_to_source(
    src: &str,
    change: &ChangeRecord,
    spine: &FormSpine,
) -> Result<(String, Vec<LensPutResult>), LensError> {
    let mut current = src.to_owned();
    let mut outcomes = Vec::with_capacity(change.mutations.len());

    for mutation in &change.mutations {
        let res = match mutation {
            ChangeMutation::Param(pop) => {
                let owner = ControlOwner::ExclusiveTrack {
                    part_id: pop.node_path.split('.').next().unwrap_or("").to_owned(),
                };
                put_param_iso(&current, pop, &owner, None)?
            }
            ChangeMutation::Score(sop) => {
                let has_origin_hash = sop.notes.iter().find_map(|n| n.origin_hash);
                if let Some(expected_hash) = has_origin_hash {
                    put_opaque_override(&current, sop, spine, expected_hash, expected_hash, 0)?
                } else {
                    put_score_proj(&current, sop, spine, 0)?
                }
            }
        };
        current = res.updated_source.clone();
        outcomes.push(res);
    }

    Ok((current, outcomes))
}

/// Applies a `muz_proto::ChangeRecord` to a `CompiledWorkspace`, updating the target source
/// text in `ws.sources` and re-evaluating the workspace in memory!
pub fn apply_change_to_workspace(
    ws: &mut CompiledWorkspace,
    change: &ChangeRecord,
) -> Result<Vec<LensPutResult>, LensError> {
    let target_path = ws.target_path.clone();
    let current_src = ws
        .sources
        .get(&target_path)
        .cloned()
        .ok_or(LensError::OpaqueTargetRequiresScopedOverride)?;
    let (updated, results) = apply_change_to_source(&current_src, change, &ws.topology.spine)?;
    ws.sources.insert(target_path.clone(), updated.clone());

    // Recompile the updated workspace source in-place so `topology` & `parts` reflect the change.
    let file_str = target_path.to_string_lossy().to_string();
    ws.query_db.set_source(&file_str, &updated);
    if let Ok(rebuilt) = crate::compiler::compile_loaded_sources(
        ws.root_dir.clone(),
        target_path,
        ws.loaded_files.clone(),
        ws.sources.clone(),
    ) {
        ws.topology = rebuilt.topology;
        ws.parts = rebuilt.parts;
        ws.part_voice_modes = rebuilt.part_voice_modes;
        ws.part_section_voice_modes = rebuilt.part_section_voice_modes;
        ws.device_vocal_opts = rebuilt.device_vocal_opts;
        ws.part_performance = rebuilt.part_performance;
        ws.patches = rebuilt.patches;
        ws.assets = rebuilt.assets;
    }

    Ok(results)
}

// ============================================================================
// CST Search & Override Formatting Helpers
// ============================================================================

fn find_param_literal_span(
    file: &muz_syntax::SourceFile,
    node_path: &str,
    param_id: &str,
) -> Option<ByteSpan> {
    let segments: Vec<&str> = node_path.split('.').collect();
    let root_name = segments.first().copied().unwrap_or("");
    let sub_device = segments.get(1).copied();

    for item in &file.items {
        match item {
            Item::Track(tr) if tr.name.name == root_name => {
                if param_id == "gain" && sub_device.is_none() {
                    if let Some(g) = &tr.gain_db {
                        return Some(g.span);
                    }
                }
                if let Some(sp) = find_named_arg_span(&tr.device, sub_device, param_id) {
                    return Some(sp);
                }
                for ins in &tr.inserts {
                    if let Some(sp) = find_named_arg_span(ins, sub_device, param_id) {
                        return Some(sp);
                    }
                }
            }
            Item::Bus(bus) if bus.name.name == root_name => {
                if param_id == "gain" && sub_device.is_none() {
                    if let Some(g) = &bus.gain_db {
                        return Some(g.span);
                    }
                }
                for ins in &bus.inserts {
                    if let Some(sp) = find_named_arg_span(ins, sub_device, param_id) {
                        return Some(sp);
                    }
                }
            }
            Item::Patch(pd) if pd.name.name == root_name => {
                for p in &pd.params {
                    if p.name.name == param_id {
                        if let Some(def) = &p.default {
                            return Some(def.span);
                        }
                    }
                }
            }
            Item::Let(ld) if ld.name.name == root_name || ld.name.name == param_id => {
                return Some(ld.value.span);
            }
            _ => {}
        }
    }
    None
}

fn find_named_arg_span(expr: &Expr, sub_device: Option<&str>, param_id: &str) -> Option<ByteSpan> {
    if let ExprKind::Call { callee, args } = &expr.kind {
        let callee_name = muz_sema::expr_dotted_name(callee).unwrap_or_default();
        let device_matches = match sub_device {
            Some(sub) => callee_name == sub || callee_name.starts_with(&format!("{sub}.")) || callee_name.ends_with(&format!(".{sub}")),
            None => true,
        };
        if device_matches {
            for arg in args {
                if arg.name.as_ref().is_some_and(|n| n.name == param_id) {
                    return Some(arg.value.span);
                }
            }
            // Positional cutoff for single-arg `hp(85Hz)` / `lp(2kHz)`
            if param_id == "cutoff" && args.len() == 1 && args[0].name.is_none() {
                return Some(args[0].value.span);
            }
        }
    }
    None
}

fn format_matching_unit(existing: &str, to_value: f32) -> String {
    let trimmed = existing.trim();
    let (_, unit) = parse_number_with_unit(trimmed.trim_start_matches(['-', '+']));
    match unit {
        UnitSuffix::Percent => format!("{}%", trim_float(to_value * 100.0)),
        UnitSuffix::KHz => format!("{}kHz", trim_float(to_value / 1000.0)),
        UnitSuffix::Hz => format!("{}Hz", trim_float(to_value)),
        UnitSuffix::Millis => format!("{}ms", trim_float(to_value * 1000.0)),
        UnitSuffix::Seconds => format!("{}s", trim_float(to_value)),
        UnitSuffix::Db => format!("{}dB", trim_float(to_value)),
        UnitSuffix::DbTp => format!("{}dBTP", trim_float(to_value)),
        UnitSuffix::Lufs => format!("{}LUFS", trim_float(to_value)),
        UnitSuffix::Lu => format!("{}LU", trim_float(to_value)),
        UnitSuffix::Bpm => format!("{}bpm", trim_float(to_value)),
        UnitSuffix::Cents => format!("{}c", trim_float(to_value * 100.0)),
        UnitSuffix::Semitones => format!("{}st", trim_float(to_value)),
        UnitSuffix::None | UnitSuffix::Ticks | UnitSuffix::Beats => trim_float(to_value),
    }
}

fn trim_float(v: f32) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".to_owned() } else { s.to_owned() }
}

fn section_for_tick(spine: &FormSpine, tick: ScoreTick) -> Option<String> {
    spine
        .sections
        .iter()
        .find(|s| tick >= s.span.start && tick < s.span.end)
        .map(|s| s.id.clone())
}

fn bar_range_for_span(
    spine: &FormSpine,
    section_id: &str,
    span: muz_types::TickSpan,
) -> (u32, u32, ScoreTick) {
    if let Some(sec) = spine.sections.iter().find(|s| s.id == section_id) {
        let bt = sec.meter.bar_ticks().0.max(1);
        let start_bar = ((span.start.0 - sec.span.start.0).max(0) / bt) as u32 + 1;
        let end_bar = (((span.end.0 - sec.span.start.0).max(bt) + bt - 1) / bt) as u32 + 1;
        return (start_bar, end_bar.max(start_bar + 1), ScoreTick(bt));
    }
    let bt = CANONICAL_PPQ * 4;
    let start_bar = (span.start.0.max(0) / bt) as u32 + 1;
    let end_bar = ((span.end.0.max(bt) + bt - 1) / bt) as u32 + 1;
    (start_bar, end_bar.max(start_bar + 1), ScoreTick(bt))
}

fn render_quantized_override_block(
    section_id: &str,
    part_id: &str,
    start_bar: u32,
    end_bar: u32,
    bar_ticks: ScoreTick,
    op: &ScoreOverrideOp,
) -> String {
    let mut sorted = op.notes.clone();
    sorted.sort_by_key(|n| n.at);

    let mut bar_tokens = Vec::new();
    let mut cursor = op.span.start;
    let bar_end = ScoreTick(op.span.start.0 + (end_bar.saturating_sub(start_bar) as i64) * bar_ticks.0);

    for note in &sorted {
        if note.at > cursor {
            let gap = ScoreTick(note.at.0 - cursor.0);
            bar_tokens.push(format!("r:{}", format_duration_ticks(gap)));
        }
        let pitch_str = format_sketch_pitch(note, op.space);
        let dur_str = format_duration_ticks(note.dur);
        let vel_pct = (note.velocity.clamp(0.0, 1.0) * 100.0).round() as u32;
        if vel_pct != 80 {
            bar_tokens.push(format!("{pitch_str}:{dur_str}@vel({vel_pct}%)"));
        } else {
            bar_tokens.push(format!("{pitch_str}:{dur_str}"));
        }
        cursor = ScoreTick(note.at.0 + note.dur.0);
    }
    if bar_tokens.is_empty() {
        bar_tokens.push("r:w".to_owned());
    } else if cursor < bar_end {
        let rem = ScoreTick(bar_end.0 - cursor.0);
        if rem.0 > 0 {
            bar_tokens.push(format!("r:{}", format_duration_ticks(rem)));
        }
    }

    format!(
        "override {section_id} / {part_id} [bars {start_bar}..{end_bar}] {{\n  score {{\n    | {} |\n  }}\n}}\n",
        bar_tokens.join(" ")
    )
}

fn format_sketch_pitch(note: &SketchNoteAtom, space: SketchCoordinateSpace) -> String {
    match space {
        SketchCoordinateSpace::Chromatic => midi_to_scientific(note.coordinate as i32),
        SketchCoordinateSpace::ChordDegree | SketchCoordinateSpace::ScaleDegree => {
            let acc = match note.accidental_semitones {
                1.. => "#",
                ..=-1 => "b",
                0 => "",
            };
            let deg = note.coordinate.max(1);
            format!("{acc}^{deg}")
        }
    }
}

fn midi_to_scientific(midi: i32) -> String {
    const NAMES: [&str; 12] = [
        "c", "c#", "d", "eb", "e", "f", "f#", "g", "ab", "a", "bb", "b",
    ];
    let pc = midi.rem_euclid(12) as usize;
    let oct = midi.div_euclid(12) - 1;
    format!("{}{}", NAMES[pc], oct)
}

fn format_duration_ticks(ticks: ScoreTick) -> String {
    let t = ticks.0;
    match t {
        x if x == CANONICAL_PPQ * 4 => "w".to_owned(),
        x if x == CANONICAL_PPQ * 3 => "h.".to_owned(),
        x if x == CANONICAL_PPQ * 2 => "h".to_owned(),
        x if x == (CANONICAL_PPQ * 3) / 2 => "q.".to_owned(),
        x if x == CANONICAL_PPQ => "q".to_owned(),
        x if x == (CANONICAL_PPQ * 3) / 4 => "e.".to_owned(),
        x if x == CANONICAL_PPQ / 2 => "e".to_owned(),
        x if x == CANONICAL_PPQ / 4 => "s".to_owned(),
        x if x == CANONICAL_PPQ / 3 => "q/3".to_owned(),
        _ => {
            // Rational fallback in quarter-beats
            let g = gcd(t.unsigned_abs(), CANONICAL_PPQ as u64);
            format!("{}/{}", t.unsigned_abs() / g, (CANONICAL_PPQ as u64) / g)
        }
    }
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

fn insert_or_replace_override(
    src: &str,
    section_id: &str,
    part_id: &str,
    start_bar: u32,
    end_bar: u32,
    new_block: &str,
) -> String {
    let parsed = parse("<lens>", src);
    for item in &parsed.file.items {
        if let Item::Override(ov) = item {
            let same_sec = ov.section.display_key() == section_id;
            let same_part = ov.part.name == part_id;
            let same_bars = ov
                .bars
                .as_ref()
                .is_some_and(|b| b.start_bar == start_bar && b.end_bar == end_bar);
            if same_sec && same_part && same_bars {
                // Replace the existing override CST span cleanly!
                let trimmed_new = new_block.trim_end_matches('\n');
                if let Ok(spliced) = splice_token_span(src, ov.span, trimmed_new) {
                    return spliced;
                }
            }
        }
    }
    let _ = SyntaxKind::OverrideDecl;
    let mut out = src.to_owned();
    if !out.ends_with('\n') && !out.is_empty() {
        out.push('\n');
    }
    if !out.ends_with("\n\n") && !out.is_empty() {
        out.push('\n');
    }
    out.push_str(new_block);
    out
}

fn sanitize_ident(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}
