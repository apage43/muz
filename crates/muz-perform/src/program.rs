use super::PerformedTone;
use muz_types::{CANONICAL_PPQ, FormSpine, ScoreTick};

#[derive(Clone, Copy, Debug)]
pub enum PerformOp {
    HumanizeTiming { max_seconds: f64, seed: u64 },
    HumanizeVelocity { max_delta: f32, seed: u64 },
    SwingEighths { ratio: f64 },
    GateScale { factor: f64 },
    AccentBarStart { boost: f32 },
    NeighborVelocitySmooth { weight: f32 },
    LoadVelocity { register: u8, neighbor_offset: i16 },
    MixVelocity { register: u8, weight: f32 },
}
#[derive(Debug, PartialEq, Eq)]
pub enum PerformError {
    NeighborOutOfRadius { neighbor_offset: i16, radius: u8 },
    InvalidOperand,
    InvalidRegister(u8),
    UninitializedRegister(u8),
}
pub struct PerformProgram {
    pub radius: u8,
    pub ops: Vec<PerformOp>,
}

fn noise(tone: &PerformedTone, seed: u64) -> f64 {
    let mut bits = (seed ^ tone.voicing_id.0.rotate_left(23) ^ tone.tone_id.0)
        .wrapping_add(0x9e3779b97f4a7c15);
    bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d049bb133111eb);
    ((bits ^ (bits >> 31)) >> 11) as f64 / (1u64 << 52) as f64 - 1.
}

