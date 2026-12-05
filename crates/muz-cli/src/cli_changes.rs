//! `mz changes list|rebase|discard`: the staged `.muzdesk/changes/` records `mz stage` and the
//! desk write, over [`CollaborationStore`].
//!
//! A record is staged against the `.mz` tree digest and store revision of its moment; once
//! another change is applied it no longer applies as it is. `list` shows which records are
//! stale, `rebase` re-stages every stale record that still resolves against the current tree
//! (the old record becomes superseded by the new one; the rest stay staged and are reported
//! with the reason they do not resolve), and `discard` withdraws a record without applying it.

use crate::cli_daemon::{self, DaemonFlags};
use anyhow::Result;
use clap::Subcommand;
use muz_proto::{ChangeMutation, ChangeRecord};
use muz_workspace::{
    CollaborationStore, DaemonChoice, client::Fenced, compute_mz_tree_digest, store::ChangeStatus,
};
use std::path::{Path, PathBuf};

#[derive(Debug, Subcommand)]
pub(crate) enum ChangesCommand {
    /// List staged change records and whether each still matches the current `.mz` tree
    List {
        /// Path to the piece directory or a `.mz` file (default: `.`)
        path: Option<PathBuf>,
        /// Also list applied, superseded, and discarded records
        #[arg(long)]
        all: bool,
        /// Print change records as JSON
        #[arg(long)]
        json: bool,
    },
    /// Re-stage every stale staged record against the current `.mz` tree
    Rebase {
        /// Path to the piece directory or a `.mz` file (default: `.`)
        path: Option<PathBuf>,
        #[command(flatten)]
        daemon: DaemonFlags,
    },
    /// Withdraw a staged record without applying it (kept under `changes/discarded/`)
    Discard {
        /// ULID of the staged change to discard
        change_ulid: String,
        /// Path to the piece directory or a `.mz` file (default: `.`)
        #[arg(long)]
        path: Option<PathBuf>,
    },
}

pub(crate) fn run(action: ChangesCommand) -> Result<String> {
    match action {
        ChangesCommand::List { path, all, json } => list(
            &crate::cli_collab::resolve_collab_root(path.as_deref())?,
            all,
            json,
        ),
        ChangesCommand::Rebase { path, daemon } => rebase(
            &crate::cli_collab::resolve_collab_root(path.as_deref())?,
            &daemon.choice(),
        ),
        ChangesCommand::Discard { change_ulid, path } => discard(
            &crate::cli_collab::resolve_collab_root(path.as_deref())?,
            &change_ulid,
        ),
    }
}

fn status_word(status: &ChangeStatus) -> String {
    match status {
        ChangeStatus::Staged => "staged".to_owned(),
        ChangeStatus::Applied => "applied".to_owned(),
        ChangeStatus::Superseded { by } => format!("superseded by {by}"),
        ChangeStatus::Discarded => "discarded".to_owned(),
    }
}

fn mutation_text(mutation: &ChangeMutation) -> String {
    match mutation {
        ChangeMutation::Param(op) => format!(
            "{} {} {} -> {}",
            op.node_path, op.param_id, op.from_value, op.to_value
        ),
        ChangeMutation::Score(op) => {
            format!("part {} score edit ({} notes)", op.part_id, op.notes.len())
        }
    }
}

/// Whether a staged record was staged against another tree or revision than the current one.
fn stale(record: &ChangeRecord, digest: &str, revision: u64) -> bool {
    record.base_tree_digest != digest || record.base_revision != revision
}

pub(crate) fn list(root: &Path, all: bool, json: bool) -> Result<String> {
    let store = CollaborationStore::open(root)?;
    let revision = store.revision()?;
    let digest = compute_mz_tree_digest(root)?;
    let records: Vec<(ChangeStatus, ChangeRecord)> = if all {
        store.change_history()?
    } else {
        store
            .list_changes()?
            .into_iter()
            .map(|r| (ChangeStatus::Staged, r))
            .collect()
    };
    if json {
        let entries: Vec<serde_json::Value> = records
            .iter()
            .map(|(status, record)| {
                serde_json::json!({
                    "ulid": record.ulid,
                    "status": status,
                    "stale": *status == ChangeStatus::Staged
                        && stale(record, &digest, revision),
                    "summary": record.summary,
                    "target_file": record.target_file,
                    "base_revision": record.base_revision,
                    "base_tree_digest": record.base_tree_digest,
                    "mutations": record.mutations,
                })
            })
            .collect();
        return Ok(serde_json::to_string_pretty(&serde_json::json!({
            "revision": revision,
            "tree_digest": digest,
            "changes": entries,
        }))?);
    }
    if records.is_empty() {
        return Ok(if all {
            "changes: (none)".to_owned()
        } else {
            "staged changes: (none)".to_owned()
        });
    }
    let mut out = format!(
        "{} ({}), revision {revision}:\n",
        if all { "changes" } else { "staged changes" },
        records.len()
    );
    let mut stale_count = 0;
    for (status, record) in &records {
        let mut state = status_word(status);
        if *status == ChangeStatus::Staged && stale(record, &digest, revision) {
            stale_count += 1;
            state.push_str(", stale");
        }
        // A record staged on the whole project (`.`) names no file.
        let target = record
            .target_file
            .as_deref()
            .filter(|t| !matches!(*t, "." | "./"))
            .map(|t| format!(" in {t}"))
            .unwrap_or_default();
        let mutations: Vec<String> = record.mutations.iter().map(mutation_text).collect();
        out.push_str(&format!(
            "  - [{}] {state}{target}: {} ({})\n",
            record.ulid,
            record.summary,
            mutations.join("; ")
        ));
    }
    if stale_count > 0 {
        out.push_str(&format!(
            "{stale_count} staged change(s) are stale: `mz changes rebase` re-stages them against the current tree\n"
        ));
    }
    Ok(out.trim_end().to_owned())
}

