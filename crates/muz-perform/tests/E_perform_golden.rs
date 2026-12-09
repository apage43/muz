//! Pins the performed output of every `with` modifier, alone and in combination, to a
//! golden file. The performance program can be restructured freely as long as these stay
//! byte-identical.
//!
//! Ids in the compiled-piece section are renumbered, and the piece avoids `humanize` (whose
//! noise is keyed by ids), so a change in how the compiler numbers notes does not move it.
//!
//! To accept a deliberate change, run with `MZ_BLESS_GOLDEN=1` and review the diff of
//! `tests/E_perform_golden.txt`.
#![allow(non_snake_case)]

use muz_perform::{PerformedPart, PerformedTone, apply_part_performance, lower_part_performed};
use muz_score::{ModifierScope, PartPerformanceData, PerformModifier, compile_source_str};
use muz_types::{
    CANONICAL_PPQ, DefId, FormSpine, Meter, ScoreTick, Seconds, SectionSpine, TempoCurve, TickSpan,
    TieFrom,
};
use std::fmt::Write as _;

const BEAT: i64 = CANONICAL_PPQ;

/// Two sections: two bars of 4/4 at 120 bpm with one 7/8 bar between them, then two bars
/// of 3/4 at 90 bpm.
fn spine() -> FormSpine {
    let seven_eight = 7 * BEAT / 2;
    let a_end = 8 * BEAT + seven_eight;
    FormSpine {
        sections: vec![
            SectionSpine {
                id: "a".into(),
                span: TickSpan {
                    start: ScoreTick(0),
                    end: ScoreTick(a_end),
                },
                meter: Meter { beats: 4, unit: 4 },
                tempo: TempoCurve::ConstantBpm(120.0),
                harmony: Vec::new(),
                meter_changes: vec![
                    (ScoreTick(4 * BEAT), Meter { beats: 7, unit: 8 }),
                    (
                        ScoreTick(4 * BEAT + seven_eight),
                        Meter { beats: 4, unit: 4 },
                    ),
                ],
            },
            SectionSpine {
                id: "b".into(),
                span: TickSpan {
                    start: ScoreTick(a_end),
                    end: ScoreTick(a_end + 6 * BEAT),
                },
                meter: Meter { beats: 3, unit: 4 },
                tempo: TempoCurve::ConstantBpm(90.0),
                harmony: Vec::new(),
                meter_changes: Vec::new(),
            },
        ],
        ..Default::default()
    }
}

/// A line with a chord, a tie, rests, off-beat eighths and notes in both sections.
fn tones(spine: &FormSpine) -> Vec<PerformedTone> {
    // (id, voicing, start in eighths, length in eighths, gate, pitch, velocity, tied from)
    #[allow(clippy::type_complexity)] // a literal table of test rows
    let notes: &[(u64, u64, i64, i64, f64, f64, f32, Option<u64>)] = &[
        (1, 101, 0, 2, 0.9, 60.0, 0.8, None),
        (2, 101, 0, 2, 0.9, 64.0, 0.7, None),
        (3, 101, 0, 2, 0.9, 67.0, 0.75, None),
        (4, 102, 2, 1, 0.95, 62.0, 0.6, None),
        (5, 103, 3, 1, 0.95, 64.0, 0.9, None),
        (6, 104, 4, 2, 1.0, 65.0, 0.5, None),
        (7, 105, 6, 2, 1.0, 66.0, 0.55, Some(6)),
        // A rest of one eighth, then the 7/8 bar.
        (8, 106, 9, 1, 0.8, 67.0, 0.85, None),
        (9, 107, 10, 3, 0.8, 69.0, 0.65, None),
        (10, 108, 13, 2, 0.92, 71.0, 0.7, None),
        (11, 109, 15, 4, 0.92, 72.0, 1.0, None),
        (12, 110, 19, 1, 0.5, 74.0, 0.4, None),
        (13, 111, 20, 1, 0.5, 76.0, 0.45, None),
        (14, 112, 22, 3, 0.9, 77.0, 0.6, None),
        // Section b (starts at eighth 23).
        (15, 113, 23, 2, 0.9, 60.0, 0.8, None),
        (16, 113, 23, 2, 0.9, 55.0, 0.8, None),
        (17, 114, 25, 1, 0.9, 62.0, 0.7, None),
        (18, 115, 26, 1, 0.9, 64.0, 0.75, None),
        (19, 116, 28, 4, 0.9, 65.0, 0.9, None),
        (20, 117, 33, 2, 1.0, 67.0, 0.95, None),
    ];
    let eighth = BEAT / 2;
    notes
        .iter()
        .map(|&(id, voicing, start, len, gate, pitch, velocity, tie)| {
            let start = ScoreTick(start * eighth);
            let end = ScoreTick(start.0 + len * eighth);
            let gated = ScoreTick(start.0 + (len as f64 * eighth as f64 * gate).round() as i64);
            PerformedTone {
                tone_id: DefId(id),
                voicing_id: DefId(voicing),
                tick_span: TickSpan { start, end },
                onset: spine.ticks_to_seconds(start),
                release: spine.ticks_to_seconds(gated),
                pitch_midi: pitch,
                velocity,
                tie_from: tie.map(|prev| TieFrom {
                    prev_tone: DefId(prev),
                    glide: Seconds(0.02),
                }),
                phones: Vec::new(),
                lyric: String::new(),
            }
        })
        .collect()
}

