//! Published score data. Part identity, expression and voice travel together.
use super::{
    CompiledWorkspace, PartPerformanceData, PartScore, SectionVoiceMode, SourceLocation, VoiceMode,
};
use std::collections::BTreeMap;
use std::sync::Arc;

pub type CompiledParts = BTreeMap<String, Arc<CompiledPart>>;

#[derive(Clone, Debug, PartialEq)]
pub enum PartOrigin {
    Declared(Vec<SourceLocation>),
    KitPad {
        source_part: String,
        track: String,
        pad: String,
    },
    /// Supplied directly by a score producer without a source file.
    Generated,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CompiledPart {
    pub score: PartScore,
    pub performance: PartPerformanceData,
    pub voice_mode: VoiceMode,
    pub section_voices: Vec<SectionVoiceMode>,
    pub origin: PartOrigin,
}

impl CompiledPart {
    pub fn from_score(score: PartScore, voice_mode: VoiceMode) -> Self {
        Self {
            score,
            voice_mode,
            performance: Default::default(),
            section_voices: vec![],
            origin: PartOrigin::Generated,
        }
    }
}

impl CompiledWorkspace {
    /// Reuse only whole, equal products. A trivia edit can move source spans
    /// even when every event in the part sounds identical.
    pub(crate) fn share_unchanged(&mut self, base: &Self) {
        for (id, part) in &mut self.parts {
            if let Some(old) = base.parts.get(id)
                && old == part
            {
                *part = Arc::clone(old);
            }
        }
        if self.topology == base.topology {
            self.topology = Arc::clone(&base.topology);
        }
        if self.device_origins == base.device_origins {
            self.device_origins = Arc::clone(&base.device_origins);
        }
    }
}
