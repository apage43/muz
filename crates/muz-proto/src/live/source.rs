//! The complete source input to one compile, including editor buffers and
//! the routes assumed by a partial project. Never reconstruct this from a
//! mutable collection of paths on the other side of a process boundary.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceImage {
    pub input: SourceInput,
    checksum: u64,
}

impl SourceImage {
    pub fn new(input: SourceInput) -> Self {
        Self {
            checksum: input.checksum(),
            input,
        }
    }

    /// Same-build transport integrity check, not an identity for persistent
    /// recordings. Every captured byte and resolution contributes.
    pub fn intact(&self) -> bool {
        self.checksum == self.input.checksum()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceInput {
    pub root_dir: PathBuf,
    pub target_path: PathBuf,
    pub loaded_files: Vec<PathBuf>,
    pub files: BTreeMap<PathBuf, String>,
    /// (importer, authored import, resolution)
    pub imports: Vec<(PathBuf, String, PathBuf)>,
    /// Neighboring spines loaded for their values only.
    pub external_spines: BTreeSet<PathBuf>,
    pub external_spine_for: BTreeMap<PathBuf, PathBuf>,
    pub dir_sibling_seeds: Vec<PathBuf>,
    pub providers: BTreeMap<String, BTreeSet<PathBuf>>,
    pub tracks: BTreeSet<String>,
    pub buses: BTreeSet<String>,
    pub parts: BTreeSet<String>,
    pub track_has_gain_insert: BTreeSet<String>,
    pub bus_has_gain_insert: BTreeSet<String>,
}

impl SourceInput {
    fn checksum(&self) -> u64 {
        let mut hash = DefaultHasher::new();
        self.hash(&mut hash);
        hash.finish()
    }
}
