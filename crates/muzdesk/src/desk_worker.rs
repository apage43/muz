//! The desk's store-and-compile worker.
//!
//! Everything that writes the collaboration store or compiles the piece in response to a
//! desk action runs here, off the UI thread: staging, discarding, applying and rebasing
//! change records, saving notes and answers, and recompiling the source after an apply. The UI thread keeps a
//! snapshot of what it shows ([`crate::state::DeskState`]), sends a [`DeskCommand`], and
//! takes the results back as [`DeskReply`] messages through the background-job channel,
//! with [`DeskMessage::Progress`] lines for the status bar while a command runs.
//!
//! Commands run strictly in the order they were sent, so a move staged while an apply is
//! running is staged after it, against the source that apply produced.
//!
//! The worker also knows which source the desk shows ([`SourceStamp`]). Before it stages a
//! move it checks that source against the files on disk; when an apply made elsewhere (or
//! any other edit) changed them, it recompiles first and stages the move from the value the
//! source has now, so the store does not refuse it as staged from a stale value. The
//! recompiled source is handed back to the desk ([`DeskReply::SourceRefreshed`]).
//!
//! A session that has not started its runtime (headless tests and checks) runs the same
//! [`DeskWorkerCore`] inline on the calling thread; [`DeskWorker::start_thread`] moves it
//! onto its own thread.

use crate::collab::{CollabScanner, CollabSnapshot, load_collab_snapshot};
use crate::daemon_link::{
    DaemonLink, DaemonLinkConfig, SharedCompileSession, compile_with, new_compile_session,
    refuse_lease_bypass,
};
use crate::state::{BgCompletion, PreparedSource, compile_mutated_workspace};
use muz_proto::{AnswerRecord, ChangeMutation, ChangeRecord, NoteRecord};
use muz_score::{CompiledWorkspace, apply_change_to_workspace};
use muz_workspace::client::Fenced;
use muz_workspace::store::ChangeStatus;
use muz_workspace::{CollaborationStore, Session, compute_mz_tree_digest};
use rune::Waker;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};

/// `(node path, parameter id)` of one control: `gain_db` / `pan` on a track or bus id, or a
/// `DeviceSpec` parameter id on a device path.
pub type ControlKey = (String, String);

/// Source value of every control the desk shows.
pub type SourceValues = BTreeMap<ControlKey, f32>;

/// The source a compiled workspace was built from, and the control values it compiles to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SourceStamp {
    /// Text of every loaded source file, by the path it was loaded from.
    pub files: muz_score::SourceFiles,
    pub values: SourceValues,
}

/// Why the worker recompiled the source on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshCause {
    /// The store's revision moved without an apply of ours.
    AppliedElsewhere,
    /// A move was about to be staged against source files that changed on disk.
    ChangedBeforeStaging,
}

/// One request from the UI thread.
#[derive(Debug)]
pub enum DeskCommand {
    /// The source the desk now shows.
    SourceShown(Box<SourceStamp>),
    /// Stage a single-parameter move. `record.mutations` holds one `Param` mutation whose
    /// `from_value` is the desk's source value for the control; the worker replaces it with
    /// the value the source on disk has now. `held` is the pending record the desk's card
    /// holds for the control. A move back to the source value withdraws the pending record.
    StageParam {
        embedded: Option<Box<CompiledWorkspace>>,
        record: Box<ChangeRecord>,
        held: Option<String>,
    },
    /// Stage any other record (a sketch override) as it is.
    StageRecord { record: Box<ChangeRecord> },
    /// Discard a pending record, and the pending copy of the same control when the record
    /// was rebased elsewhere since the desk last read the store.
    Withdraw {
        ulid: String,
        control: Option<ControlKey>,
    },
    /// Apply records through the store, in order, rebasing the rest after each; recompile
    /// once at the end. `rebase_first` rebases every pending record before the first apply.
    Apply {
        records: Vec<(String, String)>,
        rebase_first: bool,
        batch: bool,
    },
    /// Apply records to the desk's in-memory workspace (no project folder) and compile once.
    ApplyInMemory {
        workspace: Box<CompiledWorkspace>,
        records: Vec<ChangeRecord>,
        batch: bool,
    },
    /// Rebase every pending record onto the current tree.
    Rebase,
    /// Recompile when the source on disk differs from the source the desk shows.
    RefreshSource { cause: RefreshCause },
    /// Save a note through the store.
    WriteNote { record: Box<NoteRecord> },
    /// Save an answer to a listening request through the store.
    WriteAnswer { answer: Box<AnswerRecord> },
    /// Apply through `link` from now on (see [`DeskWorkerCore::with_daemon`]).
    UseDaemon {
        link: Option<DaemonLink>,
        config: Option<DaemonLinkConfig>,
    },
}

