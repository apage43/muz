//! Acknowledgements are part of the same redo journal as the underlying edit.
//! An operation may be retried after a new connection, process, or lease.
use super::*;

pub(crate) enum Operation<'a> {
    Duplicate,
    Reused,
    New(Pending<'a>),
}

pub(crate) struct Pending<'a> {
    store: &'a CollaborationStore,
    _lock: File,
    state: State,
    receipt: Update,
}

impl CollaborationStore {
    pub(crate) fn operation(
        &self,
        client: u64,
        op: u64,
        fingerprint: String,
    ) -> Result<Operation<'_>> {
        let lock = self.lock()?;
        let key = encode_id((u128::from(client) << 64) | u128::from(op));
        let rel = record_rel("operations", &key);
        let path = self.root.join(&rel);
        let contents = format!("sha256 = \"{fingerprint}\"\n");
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                ensure!(meta.is_file(), "store.path");
                Ok(if fs::read_to_string(path)? == contents {
                    Operation::Duplicate
                } else {
                    Operation::Reused
                })
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Operation::New(Pending {
                store: self,
                _lock: lock,
                state: self.state()?,
                receipt: Update::write(rel, contents),
            })),
            Err(e) => Err(e.into()),
        }
    }
}

impl Pending<'_> {
    pub(crate) fn revision(&self) -> u64 {
        self.state.revision
    }

    pub(crate) fn stage(self, change: &ChangeRecord) -> Result<()> {
        ensure!(
            change.base_revision == self.state.revision,
            FenceError::StaleRevision {
                current: self.state.revision,
                received: change.base_revision
            }
        );
        self.store.validate_stage(&self.state, change)?;
        let rel = record_rel("changes", &change.ulid);
        let contents = toml::to_string(change)?;
        let mut writes = vec![self.receipt];
        match fs::read(self.store.root.join(&rel)) {
            Ok(bytes) => ensure!(
                bytes == contents.as_bytes(),
                StoreError::RecordExists {
                    id: change.ulid.clone()
                }
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                writes.push(Update::write(rel, contents))
            }
            Err(e) => return Err(e.into()),
        }
        self.store.commit(&self.state, writes, None)
    }

    pub(crate) fn apply(self, id: &str) -> Result<u64> {
        self.store.apply_locked(id, self.state, vec![self.receipt])
    }

    pub(crate) fn rebase(self, digest: &str) -> Result<(Vec<String>, Vec<String>)> {
        let (ids, conflicts) = self
            .store
            .rebase_locked(digest, self.state, vec![self.receipt])?;
        Ok((ids, conflicts.into_iter().map(|(id, _)| id).collect()))
    }
}