impl PerformProgram {
    pub fn verify(&self) -> Result<(), PerformError> {
        let mut initialized = [false; 8];
        for &op in &self.ops {
            let offset = match op {
                PerformOp::NeighborVelocitySmooth { .. } => 1,
                PerformOp::LoadVelocity {
                    neighbor_offset, ..
                } => neighbor_offset,
                _ => 0,
            };
            if offset.unsigned_abs() > self.radius.into() {
                return Err(PerformError::NeighborOutOfRadius {
                    neighbor_offset: offset,
                    radius: self.radius,
                });
            }
            match op {
                PerformOp::LoadVelocity { register, .. } => {
                    *initialized
                        .get_mut(register as usize)
                        .ok_or(PerformError::InvalidRegister(register))? = true
                }
                PerformOp::MixVelocity { register, .. } => {
                    if !*initialized
                        .get(register as usize)
                        .ok_or(PerformError::InvalidRegister(register))?
                    {
                        return Err(PerformError::UninitializedRegister(register));
                    }
                }
                _ => {}
            }
            let valid = match op {
                PerformOp::HumanizeTiming { max_seconds: v, .. }
                | PerformOp::GateScale { factor: v } => v.is_finite() && v >= 0.,
                PerformOp::SwingEighths { ratio } => (0.0..=1.0).contains(&ratio),
                PerformOp::HumanizeVelocity { max_delta, .. } => {
                    max_delta.is_finite() && max_delta >= 0.
                }
                PerformOp::AccentBarStart { boost } => boost.is_finite(),
                PerformOp::NeighborVelocitySmooth { weight }
                | PerformOp::MixVelocity { weight, .. } => (0.0..=1.0).contains(&weight),
                PerformOp::LoadVelocity { .. } => true,
            };
            if !valid {
                return Err(PerformError::InvalidOperand);
            }
        }
        Ok(())
    }
    pub fn execute(
        &self,
        tones: &mut [PerformedTone],
        spine: &FormSpine,
    ) -> Result<(), PerformError> {
        self.verify()?;
        let prior: Vec<_> = if self.ops.iter().any(|op| {
            matches!(
                op,
                PerformOp::LoadVelocity { .. } | PerformOp::NeighborVelocitySmooth { .. }
            )
        }) {
            tones.iter().map(|t| t.velocity).collect()
        } else {
            Vec::new()
        };
        for (i, t) in tones.iter_mut().enumerate() {
            let mut registers = [0.0; 8];
            for &op in &self.ops {
                let tick = t.tick_span.start;
                match op {
                    PerformOp::HumanizeTiming { max_seconds, seed } => {
                        let shift = (max_seconds * noise(t, seed)).max(-t.onset.0);
                        t.onset.0 += shift;
                        t.release.0 += shift;
                    }
                    PerformOp::HumanizeVelocity { max_delta, seed } => {
                        t.velocity = (t.velocity + max_delta * noise(t, seed) as f32).clamp(0., 1.)
                    }
                    PerformOp::SwingEighths { ratio }
                        if tick.0.rem_euclid(CANONICAL_PPQ) == CANONICAL_PPQ / 2 =>
                    {
                        let swung = ScoreTick(
                            tick.0 - CANONICAL_PPQ / 2
                                + (CANONICAL_PPQ as f64 * ratio).round() as i64,
                        );
                        let shift =
                            spine.ticks_to_seconds(swung).0 - spine.ticks_to_seconds(tick).0;
                        t.onset.0 += shift;
                        t.release.0 += shift;
                    }
                    PerformOp::SwingEighths { .. } => {}
                    PerformOp::GateScale { factor } => {
                        t.release.0 = t.onset.0 + (t.release.0 - t.onset.0).max(0.) * factor
                    }
                    PerformOp::AccentBarStart { boost } => {
                        if spine.sections.iter().any(|s| {
                            tick >= s.span.start
                                && tick < s.span.end
                                && (tick.0 - s.span.start.0) % s.meter.bar_ticks().0 == 0
                        }) {
                            t.velocity = (t.velocity + boost).clamp(0., 1.);
                        }
                    }
                    PerformOp::NeighborVelocitySmooth { weight } => {
                        let neighbors = [i.checked_sub(1), Some(i + 1)];
                        let mut sum = 0.;
                        let mut count = 0;
                        for v in neighbors.into_iter().flatten().filter_map(|n| prior.get(n)) {
                            sum += v;
                            count += 1;
                        }
                        if count > 0 {
                            t.velocity += (sum / count as f32 - t.velocity) * weight;
                        }
                    }
                    PerformOp::LoadVelocity {
                        register,
                        neighbor_offset,
                    } => {
                        registers[register as usize] = i
                            .checked_add_signed(neighbor_offset as isize)
                            .and_then(|j| prior.get(j))
                            .copied()
                            .unwrap_or(prior[i]);
                    }
                    PerformOp::MixVelocity { register, weight } => {
                        t.velocity += (registers[register as usize] - t.velocity) * weight
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use muz_types::{DefId, Seconds, TickSpan};
    #[test]
    fn immutable_neighbor_window_and_register_validation() {
        let tone = PerformedTone {
            tone_id: DefId(0),
            voicing_id: DefId(1),
            tick_span: TickSpan::default(),
            onset: Seconds(1.),
            release: Seconds(2.),
            pitch_midi: 60.,
            velocity: 0.,
            tie_from: None,
            phones: vec![],
        };
        let mut tones = vec![tone; 4];
        tones[0].velocity = 1.;
        let copy = [
            PerformOp::LoadVelocity {
                register: 0,
                neighbor_offset: -1,
            },
            PerformOp::MixVelocity {
                register: 0,
                weight: 1.,
            },
        ];
        let program = PerformProgram {
            radius: 1,
            ops: copy.repeat(2),
        };
        program.execute(&mut tones, &FormSpine::default()).unwrap();
        assert_eq!(
            tones.iter().map(|t| t.velocity).collect::<Vec<_>>(),
            [1., 1., 0., 0.]
        );
        assert_eq!(
            PerformProgram {
                radius: 1,
                ops: vec![copy[1]]
            }
            .verify(),
            Err(PerformError::UninitializedRegister(0))
        );
        assert_eq!(
            PerformProgram {
                radius: 1,
                ops: vec![PerformOp::LoadVelocity {
                    register: 8,
                    neighbor_offset: 0
                }]
            }
            .verify(),
            Err(PerformError::InvalidRegister(8))
        );
    }
}