/// Result of one apply command.
#[derive(Debug, Default)]
pub struct ApplyOutcome {
    pub batch: bool,
    pub in_memory: bool,
    /// `(ulid, summary, revision after the apply)` of every record that applied.
    pub applied: Vec<(String, String, u64)>,
    /// `(ulid, reason)` of every record that did not apply.
    pub failed: Vec<(String, String)>,
    /// Conflicts the rebases after each apply reported.
    pub conflicts: usize,
    /// A rebase after an apply failed (the remaining records may be refused as stale).
    pub rebase_error: Option<String>,
    /// The command could not run at all (store unreadable, first rebase failed).
    pub error: Option<String>,
    /// The source recompiled after the applies, when anything was written.
    pub source: Option<Result<Box<PreparedSource>, String>>,
    /// The store read again after the last write.
    pub snapshot: Option<CollabSnapshot>,
}

/// One result of a command.
#[derive(Debug)]
pub enum DeskReply {
    Review(Box<ScopeReview>),
    Refused {
        record: Box<ChangeRecord>,
        error: String,
    },
    Staged {
        record: Box<ChangeRecord>,
        /// The card record the new one supersedes, when the desk held one.
        replaced: Option<String>,
        /// Store revision the record was based on (`None` without a project folder).
        revision: Option<u64>,
    },
    Withdrawn {
        ulids: Vec<String>,
        /// The control moved back to its source value (a reset rather than a discard).
        reset: Option<ControlKey>,
    },
    /// A store write failed; `snapshot` is the store read again afterwards.
    StoreFailed {
        what: &'static str,
        error: String,
        snapshot: Option<CollabSnapshot>,
        staged_ulid: Option<String>,
    },
    Applied(Box<ApplyOutcome>),
    Rebased {
        result: Result<(usize, BTreeMap<String, String>), String>,
        snapshot: Option<CollabSnapshot>,
    },
    SourceRefreshed {
        source: Box<PreparedSource>,
        cause: RefreshCause,
    },
    SourceRefreshFailed {
        error: String,
        cause: RefreshCause,
    },
    NoteWritten(Box<NoteRecord>),
    AnswerWritten(Box<AnswerRecord>),
}

/// What the worker sends back over the background-job channel.
#[derive(Debug)]
pub enum DeskMessage {
    /// A status line for the command that is running.
    Progress { generation: u64, text: String },
    /// Every result of one command; exactly one per command sent.
    Finished {
        generation: u64,
        replies: Vec<DeskReply>,
    },
}

/// The worker's state and command interpreter, shared by the inline and threaded modes.
#[derive(Clone, Debug)]
pub struct DeskWorkerCore {
    project_root: Option<PathBuf>,
    compile_target: Option<PathBuf>,
    scanner: Option<CollabScanner>,
    source: Option<SourceStamp>,
    /// Without a project folder: the workspace this worker's last in-memory apply produced.
    /// Nothing else changes that source while the worker lives (opening a piece replaces the
    /// worker), so the next apply builds on it even when the desk sent its command before the
    /// previous result reached it.
    memory: Option<CompiledWorkspace>,
    /// The daemon serving the project: applies go through it, under its edit lease.
    daemon: Option<DaemonLink>,
    /// Where a daemon would listen; without `daemon`, an apply is refused while one serves the
    /// project. `None`: no daemon is looked for (headless tests).
    daemon_config: Option<DaemonLinkConfig>,
    /// The piece's compile session, shared with the desk's watcher.
    compiles: SharedCompileSession,
    /// The project's collaboration store, opened on first use and kept so the compile sessions
    /// it holds stay warm across applies.
    store: RefCell<Option<Arc<CollaborationStore>>>,
}

