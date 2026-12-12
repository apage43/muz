//! Parse once per written part. Only the physical index of a named string
//! depends on the instrument. Unrelated articulation names pass through.
use super::{ParsedStringArticulation, StringFamilyId, StringPlanRejection, StringPlanTarget};
use crate::PerformedTone;
use muz_score::TonePerformanceMeta;
use muz_types::{
    BowDirection, DefId, PitchClass, StringConstraint, StringContactZone, StringHarmonic,
    StringMuteState, StringStroke, StringTechnique, StringVibratoMode,
};
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct Markings(BTreeMap<DefId, Written>);

impl Markings {
    pub(crate) fn read(meta: &BTreeMap<DefId, TonePerformanceMeta>) -> Self {
        Self(
            meta.iter()
                .filter_map(|(&id, m)| Some((id, parse(m.articulation.as_deref()?))))
                .collect(),
        )
    }

    pub(crate) fn resolve(
        &self,
        tones: &[PerformedTone],
        target: StringPlanTarget,
    ) -> Result<Vec<ParsedStringArticulation>, StringPlanRejection> {
        tones
            .iter()
            .map(|tone| {
                let Some(written) = self.0.get(&tone.tone_id) else {
                    return Ok(Default::default());
                };
                if let Some((a, b)) = &written.parsed.conflict {
                    return Err(StringPlanRejection::ConflictingTechnique {
                        tone_id: tone.tone_id,
                        first: a.clone(),
                        second: b.clone(),
                    });
                }
                Ok(written.bind(target.family, target.low_extension))
            })
            .collect()
    }
}

#[derive(Default)]
struct Written {
    parsed: ParsedStringArticulation,
    named: Option<PitchClass>,
}

impl Written {
    fn bind(&self, family: StringFamilyId, extension: bool) -> ParsedStringArticulation {
        let mut out = self.parsed.clone();
        if let Some(pc) = self.named {
            let strings = family.string_pitch_classes(extension);
            if let Some(i) = strings.iter().position(|&p| p == pc.semitone()) {
                out.technique.string_constraint = StringConstraint::Required(i as u8);
            } else {
                out.unavailable_string = Some(pc);
            }
        }
        out
    }
}

/// Inspect an isolated articulation without performing a score.
pub fn parse_string_technique(
    raw: &str,
    family: StringFamilyId,
    low_extension: bool,
) -> ParsedStringArticulation {
    parse(raw).bind(family, low_extension)
}

// Preserve the first spelling to explain a clash. Equivalent aliases agree.
#[derive(Default)]
struct Choice<'a, T> {
    spelling: Option<&'a str>,
    value: T,
}
impl<'a, T: PartialEq> Choice<'a, T> {
    fn set(&mut self, token: &'a str, value: T) -> Option<(String, String)> {
        if let Some(first) = self.spelling {
            return (self.value != value).then(|| (first.into(), token.into()));
        }
        self.spelling = Some(token);
        self.value = value;
        None
    }
}

fn harmonic(arg: Option<&str>) -> StringHarmonic {
    let a = arg.unwrap_or("");
    if let Some(st) = a
        .strip_suffix("st")
        .and_then(|n| n.trim().parse::<u8>().ok())
    {
        StringHarmonic::Artificial(st.clamp(3, 7))
    } else if let Some(rest) = a.strip_prefix("artificial,") {
        StringHarmonic::Artificial(rest.trim().parse::<u8>().unwrap_or(5).clamp(3, 7))
    } else {
        StringHarmonic::Natural(a.parse::<u8>().unwrap_or(2).clamp(2, 8))
    }
}

