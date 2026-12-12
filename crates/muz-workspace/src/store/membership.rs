//! Cold discovery follows the compiler's actual project and import rules.
//! A cache hit skips discovery only. Content is always read for a digest,
//! and the final publication fence repeats discovery under the store lock.
use super::*;
use std::os::unix::fs::MetadataExt;

#[derive(Debug, PartialEq)]
struct Stamp {
    dev: u64,
    inode: u64,
    changed: (i64, i64),
    size: u64,
}
fn stamp(path: &Path) -> Option<Stamp> {
    let m = fs::metadata(path).ok()?;
    Some(Stamp {
        dev: m.dev(),
        inode: m.ino(),
        changed: (m.ctime(), m.ctime_nsec()),
        size: m.len(),
    })
}

#[derive(Debug)]
pub(super) struct Membership {
    paths: Vec<PathBuf>,
    stamps: BTreeMap<PathBuf, Stamp>,
}

pub(super) fn file_key(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let canonical;
    let path = if path.components().any(|c| c == Component::ParentDir) {
        canonical = path.canonicalize()?;
        &canonical
    } else {
        path
    };
    Ok(path.strip_prefix(root).unwrap_or(path).to_owned())
}

impl Membership {
    fn discover(root: &Path, entry: &Path) -> Result<Self> {
        let loaded = muz_score::target_source_files(&root.join(entry)).map_err(|diagnostics| {
            StoreError::BaseDoesNotCompile {
                file: entry.to_owned(),
                diagnostics,
            }
        })?;
        let mut paths = BTreeSet::new();
        let mut stamps = BTreeMap::new();
        for path in loaded {
            // A parent import can leave the collaboration root. Include it
            // in freshness checks but never in the writable anchor set.
            for input in [Some(path.as_path()), path.parent()].into_iter().flatten() {
                if let Some(s) = stamp(input) {
                    stamps.insert(input.to_owned(), s);
                }
            }
            paths.insert(file_key(root, &path)?);
        }
        Ok(Self {
            paths: paths.into_iter().collect(),
            stamps,
        })
    }

    fn current(&self) -> bool {
        !self.stamps.is_empty()
            && self
                .stamps
                .iter()
                .all(|(p, s)| stamp(p).as_ref() == Some(s))
    }
}

impl CollaborationStore {
    pub(super) fn source_files(
        &self,
        target: Option<&Path>,
        refresh: bool,
    ) -> Result<Vec<(PathBuf, Vec<u8>)>> {
        let Some(target) = target else {
            return Ok(tree(&self.root)?);
        };
        let entry = self.project_entry(target);
        let mut cache = self
            .memberships
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if refresh || !cache.get(&entry).is_some_and(Membership::current) {
            cache.insert(entry.clone(), Membership::discover(&self.root, &entry)?);
        }
        Ok(read_files(&self.root, &cache[&entry].paths)?)
    }
}

/// The record statuses and their freshness from one locked read.
pub struct ChangeListing {
    pub revision: u64,
    pub records: Vec<(ChangeStatus, ChangeRecord)>,
    pub stale_ids: BTreeSet<String>,
    /// The broad tree digest is only requested with full history.
    pub tree_digest: Option<String>,
}

impl CollaborationStore {
    pub fn change_listing(&self, all: bool, include_tree: bool) -> Result<ChangeListing> {
        let _lock = self.lock()?;
        let state = self.state()?;
        let records = if all {
            self.history(&state)?
        } else {
            self.list::<ChangeRecord>("changes")?
                .into_iter()
                .map(|r| (ChangeStatus::Staged, r))
                .collect()
        };
        let mut digests = BTreeMap::new();
        let mut stale_ids = BTreeSet::new();
        for (status, record) in &records {
            if *status != ChangeStatus::Staged {
                continue;
            }
            let actual = digests
                .entry(record.target_file.clone())
                .or_insert_with(|| {
                    self.check_target_file(record)
                        .and_then(|t| self.source_files(t.as_deref(), false))
                        .map(|files| digest(&files))
                        .ok()
                });
            if state.revision != record.base_revision
                || actual.as_ref() != Some(&record.base_tree_digest)
            {
                stale_ids.insert(record.ulid.clone());
            }
        }
        let tree_digest = if all && include_tree {
            Some(digest(&tree(&self.root)?))
        } else {
            None
        };
        Ok(ChangeListing {
            revision: state.revision,
            records,
            stale_ids,
            tree_digest,
        })
    }
}