impl DeskWorkerCore {
    pub fn new(
        project_root: Option<PathBuf>,
        compile_target: Option<PathBuf>,
        scanner: Option<CollabScanner>,
        source: Option<SourceStamp>,
    ) -> Self {
        Self {
            project_root,
            compile_target,
            scanner,
            source,
            memory: None,
            daemon: None,
            daemon_config: None,
            compiles: new_compile_session(),
            store: RefCell::new(None),
        }
    }

    /// The project's store at `root` (the worker's `project_root`), opened once.
    fn open_store(&self, root: &Path) -> anyhow::Result<Arc<CollaborationStore>> {
        if let Some(store) = self.store.borrow().as_ref() {
            return Ok(store.clone());
        }
        let store = Arc::new(CollaborationStore::open(root)?);
        *self.store.borrow_mut() = Some(store.clone());
        Ok(store)
    }

    /// Applies through `daemon` when there is one; `config` says where to look for a daemon
    /// whose lease an in-process apply would bypass.
    pub fn with_daemon(
        mut self,
        daemon: Option<DaemonLink>,
        config: Option<DaemonLinkConfig>,
    ) -> Self {
        self.daemon = daemon;
        self.daemon_config = config;
        self
    }

    /// Recompiles through `session` (shared with the watcher of the same piece).
    pub fn with_compile_session(mut self, session: SharedCompileSession) -> Self {
        self.compiles = session;
        self
    }

    /// The compile session this worker recompiles through.
    pub fn compile_session(&self) -> &SharedCompileSession {
        &self.compiles
    }

    /// Run one command. `progress` receives status lines while it runs.
    pub fn execute(
        &mut self,
        cmd: DeskCommand,
        progress: &mut dyn FnMut(String),
    ) -> Vec<DeskReply> {
        match cmd {
            DeskCommand::SourceShown(stamp) => {
                self.source = Some(*stamp);
                Vec::new()
            }
            DeskCommand::UseDaemon { link, config } => {
                self.daemon = link;
                self.daemon_config = config;
                Vec::new()
            }
            DeskCommand::StageParam {
                record,
                held,
                embedded,
            } => self.stage_param(*record, held, embedded, progress),
            DeskCommand::StageRecord { record } => vec![self.stage_record(*record, None)],
            DeskCommand::Withdraw { ulid, control } => vec![self.withdraw(ulid, control)],
            DeskCommand::Apply {
                records,
                rebase_first,
                batch,
            } => vec![DeskReply::Applied(Box::new(self.apply(
                records,
                rebase_first,
                batch,
                progress,
            )))],
            DeskCommand::ApplyInMemory {
                workspace,
                records,
                batch,
            } => vec![DeskReply::Applied(Box::new(
                self.apply_in_memory(*workspace, records, batch, progress),
            ))],
            DeskCommand::Rebase => {
                progress("Updating pending edits…".into());
                vec![self.rebase()]
            }
            DeskCommand::RefreshSource { cause } => {
                if self.source_is_current() {
                    return Vec::new();
                }
                progress("Compiling the changed source…".into());
                vec![match self.compile_source() {
                    Ok(source) => DeskReply::SourceRefreshed { source, cause },
                    Err(error) => DeskReply::SourceRefreshFailed { error, cause },
                }]
            }
            DeskCommand::WriteNote { record } => {
                vec![
                    self.write_record("Save note failed", record, |store, r| store.write_note(r))
                        .map_or_else(|e| e, DeskReply::NoteWritten),
                ]
            }
            DeskCommand::WriteAnswer { answer } => {
                vec![
                    self.write_record("Send answer failed", answer, |store, a| {
                        store.write_answer(a)
                    })
                    .map_or_else(|e| e, DeskReply::AnswerWritten),
                ]
            }
        }
    }

