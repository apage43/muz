//! Standard MIDI File reader. Parses a metrical SMF into note, controller and
//! pitch-bend events at canonical [`ScoreTick`] positions, as typed data;
//! [`crate::import_part`] writes one track of it as a part of a piece.
//!
//! Reads what [`crate::export_smf`] writes: the High Resolution
//! Velocity Prefix (CC 88) and the pitch-bend range set with RPN 0.

use crate::smf::HIRES_VELOCITY_CC;
use midly::{MetaMessage, MidiMessage, Smf, Timing, TrackEventKind};
use muz_types::{CANONICAL_PPQ, ScoreTick};
use std::{collections::BTreeMap, fmt, path::Path};

/// A parsed file. Positions are canonical ticks from the start of the file.
#[derive(Clone, Debug, PartialEq)]
pub struct SmfImport {
    /// SMF format: 0 (single track), 1 (parallel) or 2 (independent sequences).
    pub format: u8,
    pub ticks_per_beat: u16,
    pub tempo: Vec<SmfTempo>,
    pub meters: Vec<SmfMeter>,
    pub tracks: Vec<SmfTrack>,
    /// Conditions the caller should surface; the data above is still complete.
    pub issues: Vec<SmfReadIssue>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmfTempo {
    pub at: ScoreTick,
    pub micros_per_beat: u32,
}

impl SmfTempo {
    pub fn bpm(&self) -> f64 {
        60e6 / f64::from(self.micros_per_beat)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmfMeter {
    pub at: ScoreTick,
    pub beats: u8,
    pub unit: u16,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SmfTrack {
    /// Position of the track chunk in the file.
    pub index: usize,
    pub name: Option<String>,
    /// Sorted by `(start, key)`.
    pub notes: Vec<SmfNote>,
    /// Controllers in file order, except CC 88, which is read as the High
    /// Resolution Velocity Prefix of the following note-on.
    pub controls: Vec<SmfControl>,
    pub pitch_bends: Vec<SmfPitchBend>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmfNote {
    pub channel: u8,
    pub key: u8,
    /// `0.0..=1.0`: 7-bit `v / 127`, or 14-bit `/ 16383` after a CC 88 prefix.
    pub velocity: f32,
    pub start: ScoreTick,
    pub end: ScoreTick,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmfControl {
    pub at: ScoreTick,
    pub channel: u8,
    pub cc: u8,
    /// `value / 127`.
    pub value: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmfPitchBend {
    pub at: ScoreTick,
    pub channel: u8,
    /// Scaled by the channel's RPN 0 range (2 semitones until set).
    pub semitones: f32,
}

/// A recoverable condition found while reading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SmfReadIssue {
    /// `count` positions in the track are not whole canonical ticks at this
    /// file's resolution and were rounded; `first` is the first such SMF tick.
    InexactTicks {
        track: usize,
        first: u64,
        count: usize,
    },
    /// A note-on with no matching note-off; it is closed at the end of the track.
    UnterminatedNote {
        track: usize,
        channel: u8,
        key: u8,
        start: ScoreTick,
    },
    /// A note-off with no sounding note of that key; ignored.
    OrphanNoteOff {
        track: usize,
        channel: u8,
        key: u8,
        at: ScoreTick,
    },
    /// A note-on for a key already sounding on the channel; offs pair first-in,
    /// first-out.
    OverlappingSameKey {
        track: usize,
        channel: u8,
        key: u8,
        at: ScoreTick,
    },
}

#[derive(Debug)]
pub enum SmfReadError {
    Io(std::io::Error),
    /// The bytes are not a well-formed SMF.
    Malformed(midly::Error),
    /// SMPTE timecode timing has no beat grid to place ticks on.
    TimecodeTiming,
    /// A metrical header with zero ticks per beat.
    ZeroResolution,
}

impl fmt::Display for SmfReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Malformed(e) => write!(f, "malformed MIDI file: {e}"),
            Self::TimecodeTiming => {
                f.write_str("MIDI file uses SMPTE timecode timing, which has no beat grid")
            }
            Self::ZeroResolution => f.write_str("MIDI file header specifies zero ticks per beat"),
        }
    }
}

impl std::error::Error for SmfReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Malformed(e) => Some(e),
            _ => None,
        }
    }
}

pub fn read_smf_file(path: &Path) -> Result<SmfImport, SmfReadError> {
    read_smf(&std::fs::read(path).map_err(SmfReadError::Io)?)
}

/// Converts file ticks to canonical ticks, counting inexact conversions.
struct Clock {
    ticks_per_beat: i64,
    inexact: Option<(u64, usize)>,
}

impl Clock {
    fn at(&mut self, tick: u64) -> ScoreTick {
        let scaled = i128::from(tick) * i128::from(CANONICAL_PPQ);
        let tpb = i128::from(self.ticks_per_beat);
        if scaled % tpb != 0 {
            let entry = self.inexact.get_or_insert((tick, 0));
            entry.1 += 1;
        }
        let rounded = (scaled + tpb / 2) / tpb;
        ScoreTick(i64::try_from(rounded).unwrap_or(i64::MAX))
    }
}

/// Per-channel controller state that changes how later events read.
#[derive(Clone, Copy)]
struct ChannelState {
    velocity_lsb: Option<u8>,
    rpn: (u8, u8),
    bend_range: f32,
}

impl Default for ChannelState {
    fn default() -> Self {
        Self {
            velocity_lsb: None,
            rpn: (127, 127),
            bend_range: 2.0,
        }
    }
}

