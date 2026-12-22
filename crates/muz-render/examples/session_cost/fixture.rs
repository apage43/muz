//! Deterministic scores. The long fixture has 48 tracks and exactly four
//! minutes of music. The other fixtures accelerate over their last two bars. The
//! generated fixture is the 8-track one plus phrases built and checked by functions.
use std::{fmt::Write as _, path::Path};

use anyhow::{Result, ensure};
use muz_render::{
    PrepareOptions, PreparedRender, ensure_renderable_topology,
    testing::{FakePlugin, fake_plugin_loader},
};
use muz_score::CompiledWorkspace;
use muz_types::DeviceCategory;

pub const RATE: u32 = 48_000;

#[derive(Debug, Copy, Clone)]
pub enum Edit {
    Base,
    Comment,
    Note,
    Table,
    Tempo,
}

impl Edit {
    pub const CHANGES: [Self; 4] = [Self::Comment, Self::Note, Self::Table, Self::Tempo];
}

#[derive(Clone, Copy)]
pub struct Fixture {
    pub tracks: usize,
    pub long: bool,
    pub generated: bool,
}

/// Phrases built note by note and checked note by note, as large scores are. Evaluating
/// these functions is nearly all the time this fixture takes to compile.
const GENERATED: &str = r#"
let scale = [60, 64, 67, 69, 74, 71, 65]
let phrase_bars = 48
fn noise(a, b, seed) {
  let x = sin(a * 12.9898 + b * 78.233 + seed * 37.719) * 43758.5453
  x - floor(x)
}
fn line(voice) = seq(map(range(phrase_bars), fn(bar) =>
  seq(map(range(8), fn(step) => note(scale[(voice + bar + step) % len(scale)], 0.5beats)))))
fn humanize_line(pat, seed) = from_notes(
  map(notes(pat), fn(n) => merge(n, { velocity: 0.7 + 0.1 * noise(n.at / 1beats, n.pitch, seed) })),
  span(pat))
fn silent_in(pat, lo, hi) =
  len(filter(notes(pat), fn(n) => (n.at + n.dur * n.gate) > lo && n.at < hi)) == 0
fn in_section(pat, name) {
  let start = at(name, 1, 1)
  let end = start + section(name).span
  len(filter(notes(pat), fn(n) => n.at >= start && n.at < end))
}
fn bump(width) = map(range(33), fn(i) => {
  let x = i / 16.0 - 1.0
  [x, exp(0 - x * x / width)]
})
patch bumped(width: Float = 0.5, level: Float = 1.0) : Instrument {
  let t = bump(width)
  out stereo(shape(osc.sine(note.freq), t) * level)
}
"#;

impl Fixture {
    pub fn named(name: &str) -> Result<Self> {
        let (long, generated) = (name == "long", name == "generated");
        let tracks = match name {
            "long" => 48,
            "generated" => 8,
            _ => name.parse()?,
        };
        ensure!(
            matches!(tracks, 8 | 24 | 48),
            "expected 8, 24, 48, long or generated"
        );
        Ok(Self {
            tracks,
            long,
            generated,
        })
    }