    /// Write one collaboration record through the store (kept in memory without a project
    /// folder). `Err` is the reply that reports the failure.
    // The reply goes back to the desk as it is, so it is not boxed.
    #[allow(clippy::result_large_err)]
    fn write_record<T>(
        &mut self,
        what: &'static str,
        record: Box<T>,
        write: impl FnOnce(&CollaborationStore, &T) -> anyhow::Result<()>,
    ) -> Result<Box<T>, DeskReply> {
        let Some(root) = self.project_root.clone() else {
            return Ok(record);
        };
        match self
            .open_store(&root)
            .and_then(|store| write(&store, &record))
        {
            Ok(()) => {
                self.note_mutation();
                Ok(record)
            }
            Err(e) => Err(self.store_failed(what, &e)),
        }
    }

    fn note_mutation(&self) {
        if let Some(scanner) = &self.scanner {
            scanner.note_local_mutation();
        }
    }

    fn snapshot(&self) -> Option<CollabSnapshot> {
        self.project_root.as_deref().and_then(load_collab_snapshot)
    }

    /// `true` when every project file of the shown source still has the text it was
    /// compiled from (always without a project folder: nothing else writes that source).
    fn source_is_current(&self) -> bool {
        let Some(root) = self.project_root.as_deref() else {
            return true;
        };
        let Some(source) = &self.source else {
            return false;
        };
        let canon = root.canonicalize().ok();
        source
            .files
            .iter()
            .filter(|(path, _)| {
                path.starts_with(root) || canon.as_deref().is_some_and(|c| path.starts_with(c))
            })
            .all(|(path, text)| {
                std::fs::read_to_string(path).is_ok_and(|disk| disk == text.as_ref())
            })
    }

    /// Compile the project's target and make it the shown source.
    fn compile_source(&mut self) -> Result<Box<PreparedSource>, String> {
        let target = self
            .compile_target
            .clone()
            .or_else(|| self.project_root.clone())
            .ok_or_else(|| "the desk has no source file to compile".to_owned())?;
        let ws = compile_with(&self.compiles, &target).map_err(|diags| {
            diags
                .first()
                .map(|d| d.message.clone())
                .unwrap_or_else(|| "compile failed".into())
        })?;
        let prepared = Box::new(PreparedSource::prepare(ws));
        self.source = Some(prepared.stamp.clone());
        Ok(prepared)
    }