fn humanize() -> PerformModifier {
    PerformModifier::Humanize {
        timing_s: 0.012,
        velocity: 0.1,
        seed: 3,
    }
}
fn swing() -> PerformModifier {
    PerformModifier::Swing {
        ratio: 0.66,
        grid_beats: 0.5,
        anchor: muz_score::SwingAnchor::Bar,
        phase_beats: 0.0,
    }
}
fn groove() -> PerformModifier {
    PerformModifier::Groove {
        timing_offsets_s: vec![0.01, -0.005, 0.02],
        velocity_scales: vec![1.0, 0.8, 1.1],
        grid_beats: 0.5,
    }
}
fn long_groove() -> PerformModifier {
    PerformModifier::Groove {
        timing_offsets_s: (0..11).map(|i| f64::from(i) * 0.002 - 0.004).collect(),
        velocity_scales: vec![0.9, 1.05],
        grid_beats: 0.5,
    }
}
fn displace() -> PerformModifier {
    PerformModifier::Displace { offset_s: 0.007 }
}
fn rubato() -> PerformModifier {
    PerformModifier::Rubato {
        amount_s: 0.03,
        period_beats: 4.0,
    }
}
fn accent() -> PerformModifier {
    PerformModifier::AccentBarStart { boost: 0.15 }
}
fn dynamics() -> PerformModifier {
    PerformModifier::Dynamics {
        start_scale: 0.4,
        end_scale: 1.1,
    }
}
fn flam() -> PerformModifier {
    PerformModifier::Flam {
        grace_offset_s: 0.03,
        velocity_scale: 0.5,
    }
}
fn roll() -> PerformModifier {
    PerformModifier::Roll {
        subdivisions: 3,
        start_vel_scale: 0.6,
        end_vel_scale: 1.0,
    }
}
fn releases() -> PerformModifier {
    PerformModifier::Releases {
        release_pitch_offset: 12.0,
        velocity_scale: 0.4,
        duration_s: 0.1,
    }
}
fn slur() -> PerformModifier {
    PerformModifier::Slur { glide_s: 0.04 }
}
fn pedal() -> PerformModifier {
    PerformModifier::Pedal {
        cc: 64,
        re_pedal_gap_s: 0.05,
        half_pedal: 0.8,
    }
}
fn vibrato() -> PerformModifier {
    PerformModifier::Vibrato {
        rate_hz: 5.5,
        depth_cents: 30.0,
        delay_s: 0.1,
    }
}

fn write_tones(out: &mut String, tones: &[PerformedTone]) {
    for t in tones {
        writeln!(
            out,
            "  tone {} v{} [{}..{}] on={:?} off={:?} p={:?} vel={:?} tie={:?}",
            t.tone_id.0,
            t.voicing_id.0,
            t.tick_span.start.0,
            t.tick_span.end.0,
            t.onset.0,
            t.release.0,
            t.pitch_midi,
            t.velocity,
            t.tie_from.map(|tie| (tie.prev_tone.0, tie.glide.0)),
        )
        .unwrap();
    }
}