/// What a rebase did, before it is printed.
#[derive(Debug, Default)]
struct Rebased {
    /// `(old id, new id)`.
    restaged: Vec<(String, String)>,
    /// `(id, why it does not resolve against the current tree)`.
    conflicts: Vec<(String, String)>,
}

pub(crate) fn rebase(root: &Path, choice: &DaemonChoice) -> Result<String> {
    let store = CollaborationStore::open(root)?;
    let before: Vec<String> = store.list_changes()?.into_iter().map(|r| r.ulid).collect();
    let digest = compute_mz_tree_digest(root)?;
    // Through the daemon serving the project, fenced by its edit lease, like `mz apply`.
    let mut rebased = match cli_daemon::attach_edit(choice, root, "changes rebase")? {
        Some(mut session) => {
            let conflicted = match session.rebase_changes(&digest)? {
                Fenced::Applied((_, conflicted)) => conflicted,
                Fenced::DuplicateIgnored => Vec::new(),
            };
            let mut conflicts = Vec::new();
            for id in conflicted {
                let record = store.load_change(&id)?;
                let why = store
                    .preview_changes(std::slice::from_ref(&record))?
                    .failures
                    .into_iter()
                    .next()
                    .map(|(_, why)| why)
                    .unwrap_or_else(|| "does not resolve against the current tree".into());
                conflicts.push((id, why));
            }
            Rebased {
                restaged: Vec::new(),
                conflicts,
            }
        }
        None => {
            let (_, conflicts) = store.rebase_changes_explained(&digest)?;
            Rebased {
                restaged: Vec::new(),
                conflicts: conflicts
                    .into_iter()
                    .map(|(id, why)| (id, format!("{why:#}")))
                    .collect(),
            }
        }
    };
    for old in before {
        if let ChangeStatus::Superseded { by } = store.change_status(&old)? {
            rebased.restaged.push((old, by));
        }
    }
    Ok(rebase_report(&rebased))
}

fn rebase_report(rebased: &Rebased) -> String {
    if rebased.restaged.is_empty() && rebased.conflicts.is_empty() {
        return "no staged changes needed rebasing".to_owned();
    }
    let mut out = String::new();
    if !rebased.restaged.is_empty() {
        out.push_str(&format!("rebased {} change(s):\n", rebased.restaged.len()));
        for (old, new) in &rebased.restaged {
            out.push_str(&format!("  {old} -> {new}\n"));
        }
    }
    if !rebased.conflicts.is_empty() {
        out.push_str(&format!(
            "{} change(s) do not apply to the current tree and stay staged (discard them with `mz changes discard <id>`):\n",
            rebased.conflicts.len()
        ));
        for (id, why) in &rebased.conflicts {
            out.push_str(&format!("  {id}: {why}\n"));
        }
    }
    out.trim_end().to_owned()
}

pub(crate) fn discard(root: &Path, change_ulid: &str) -> Result<String> {
    let store = CollaborationStore::open(root)?;
    store.discard_staged_change(change_ulid)?;
    Ok(format!("discarded change {change_ulid}"))
}

/// What `mz apply` prints for a record that is already applied: applying it again changes
/// nothing, and says so. `None` for every other record (including unknown ids, which the
/// apply itself reports).
pub(crate) fn already_applied(root: &Path, change_ulid: &str) -> Result<Option<String>> {
    let store = CollaborationStore::open(root)?;
    Ok(match store.change_status(change_ulid) {
        Ok(ChangeStatus::Applied) => Some(format!(
            "change {change_ulid} is already applied; nothing to do (revision {})",
            store.revision()?
        )),
        _ => None,
    })
}

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "X_cli_changes_tests.rs"]
mod X_cli_changes_tests;