    fn stage_param(
        &mut self,
        mut record: ChangeRecord,
        held: Option<String>,
        embedded: Option<Box<CompiledWorkspace>>,
        progress: &mut dyn FnMut(String),
    ) -> Vec<DeskReply> {
        let Some(ChangeMutation::Param(op)) = record.mutations.first().cloned() else {
            return vec![self.stage_record(record, held)];
        };
        let control: ControlKey = (op.node_path.clone(), op.param_id.clone());
        let mut refreshed = None;
        if self.project_root.is_some() && !self.source_is_current() {
            progress("Compiling the changed source…".into());
            refreshed = Some(self.compile_source());
        }
        let from_value = self
            .source
            .as_ref()
            .and_then(|s| s.values.get(&control).copied())
            .unwrap_or(op.from_value);
        if let Some(ChangeMutation::Param(op)) = record.mutations.first_mut() {
            op.from_value = from_value;
        }

        let mut replies = Vec::new();
        if (op.to_value - from_value).abs() < 1e-3 {
            let withdrawn = match self.project_root.clone() {
                None => Ok(held.into_iter().collect::<Vec<_>>()),
                Some(root) => (|| {
                    let store = self.open_store(&root)?;
                    let found = pending_record_for_control(&store, &control, held.as_deref())?;
                    if let Some(ulid) = &found {
                        store.withdraw_staged_change(ulid)?;
                        self.note_mutation();
                    }
                    anyhow::Ok(found.into_iter().collect())
                })(),
            };
            replies.push(match withdrawn {
                Ok(ulids) => DeskReply::Withdrawn {
                    ulids,
                    reset: Some(control),
                },
                Err(e) => self.store_failed("Discard edit failed", &e),
            });
        } else {
            let review = review_scope(&record, |candidate| {
                if let Some(ws) = embedded.as_deref() {
                    return match muz_score::apply_change_to_workspace_checked(
                        &mut ws.clone(),
                        candidate,
                    ) {
                        Ok(_) => Ok(None),
                        Err(muz_score::LensEditError::ScopeRequired(impact)) => Ok(Some(impact)),
                        Err(error) => anyhow::bail!("{error}"),
                    };
                }
                let root = self
                    .project_root
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("Missing source"))?;
                let mut candidate = candidate.clone();
                candidate.target_file = self.store_target_file(root);
                self.open_store(root)?.review_param(&candidate)
            });
            replies.push(match review {
                Ok(Some(review)) => DeskReply::Review(review),
                Ok(None) => self.stage_record(record, held),
                Err(error) => DeskReply::Refused {
                    record: Box::new(record),
                    error: error.to_string(),
                },
            });
        }
        // After the staged result, so the desk holds the new card when the refreshed
        // source arrives and keeps that control at the staged value.
        match refreshed {
            Some(Ok(source)) => replies.push(DeskReply::SourceRefreshed {
                source,
                cause: RefreshCause::ChangedBeforeStaging,
            }),
            Some(Err(error)) => replies.push(DeskReply::SourceRefreshFailed {
                error,
                cause: RefreshCause::ChangedBeforeStaging,
            }),
            None => {}
        }
        replies
    }

    /// Persist `record` through the project's store, based on the store's revision and the
    /// current digest of its target's files, superseding the store's pending record for the same control
    /// (`held` when it is still pending). Without a project folder the record stays in
    /// memory.
    fn stage_record(&mut self, mut record: ChangeRecord, held: Option<String>) -> DeskReply {
        let Some(root) = self.project_root.clone() else {
            return DeskReply::Staged {
                record: Box::new(record),
                replaced: held,
                revision: None,
            };
        };
        let control = match record.mutations.as_slice() {
            [ChangeMutation::Param(p)] => Some((p.node_path.clone(), p.param_id.clone())),
            _ => None,
        };
        let staged = (|| {
            let store = self.open_store(&root)?;
            let replaces = match &control {
                Some(control) => pending_record_for_control(&store, control, held.as_deref())?,
                None => None,
            };
            record.base_revision = store.revision()?;
            if record.target_file.is_none() {
                record.target_file = self.store_target_file(&root);
            }
            record.base_tree_digest = store.base_digest(record.target_file.as_deref())?;
            match &replaces {
                Some(old) => store.replace_staged_change(old, &record)?,
                None => store.stage_change(&record)?,
            }
            self.note_mutation();
            anyhow::Ok(record.base_revision)
        })();
        match staged {
            Ok(revision) => DeskReply::Staged {
                record: Box::new(record),
                replaced: held,
                revision: Some(revision),
            },
            Err(e) => DeskReply::StoreFailed {
                what: "Save edit failed",
                error: e.to_string(),
                snapshot: self.snapshot(),
                staged_ulid: Some(record.ulid),
            },
        }
    }

    /// The compile entry, relative to the project root, as a change record's
    /// `target_file` (`.` for the root directory).
    fn store_target_file(&self, root: &Path) -> Option<String> {
        let target = self.compile_target.as_deref()?;
        let rel = target.strip_prefix(root).ok()?;
        if rel.as_os_str().is_empty() {
            return Some(".".into());
        }
        rel.to_str().map(str::to_owned)
    }

    fn withdraw(&mut self, ulid: String, control: Option<ControlKey>) -> DeskReply {
        let Some(root) = self.project_root.clone() else {
            return DeskReply::Withdrawn {
                ulids: vec![ulid],
                reset: None,
            };
        };
        let withdrawn = (|| {
            let store = self.open_store(&root)?;
            // A card whose record was rebased elsewhere since the last scan stands for the
            // pending copy on the same control: withdraw that too, or it would come back.
            let successor = match &control {
                Some(control) => pending_record_for_control(&store, control, Some(&ulid))?
                    .filter(|id| *id != ulid),
                None => None,
            };
            // Withdrawing the card's own record first refuses an applied one.
            store.withdraw_staged_change(&ulid)?;
            self.note_mutation();
            let mut ulids = vec![ulid.clone()];
            if let Some(id) = successor {
                store.withdraw_staged_change(&id)?;
                ulids.push(id);
            }
            anyhow::Ok(ulids)
        })();
        match withdrawn {
            Ok(ulids) => DeskReply::Withdrawn { ulids, reset: None },
            Err(e) => self.store_failed("Discard edit failed", &e),
        }
    }

    fn store_failed(&self, what: &'static str, err: &anyhow::Error) -> DeskReply {
        DeskReply::StoreFailed {
            what,
            error: err.to_string(),
            snapshot: self.snapshot(),
            staged_ulid: None,
        }
    }

    fn apply(
        &mut self,
        records: Vec<(String, String)>,
        rebase_first: bool,
        batch: bool,
        progress: &mut dyn FnMut(String),
    ) -> ApplyOutcome {
        let mut out = ApplyOutcome {
            batch,
            ..ApplyOutcome::default()
        };
        let Some(root) = self.project_root.clone() else {
            out.error = Some("no project folder is open".into());
            return out;
        };
        let store = match self.open_store(&root) {
            Ok(store) => store,
            Err(e) => {
                out.error = Some(format!("Could not open collaboration store: {e}"));
                return out;
            }
        };
        // Through the daemon, the whole batch runs under its edit lease, so `mz apply` is
        // refused (naming this desk) until the desk's applies and rebases are done.
        let mut session = match self.daemon_session(&root) {
            Ok(session) => session,
            Err(e) => {
                out.error = Some(e);
                out.snapshot = self.snapshot();
                return out;
            }
        };
        let rebase = |store: &CollaborationStore, session: &mut Option<Session>| {
            let digest = compute_mz_tree_digest(&root)?;
            match session {
                Some(session) => match session.rebase_changes(&digest) {
                    Ok(Fenced::Applied(rebased)) => Ok(rebased),
                    Ok(Fenced::DuplicateIgnored) => Ok((Vec::new(), Vec::new())),
                    Err(e) => Err(anyhow::Error::from(e)),
                },
                None => store.rebase_changes(&digest),
            }
        };
        if rebase_first {
            progress("Updating pending edits…".into());
            let result = rebase(&store, &mut session);
            self.note_mutation();
            if let Err(e) = result {
                out.error = Some(format!("Update failed: {e}"));
                out.snapshot = self.snapshot();
                return out;
            }
        }
        let total = records.len();
        for (i, (ulid, summary)) in records.into_iter().enumerate() {
            progress(if total > 1 {
                format!("Applying edit {} of {total}…", i + 1)
            } else {
                "Applying edit…".to_owned()
            });
            // The rebases replace pending records by new ones; apply the record the desk's
            // card stands for now.
            let current = current_record_id(&store, &ulid);
            // The stored summary is authoritative; the desk may not hold the card yet.
            let summary = current
                .as_ref()
                .ok()
                .and_then(|id| store.load_change(id).ok())
                .map_or(summary, |r| r.summary);
            let applied = current.and_then(|id| match &mut session {
                Some(session) => session.apply_change(&id).map_err(anyhow::Error::from),
                None => store.apply_staged_change(&id, 1, None),
            });
            match applied {
                Ok(revision) => {
                    self.note_mutation();
                    out.applied.push((ulid, summary, revision));
                    // The apply moved the tree digest and the revision, which every other
                    // pending record was based on: rebase them so the next apply is not
                    // refused as stale.
                    match rebase(&store, &mut session) {
                        Ok((_, conflicts)) => out.conflicts += conflicts.len(),
                        Err(e) => out.rebase_error = Some(e.to_string()),
                    }
                    self.note_mutation();
                }
                Err(e) => out.failed.push((ulid, e.to_string())),
            }
        }
        if let Some(mut session) = session
            && let Err(e) = session.release_edit_lease()
        {
            out.rebase_error
                .get_or_insert(format!("releasing the edit lease: {e}"));
        }
        if !out.applied.is_empty() {
            progress("Compiling the updated source…".into());
            out.source = Some(self.compile_source());
        }
        out.snapshot = self.snapshot();
        out
    }

    /// The daemon session an apply runs through, holding the edit lease; `None` to apply
    /// in-process. `Err` is why the apply cannot run: the daemon is unreachable or refuses
    /// the lease (naming its holder), or a daemon serves the project this desk is not
    /// attached to.
    fn daemon_session(&self, root: &Path) -> Result<Option<Session>, String> {
        let Some(link) = &self.daemon else {
            if let Some(config) = &self.daemon_config {
                refuse_lease_bypass(config, root)
                    .map_err(|e| format!("Apply refused: error[{}]: {e}", e.code()))?;
            }
            return Ok(None);
        };
        let mut session = link
            .session()
            .map_err(|e| format!("Could not reach mz-daemon: {e}"))?;
        session
            .acquire_edit_lease()
            .map_err(|e| format!("Apply refused: {e}"))?;
        Ok(Some(session))
    }

    fn apply_in_memory(
        &mut self,
        workspace: CompiledWorkspace,
        records: Vec<ChangeRecord>,
        batch: bool,
        progress: &mut dyn FnMut(String),
    ) -> ApplyOutcome {
        let mut out = ApplyOutcome {
            batch,
            in_memory: true,
            ..ApplyOutcome::default()
        };
        progress("Applying edit…".into());
        let base = self.memory.take().unwrap_or(workspace);
        let mut ws = base.clone();
        let mut applied = Vec::new();
        for rec in records {
            let mut trial = ws.clone();
            match apply_change_to_workspace(&mut trial, &rec) {
                Ok(_) => {
                    ws = trial;
                    applied.push((rec.ulid, rec.summary));
                }
                Err(e) => out.failed.push((rec.ulid, format!("{e:?}"))),
            }
        }
        if applied.is_empty() {
            self.memory = Some(base);
            return out;
        }
        progress("Compiling the updated source…".into());
        match compile_mutated_workspace(&ws) {
            Ok(compiled) => {
                let prepared = Box::new(PreparedSource::prepare(compiled));
                self.source = Some(prepared.stamp.clone());
                self.memory = Some(prepared.workspace.clone());
                out.applied = applied.into_iter().map(|(u, s)| (u, s, 0)).collect();
                out.source = Some(Ok(prepared));
            }
            Err(e) => {
                self.memory = Some(base);
                // Nothing is applied when the result does not compile.
                for (ulid, _) in applied {
                    out.failed
                        .push((ulid, format!("recompile after apply failed: {e}")));
                }
            }
        }
        out
    }

    fn rebase(&mut self) -> DeskReply {
        let Some(root) = self.project_root.clone() else {
            return DeskReply::Rebased {
                result: Err("no project folder is open".into()),
                snapshot: None,
            };
        };
        let result = (|| {
            let store = self.open_store(&root)?;
            let digest = compute_mz_tree_digest(&root)?;
            let (rebased, conflicts) = store.rebase_changes_explained(&digest)?;
            self.note_mutation();
            anyhow::Ok((
                rebased.len(),
                conflicts
                    .into_iter()
                    .map(|(id, err)| (id, err.to_string()))
                    .collect(),
            ))
        })()
        .map_err(|e| e.to_string());
        DeskReply::Rebased {
            result,
            snapshot: self.snapshot(),
        }
    }
}