fn run_case(out: &mut String, name: &str, perf: &PartPerformanceData) {
    let spine = spine();
    let mut tones = tones(&spine);
    writeln!(out, "case {name}").unwrap();
    match apply_part_performance(&mut tones, perf, "lead", &spine) {
        Ok(outcome) => {
            write_tones(out, &tones);
            for (at, kind) in &outcome.extra_gestures {
                writeln!(out, "  gesture {:?} {kind:?}", at.0).unwrap();
            }
            for w in &outcome.warnings {
                writeln!(out, "  warning {:?}", w.cause()).unwrap();
            }
        }
        Err(e) => writeln!(out, "  error {e:?}").unwrap(),
    }
}

/// Writes a compiled part with its ids renumbered in order of appearance, so the pin does not
/// depend on how the compiler numbers notes (only on which notes share an id).
fn write_part(out: &mut String, name: &str, part: &PerformedPart) {
    writeln!(out, "part {name}").unwrap();
    let mut seen = std::collections::BTreeMap::new();
    let mut canon = |id: DefId| {
        let next = seen.len() as u64;
        DefId(*seen.entry(id).or_insert(next))
    };
    let tones: Vec<PerformedTone> = part
        .tones
        .iter()
        .map(|t| PerformedTone {
            tone_id: canon(t.tone_id),
            voicing_id: canon(t.voicing_id),
            tie_from: t.tie_from.map(|tie| TieFrom {
                prev_tone: canon(tie.prev_tone),
                ..tie
            }),
            ..t.clone()
        })
        .collect();
    write_tones(out, &tones);
    writeln!(out, "  allocations {:?}", part.allocations).unwrap();
    for (at, kind) in &part.extra_gestures {
        writeln!(out, "  gesture {:?} {kind:?}", at.0).unwrap();
    }
    for w in &part.warnings {
        let w = match *w.cause() {
            muz_perform::PerformWarning::ClampedAtStart {
                modifier, lost_s, ..
            } => {
                format!("clamped {modifier} {lost_s:?}")
            }
            muz_perform::PerformWarning::VoiceStolen { at_s, .. } => format!("stolen {at_s:?}"),
            muz_perform::PerformWarning::PastEnd { ref notes, .. } => {
                format!("past end {}", notes.len())
            }
            muz_perform::PerformWarning::InClause { .. } => unreachable!("cause"),
            muz_perform::PerformWarning::StringPlan { ref warning, .. } => {
                format!("string_plan {warning:?}")
            }
            muz_perform::PerformWarning::StackedVibrato { count, .. } => {
                format!("stacked_vibrato {count}")
            }
            muz_perform::PerformWarning::SamePitchOverlap { at_s, .. } => {
                format!("same_pitch_overlap {at_s:?}")
            }
        };
        writeln!(out, "  warning {w}").unwrap();
    }
}

fn wide(modifiers: Vec<PerformModifier>) -> PartPerformanceData {
    PartPerformanceData {
        modifiers,
        ..Default::default()
    }
}

const PIECE: &str = r#"piece golden
meter 4/4, b: 3/4
tempo 120bpm
form a:2 b:1 a:2
part lead in a : Poly {
  score { | c4:e d4:e e4:q [c4 e4 g4]:h | g4:e. a4:s b4:q r:q c5:q | }
  with swing(62%), accent_bar_start(10%), displace(3ms)
}
part lead in b : Poly {
  score { | e4:q f4:q g4:q | }
  with releases(12, 40%, 90ms), slur(30ms), vibrato(5Hz, 20c, 120ms)
}
part keys in a : Poly {
  score { | [c3 e3 g3]:h [d3 f3 a3]:h | [e3 g3 b3]:q r:q [c3 e3 g3]:h | }
  with pedal(30ms, 90%), dynamics(0.5, 1.0), flam(20ms, 50%)
}
part keys in b : Poly {
  score { | c3:q d3:q e3:q | }
  with roll(3, 50%, 100%), groove([5ms, -3ms, 8ms], [100%, 85%], 0.5), displace(4ms), rubato(20ms, 3)
}
"#;