fn parse(raw: &str) -> Written {
    use StringStroke::*;
    let mut stroke = Choice::default();
    let mut direction = Choice::default();
    let mut contact = Choice::default();
    let mut constraint = Choice::default();
    let mut touch = Choice::default();
    let mut vibrato = Choice::default();
    let mut mute = Choice::default();
    let mut invalid_subdivision = None;
    let mut conflict = None;
    for tok in raw.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        let lower = tok.to_ascii_lowercase();
        let (base, arg) = match lower.split_once('(') {
            Some((name, arg)) if arg.ends_with(')') => (name, Some(arg[..arg.len() - 1].trim())),
            _ => (lower.as_str(), None),
        };
        let mut play = |s| stroke.set(tok, (Some(s), None));
        let clash = match base {
            "legato" | "slur" => play(Legato),
            "detache" => play(Detache),
            "martele" => play(Martele),
            "marcato" | "accent" => play(Marcato),
            "staccato" | "stacc" => play(Staccato),
            "spiccato" | "spicc" => play(Spiccato),
            "sautille" => play(Sautille),
            "ricochet" => play(Ricochet(
                arg.and_then(|a| a.parse::<u8>().ok())
                    .unwrap_or(3)
                    .clamp(2, 8),
            )),
            "loure" | "portato" | "tenuto" => play(Loure),
            "tremolo" => match arg.filter(|s| !s.is_empty()).unwrap_or("0").parse::<u8>() {
                Ok(0) => play(TremoloUnmeasured),
                Ok(n @ 1..=64) => stroke.set(tok, (Some(TremoloMeasured), Some(n))),
                _ => {
                    invalid_subdivision = arg.map(str::to_owned);
                    play(TremoloMeasured)
                }
            },
            "col_legno" | "clb" => play(ColLegnoBattuto),
            "clt" => play(ColLegnoTratto),
            "pizz" | "pizzicato" => play(Pizzicato),
            "snap" | "snap_pizz" | "bartok" => play(SnapPizzicato),
            "lh_pizz" => play(LeftHandPizzicato),
            "down" | "down_bow" => direction.set(tok, BowDirection::Down),
            "up" | "up_bow" => direction.set(tok, BowDirection::Up),
            "retake" => direction.set(tok, BowDirection::Retake),
            "ord" | "ordinario" | "nat" => contact.set(tok, StringContactZone::Ordinario),
            "pont" | "sul_pont" | "ponticello" | "sul_ponticello" => {
                contact.set(tok, StringContactZone::SulPonticello)
            }
            "tasto" | "sul_tasto" => contact.set(tok, StringContactZone::SulTasto),
            "flautando" => contact.set(tok, StringContactZone::Flautando),
            "open" => constraint.set(tok, (StringConstraint::Open, None)),
            "stopped" => constraint.set(tok, (StringConstraint::Stopped, None)),
            "sul_c" | "sul_g" | "sul_d" | "sul_a" | "sul_e" => {
                let pc = match base {
                    "sul_c" => PitchClass::C,
                    "sul_g" => PitchClass::G,
                    "sul_d" => PitchClass::D,
                    "sul_a" => PitchClass::A,
                    _ => PitchClass::E,
                };
                constraint.set(tok, (StringConstraint::Auto, Some(pc)))
            }
            "harm" | "harmonic" => touch.set(tok, harmonic(arg)),
            "non_vib" | "senza_vib" => vibrato.set(tok, StringVibratoMode::Senza),
            "molto_vib" => vibrato.set(tok, StringVibratoMode::Molto),
            "vib" => vibrato.set(tok, StringVibratoMode::Auto),
            "sordino" | "con_sordino" => {
                let mass = arg
                    .and_then(|a| a.parse::<f32>().ok())
                    .filter(|g| g.is_finite() && *g > 0.0)
                    .map(|g| g.clamp(0.0, 15.0));
                mute.set(tok, (StringMuteState::On, mass))
            }
            "senza_sordino" | "senza_sord" => mute.set(tok, (StringMuteState::Off, None)),
            _ => None,
        };
        if clash.is_some() {
            conflict = clash;
            break;
        }
    }
    Written {
        named: constraint.value.1,
        parsed: ParsedStringArticulation {
            conflict,
            technique: StringTechnique {
                stroke: stroke.value.0,
                bow_dir: direction.value,
                contact_zone: contact.value,
                string_constraint: constraint.value.0,
                harmonic: touch.value,
                vibrato_mode: vibrato.value,
                mute: mute.value.0,
                ..Default::default()
            },
            measured_subdivision: stroke.value.1,
            invalid_subdivision,
            mute_grams: mute.value.1,
            unavailable_string: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_agree_but_each_control_has_one_value() {
        assert!(
            parse("up+up_bow+spicc+spiccato+pont+ponticello")
                .parsed
                .conflict
                .is_none()
        );
        for pair in [
            "pont+tasto",
            "harm(2)+harm(3)",
            "sordino+senza_sordino",
            "vib+non_vib",
            "tremolo(8)+tremolo(16)",
        ] {
            assert!(parse(pair).parsed.conflict.is_some(), "{pair}");
        }
    }
}