/// The store's pending record for one control, which a new move supersedes and a return to
/// the source value withdraws. The desk's card list can lag the store (a record applied or
/// rebased elsewhere since the last scan), so the store decides: `held` (the card's record)
/// when it is still pending, else the newest pending single-parameter record on the same
/// control, else none.
fn pending_record_for_control(
    store: &CollaborationStore,
    control: &ControlKey,
    held: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let pending = store.list_pending_changes()?;
    if let Some(held) = held
        && pending.iter().any(|r| r.ulid == held)
    {
        return Ok(Some(held.to_owned()));
    }
    Ok(pending
        .iter()
        .rev()
        .find(|r| {
            matches!(
                r.mutations.as_slice(),
                [ChangeMutation::Param(p)] if p.node_path == control.0 && p.param_id == control.1
            )
        })
        .map(|r| r.ulid.clone()))
}

/// The record that stands for `ulid` now: itself, or the newest record of the chain that
/// superseded it (a rebase supersedes every record it re-stages).
fn current_record_id(store: &CollaborationStore, ulid: &str) -> anyhow::Result<String> {
    let mut id = ulid.to_owned();
    // A chain is at most one link per rebase; the bound only stops a corrupt cycle.
    for _ in 0..1024 {
        match store.change_status(&id)? {
            ChangeStatus::Superseded { by } => id = by,
            _ => return Ok(id),
        }
    }
    anyhow::bail!("change {ulid} is superseded in a cycle")
}

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
enum WorkerMode {
    Inline(Box<DeskWorkerCore>),
    Thread(mpsc::Sender<DeskCommand>),
}