pub fn read_smf(bytes: &[u8]) -> Result<SmfImport, SmfReadError> {
    let smf = Smf::parse(bytes).map_err(SmfReadError::Malformed)?;
    let ticks_per_beat = match smf.header.timing {
        Timing::Metrical(tpb) => tpb.as_int(),
        Timing::Timecode(..) => return Err(SmfReadError::TimecodeTiming),
    };
    if ticks_per_beat == 0 {
        return Err(SmfReadError::ZeroResolution);
    }
    let format = match smf.header.format {
        midly::Format::SingleTrack => 0,
        midly::Format::Parallel => 1,
        midly::Format::Sequential => 2,
    };

    let mut import = SmfImport {
        format,
        ticks_per_beat,
        tempo: Vec::new(),
        meters: Vec::new(),
        tracks: Vec::new(),
        issues: Vec::new(),
    };
    for (index, events) in smf.tracks.iter().enumerate() {
        let mut clock = Clock {
            ticks_per_beat: i64::from(ticks_per_beat),
            inexact: None,
        };
        let mut track = SmfTrack {
            index,
            ..SmfTrack::default()
        };
        let mut channels = [ChannelState::default(); 16];
        // `(channel, key) -> [(start, velocity)]`, oldest first.
        let mut sounding: BTreeMap<(u8, u8), Vec<(ScoreTick, f32)>> = BTreeMap::new();
        let mut now: u64 = 0;
        let mut last_at = ScoreTick::ZERO;
        for event in events {
            now += u64::from(event.delta.as_int());
            let at = clock.at(now);
            last_at = at;
            match event.kind {
                TrackEventKind::Meta(MetaMessage::TrackName(name)) if track.name.is_none() => {
                    track.name = Some(String::from_utf8_lossy(name).into_owned());
                }
                TrackEventKind::Meta(MetaMessage::Tempo(micros)) => {
                    import.tempo.push(SmfTempo {
                        at,
                        micros_per_beat: micros.as_int(),
                    });
                }
                TrackEventKind::Meta(MetaMessage::TimeSignature(beats, unit_log2, _, _)) => {
                    import.meters.push(SmfMeter {
                        at,
                        beats,
                        unit: 1_u16.checked_shl(u32::from(unit_log2)).unwrap_or(0),
                    });
                }
                TrackEventKind::Midi { channel, message } => {
                    let channel = channel.as_int();
                    let state = &mut channels[usize::from(channel)];
                    match message {
                        MidiMessage::NoteOn { key, vel } if vel.as_int() > 0 => {
                            let msb = vel.as_int();
                            let velocity = match state.velocity_lsb.take() {
                                Some(lsb) => {
                                    f32::from(u16::from(msb) << 7 | u16::from(lsb)) / 16_383.0
                                }
                                None => f32::from(msb) / 127.0,
                            };
                            let key = key.as_int();
                            let open = sounding.entry((channel, key)).or_default();
                            if !open.is_empty() {
                                import.issues.push(SmfReadIssue::OverlappingSameKey {
                                    track: index,
                                    channel,
                                    key,
                                    at,
                                });
                            }
                            open.push((at, velocity));
                        }
                        MidiMessage::NoteOn { key, .. } | MidiMessage::NoteOff { key, .. } => {
                            let key = key.as_int();
                            let open = sounding.entry((channel, key)).or_default();
                            if open.is_empty() {
                                import.issues.push(SmfReadIssue::OrphanNoteOff {
                                    track: index,
                                    channel,
                                    key,
                                    at,
                                });
                            } else {
                                let (start, velocity) = open.remove(0);
                                track.notes.push(SmfNote {
                                    channel,
                                    key,
                                    velocity,
                                    start,
                                    end: at,
                                });
                            }
                        }
                        MidiMessage::Controller { controller, value } => {
                            let (cc, value) = (controller.as_int(), value.as_int());
                            match cc {
                                HIRES_VELOCITY_CC => {
                                    // Part of the next note's velocity, not a control.
                                    state.velocity_lsb = Some(value);
                                    continue;
                                }
                                101 => state.rpn.0 = value,
                                100 => state.rpn.1 = value,
                                6 if state.rpn == (0, 0) => state.bend_range = f32::from(value),
                                38 if state.rpn == (0, 0) => {
                                    state.bend_range =
                                        state.bend_range.trunc() + f32::from(value) / 100.0;
                                }
                                _ => {}
                            }
                            track.controls.push(SmfControl {
                                at,
                                channel,
                                cc,
                                value: f32::from(value) / 127.0,
                            });
                        }
                        MidiMessage::PitchBend { bend } => {
                            track.pitch_bends.push(SmfPitchBend {
                                at,
                                channel,
                                semitones: (f32::from(bend.0.as_int()) - 8192.0) / 8192.0
                                    * state.bend_range,
                            });
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        let end = last_at;
        for ((channel, key), open) in sounding {
            for (start, velocity) in open {
                import.issues.push(SmfReadIssue::UnterminatedNote {
                    track: index,
                    channel,
                    key,
                    start,
                });
                track.notes.push(SmfNote {
                    channel,
                    key,
                    velocity,
                    start,
                    end,
                });
            }
        }
        if let Some((first, count)) = clock.inexact {
            import.issues.push(SmfReadIssue::InexactTicks {
                track: index,
                first,
                count,
            });
        }
        track.notes.sort_by_key(|n| (n.start, n.key, n.end));
        import.tracks.push(track);
    }
    import.tempo.sort_by_key(|t| t.at);
    import.meters.sort_by_key(|m| m.at);
    Ok(import)
}
