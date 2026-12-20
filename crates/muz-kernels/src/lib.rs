//! Native DSP instruments and effects (`StudioSynth`, `Sampler`, native SFZ,
//! lexical-`node` `voice_patch` interpreter & Cranelift `patch_jit`, waveguides,
//! convolution, dynamics, EQ, reverb, delay) implementing `muz_rt::AudioKernel`.

use muz_rt::{AudioBlock, AudioKernel, ProcessStatus, SnapshotBlob, SnapshotError};
use muz_types::{GestureEvent, NodeId, RenderHorizon, TransportSlice};

pub struct GainKernel {
    node_id: NodeId,
    linear_gain: f32,
    initial: f32,
    ramp: processor::Ramp,
}

impl GainKernel {
    pub const fn new(node_id: NodeId, linear_gain: f32) -> Self {
        Self {
            node_id,
            linear_gain,
            initial: linear_gain,
            ramp: processor::Ramp {
                value: 0.,
                target: 0.,
                remaining: 0,
            },
        }
    }
}

impl SnapshotBlob for GainKernel {
    fn snapshot_byte_len(&self) -> usize {
        26
    }
    fn write_snapshot(&self, rate: u32, dst: &mut [u8]) -> Result<usize, SnapshotError> {
        use state::State;
        let mut w = muz_rt::SnapshotWriter::new(dst);
        w.write_header(0x4741494e, 1, rate)?;
        w.write_f32(self.linear_gain)?;
        self.ramp.encode(&mut w)?;
        Ok(w.position())
    }
    fn read_snapshot(&mut self, rate: u32, src: &[u8]) -> Result<(), SnapshotError> {
        use state::State;
        let mut r = muz_rt::SnapshotReader::new(src);
        let mut ramp = processor::Ramp::default();
        if src.len() != 4 {
            r.read_header(0x4741494e, 1, rate)?;
        }
        let gain = r.read_f32()?;
        if src.len() != 4 {
            ramp.decode(&mut r)?;
        }
        self.linear_gain = gain;
        self.ramp = ramp;
        Ok(())
    }
}

impl AudioKernel for GainKernel {
    fn node_id(&self) -> NodeId {
        self.node_id
    }

    fn horizon(&self) -> RenderHorizon {
        RenderHorizon::ExactFiniteHistory { frames: 0 }
    }

    fn reset(&mut self, _sample_rate: u32) {
        self.linear_gain = self.initial;
        self.ramp = Default::default();
    }

    fn process(
        &mut self,
        _transport: TransportSlice,
        events: &[GestureEvent],
        audio: &mut AudioBlock<'_>,
    ) -> ProcessStatus {
        let quiet = events.is_empty()
            && self.ramp.remaining == 0
            && audio
                .inputs
                .iter()
                .all(|ch| ch[..audio.frames].iter().all(|&v| v == 0.));
        use muz_types::{GestureKind, ParamIdx};
        let mut events = events.iter().peekable();
        for i in 0..audio.frames {
            while let Some(e) = events.next_if(|e| e.sample_offset as usize <= i) {
                match e.kind {
                    GestureKind::ParamSet {
                        param: ParamIdx(0),
                        value,
                    } => {
                        self.ramp.set(value, 0);
                        self.linear_gain = processor::db_gain(value);
                    }
                    GestureKind::ParamLinearRamp {
                        param: ParamIdx(0),
                        target,
                        duration_frames,
                    } => {
                        self.ramp.value = 20. * self.linear_gain.max(1e-8).log10();
                        self.ramp.set(target, duration_frames);
                        if duration_frames == 0 {
                            self.linear_gain = processor::db_gain(target);
                        }
                    }
                    _ => {}
                }
            }
            for (ch, out) in audio.outputs.iter_mut().enumerate() {
                out[i] = audio
                    .inputs
                    .get(ch)
                    .map_or(0., |input| input[i] * self.linear_gain);
            }
            if self.ramp.remaining > 0 {
                self.ramp.advance();
                self.linear_gain = processor::db_gain(self.ramp.value);
            }
        }
        ProcessStatus::silent_if(quiet)
    }
}

#[macro_use]
mod state;
pub mod asset_files;
mod fx;
mod processor;
mod registry;
mod synth;
pub use asset_files::device_asset_files;
pub use fx::{AmpCrunchKernel, CompressorKernel, FilterMode, StereoBusKernel, SvfFilterKernel};
pub use registry::{
    InstantiatedKernel, KernelError, SfzLoadError, builtin_device_specs, instantiate_kernel,
    instantiate_kernel_with_report, instantiate_on_timeline, write_wav_stereo,
};
pub use synth::{DrumSynthKernel, StudioSynthKernel};

#[cfg(test)]
#[allow(non_snake_case)]
mod E_kernels_dsp_sampler_tests;
#[cfg(test)]
#[allow(non_snake_case)]
mod E_kernels_dsp_tests;
mod engine;
mod patch_interp;
mod patch_jit;
#[cfg(test)]
mod tests;
pub use patch_interp::{MAX_DELAY_READ_S, PatchError, PatchJitKernel, VoicePatchKernel};
pub use patch_jit::{JitReport, JitStage};
mod convolution;
mod creative_fx;
mod expression_lanes;
mod ir_gen;
mod kit;
mod mono;
mod morph_filter;
mod notes_report;
pub mod onsets;
mod physical;
mod rack;
pub mod sampler_zones;
mod samples;
mod stage;
pub mod string_instrument;
pub mod warp;
pub mod woodwind;
pub use onsets::{AudioInfo, audio_info, audio_onsets};
pub use sampler_zones::SampleZoneKernel;
pub use stage::StageKernel;
pub use string_instrument::StringInstrumentKernel;
pub use woodwind::WoodwindKernel;
mod sfz;
mod sfz_parse;
mod wavpack;
pub use convolution::ConvolutionKernel;
pub use expression_lanes::{EXPRESSION_LANES, consumed_expression_lanes, patch_expression_lanes};
pub use ir_gen::generate_procedural_ir;
pub use kit::KitKernel;
pub use notes_report::{
    InstrumentProfile, KeyCoverage, KeyRange, UnansweredNotes, instrument_profile,
};
pub use physical::{DelayKernel, ReverbKernel, WaveguideKernel};
pub use rack::{RackBranch, RackKernel};
pub use sfz::SfzKernel;
pub use sfz_parse::{SfzParseError, SfzParseErrorKind, SfzSampleError};
pub use wavpack::{WavpackWriter, read_wavpack_stereo, write_wavpack_stereo};