/// Handle of the desk's worker. Replies of a worker that has been replaced (another piece
/// opened) carry an old generation and are ignored. A clone of an inline worker is an
/// independent copy; a clone of a threaded worker sends to the same thread.
#[derive(Clone)]
pub struct DeskWorker {
    generation: u64,
    mode: WorkerMode,
}

impl std::fmt::Debug for DeskWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeskWorker")
            .field("generation", &self.generation)
            .field("threaded", &self.is_threaded())
            .finish()
    }
}

impl DeskWorker {
    /// A worker that runs every command on the calling thread.
    pub fn inline(core: DeskWorkerCore) -> Self {
        Self {
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            mode: WorkerMode::Inline(Box::new(core)),
        }
    }

    /// A worker on its own thread. Results go to `tx`, then `waker` is called.
    pub fn start_thread(
        mut core: DeskWorkerCore,
        tx: mpsc::Sender<BgCompletion>,
        waker: Option<Waker>,
    ) -> std::io::Result<Self> {
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        let (cmd_tx, cmd_rx) = mpsc::channel::<DeskCommand>();
        std::thread::Builder::new()
            .name("mz-desk-worker".into())
            .spawn(move || {
                let wake = || {
                    if let Some(w) = &waker {
                        w();
                    }
                };
                // Ends when the desk drops this worker (its sender) after the command that
                // is running.
                while let Ok(cmd) = cmd_rx.recv() {
                    let mut progress = |text: String| {
                        let _ = tx.send(BgCompletion::Desk(DeskMessage::Progress {
                            generation,
                            text,
                        }));
                        wake();
                    };
                    let replies = core.execute(cmd, &mut progress);
                    if tx
                        .send(BgCompletion::Desk(DeskMessage::Finished {
                            generation,
                            replies,
                        }))
                        .is_err()
                    {
                        break;
                    }
                    wake();
                }
            })?;
        Ok(Self {
            generation,
            mode: WorkerMode::Thread(cmd_tx),
        })
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn is_threaded(&self) -> bool {
        matches!(self.mode, WorkerMode::Thread(_))
    }

    /// Hand `cmd` to the worker. Inline, the replies are returned at once; threaded, they
    /// arrive later as one [`DeskMessage::Finished`] and `Ok(None)` is returned.
    pub fn submit(&mut self, cmd: DeskCommand) -> Result<Option<Vec<DeskReply>>, String> {
        match &mut self.mode {
            WorkerMode::Inline(core) => Ok(Some(core.execute(cmd, &mut |_| {}))),
            WorkerMode::Thread(tx) => tx
                .send(cmd)
                .map(|()| None)
                .map_err(|_| "the desk worker has stopped".to_owned()),
        }
    }
}

/// A choice held by the UI. The worker has already tried the local rewrite.
#[derive(Debug, Clone)]
pub struct ScopeReview {
    pub record: ChangeRecord,
    pub impact: Box<muz_proto::ParamImpact>,
    pub local_error: Option<String>,
}

fn review_scope(
    record: &ChangeRecord,
    review: impl Fn(&ChangeRecord) -> anyhow::Result<Option<Box<muz_proto::ParamImpact>>>,
) -> anyhow::Result<Option<Box<ScopeReview>>> {
    let Some(impact) = review(record)? else {
        return Ok(None);
    };
    let mut local = record.clone();
    let ChangeMutation::Param(op) = &mut local.mutations[0] else {
        unreachable!()
    };
    op.scope = Some(muz_proto::ParamScope::Local);
    let local_error = review(&local).err().map(|error| error.to_string());
    Ok(Some(Box::new(ScopeReview {
        record: record.clone(),
        impact,
        local_error,
    })))
}