    pub fn score(&self, edit: Edit) -> String {
        let mut src = String::from("piece session_cost\nmeter 4/4\ntail 0s\n");
        let bpm = if matches!(edit, Edit::Tempo) {
            112
        } else {
            120
        };
        let bars = if self.long { 120 } else { 8 };
        if self.long {
            writeln!(src, "tempo {bpm}bpm\nform main:{bars}").unwrap();
        } else {
            writeln!(
                src,
                "tempo {bpm}bpm, lift#1: ramp({bpm}bpm -> 144bpm)\nform start:6 lift:2"
            )
            .unwrap();
        }
        if matches!(edit, Edit::Comment) {
            src.push_str("// Editorial change before every declaration\n");
        }
        let gain = if matches!(edit, Edit::Table) {
            0.6
        } else {
            0.4
        };
        writeln!(src,"patch shaped() : Instrument {{\n  let t = [[-1.0, -0.4], [1.0, {gain}]]\n  out stereo(shape(osc.sine(note.freq), t))\n}}").unwrap();
        let notes = ["c4", "e4", "g4", "a4", "d5", "b4", "f4"];
        // One shared part goes to a patch and a sampled layer.
        for i in 0..self.tracks - 1 {
            write!(src, "part voice_{i} : Mono {{\n  score {{ |").unwrap();
            for bar in 0..bars {
                let note = notes[(i + bar) % notes.len()];
                if i == self.tracks - 2 && bar == bars - 1 {
                    src.push_str(if matches!(edit, Edit::Note) {
                        " d4:w |"
                    } else {
                        " c4:w |"
                    });
                } else if self.long && i == 1 && bar > 0 {
                    src.push_str(" r:w |");
                } else if i <= 1 || self.long {
                    write!(src, " {note}:w |").unwrap();
                } else {
                    for j in 0..8 {
                        write!(src, " {}:e", notes[(i + bar + j) % notes.len()]).unwrap();
                    }
                    src.push_str(" |");
                }
            }
            src.push_str(" }\n}\n");
        }
        src.push_str("bus group = [fx.gain()] -> master\n");
        for i in 0..self.tracks {
            let patch = match i {
                1 => r#"sampler.zones([{ path: "tone.wav", keys: [0, 127], root: 60 }])"#,
                2 => "synth.string_instrument()",
                _ => "shaped()",
            };
            let part = i.saturating_sub(1);
            let route = if i % 2 == 0 { "group" } else { "master" };
            writeln!(
                src,
                "track layer_{i} = voice_{part} -> {patch} -> [fx.gain()] -> {route} @ -36dB"
            )
            .unwrap();
        }
        if self.generated {
            src.push_str(GENERATED);
            for voice in 0..6 {
                writeln!(
                    src,
                    "let phrase_{voice} = humanize_line(line({voice}), {voice})"
                )
                .unwrap();
                writeln!(src, "check span(phrase_{voice}) == phrase_bars * 4beats").unwrap();
                writeln!(src, "check in_section(phrase_{voice}, \"lift\") == 16").unwrap();
                for bar in 48..56 {
                    writeln!(
                        src,
                        "check silent_in(phrase_{voice}, {}beats, {}beats)",
                        bar * 4,
                        (bar + 1) * 4
                    )
                    .unwrap();
                }
            }
        }
        src.push_str("check master: true_peak(< -1dBTP)\n");
        src
    }
}

pub fn sample(dir: &Path) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut wav = hound::WavWriter::create(dir.join("tone.wav"), spec)?;
    // A periodic triangle with an integer envelope, identical on all hosts.
    for i in 0..(4 * RATE as i32) {
        let value = ((i % 192 - 96).abs() - 48) * 300;
        wav.write_sample(
            (i64::from(value) * i64::from(4 * RATE as i32 - i) / i64::from(4 * RATE as i32)) as i16,
        )?;
    }
    wav.finalize()?;
    Ok(())
}

pub fn prepare(ws: &CompiledWorkspace, offline: bool) -> Result<PreparedRender> {
    let mut topology = ensure_renderable_topology(ws);
    const BUNDLE: &str = "test.session_cost.delay";
    let plugin = FakePlugin::register(BUNDLE, 64);
    let node = topology.tracks[0].insert_nodes[0];
    let insert = topology
        .devices
        .iter_mut()
        .find(|dev| dev.node_id == node)
        .unwrap();
    insert.spec.category = DeviceCategory::ExternalPlugin;
    insert.plugin_bundle_id = Some(BUNDLE.into());
    let render = PreparedRender::prepare(
        ws,
        topology,
        &PrepareOptions {
            offline,
            sample_rate: RATE,
            plugin_loader: Some(fake_plugin_loader),
            ..Default::default()
        },
    )?;
    ensure!(plugin.activations() > 0, "delay insert was bypassed");
    Ok(render)
}