fn render() -> String {
    let mut out = String::new();
    let singles: Vec<(&str, PerformModifier)> = vec![
        ("humanize", humanize()),
        ("swing", swing()),
        ("groove", groove()),
        ("long_groove", long_groove()),
        ("displace", displace()),
        ("rubato", rubato()),
        ("accent_bar_start", accent()),
        ("dynamics", dynamics()),
        ("flam", flam()),
        ("roll", roll()),
        ("releases", releases()),
        ("slur", slur()),
        ("pedal", pedal()),
        ("vibrato", vibrato()),
    ];
    for (name, m) in singles {
        run_case(&mut out, name, &wide(vec![m]));
    }
    let combos: Vec<(&str, Vec<PerformModifier>)> = vec![
        ("humanize_flam_swing", vec![humanize(), flam(), swing()]),
        ("flam_humanize", vec![flam(), humanize()]),
        ("releases_slur_pedal", vec![releases(), slur(), pedal()]),
        ("roll_dynamics_vibrato", vec![roll(), dynamics(), vibrato()]),
        ("displace_groove", vec![displace(), groove()]),
        ("groove_displace", vec![groove(), displace()]),
        ("dynamics_humanize", vec![dynamics(), humanize()]),
        ("humanize_dynamics", vec![humanize(), dynamics()]),
        ("roll_flam", vec![roll(), flam()]),
        ("flam_roll", vec![flam(), roll()]),
        ("slur_humanize_rubato", vec![slur(), humanize(), rubato()]),
        ("vibrato_vibrato", vec![vibrato(), vibrato()]),
        (
            "everything",
            vec![
                humanize(),
                swing(),
                accent(),
                groove(),
                displace(),
                rubato(),
                dynamics(),
                flam(),
                roll(),
                releases(),
                slur(),
                pedal(),
                vibrato(),
            ],
        ),
    ];
    for (name, modifiers) in combos {
        run_case(&mut out, name, &wide(modifiers));
    }

    // Two scopes and part-wide modifiers on top.
    let scoped = PartPerformanceData {
        modifiers: vec![dynamics(), humanize()],
        scopes: vec![
            ModifierScope {
                span: TickSpan::default(),
                tones: (1..=7).map(DefId).collect(),
                modifiers: vec![flam(), swing()],
                ..Default::default()
            },
            ModifierScope {
                span: TickSpan::default(),
                tones: (15..=20).map(DefId).collect(),
                modifiers: vec![releases(), slur(), pedal()],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    run_case(&mut out, "scoped", &scoped);

    // The whole pipeline from source: compiler scopes, lowering, voice allocation.
    let ws = compile_source_str("golden.mz", PIECE).unwrap_or_else(|d| panic!("{d:#?}"));
    for (part_id, part) in &ws.parts {
        let performed =
            lower_part_performed(part, ws.part_performance.get(part_id), &ws.topology.spine)
                .unwrap();
        write_part(&mut out, part_id, &performed);
    }
    out
}

#[test]
fn every_modifier_performs_exactly_as_pinned() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/E_perform_golden.txt");
    let actual = render();
    if std::env::var_os("MZ_BLESS_GOLDEN").is_some() {
        std::fs::write(path, &actual).unwrap();
        return;
    }
    let expected =
        std::fs::read_to_string(path).expect("golden file; bless with MZ_BLESS_GOLDEN=1");
    if actual != expected {
        let first = actual
            .lines()
            .zip(expected.lines())
            .position(|(a, e)| a != e)
            .unwrap_or(actual.lines().count().min(expected.lines().count()));
        panic!(
            "performed output changed at line {}:\n  expected: {}\n  actual:   {}",
            first + 1,
            expected.lines().nth(first).unwrap_or("<end>"),
            actual.lines().nth(first).unwrap_or("<end>"),
        );
    }
}
