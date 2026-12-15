//! `mz note`, `mz request`, `mz stage` and `mz apply`: the `.muzdesk/`
//! collaboration records of a project.

use crate::errors::usage;
use crate::{cli_changes, cli_daemon};
use anyhow::{Result, bail};
use muz_proto::{
    AnswerRecord, ChangeMutation, ChangeRecord, NoteRecord, ParamOverrideOp, RequestCandidate,
    RequestRecord,
};
use muz_types::ParamIdx;
use muz_workspace::{CollaborationStore, generate_ulid};
use std::path::{Path, PathBuf};

/// `mz note` arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct NoteCmd {
    /// Path to the piece directory or a `.mz` file (default: `.`)
    path: Option<PathBuf>,
    /// Record a new note with this text (omit to list notes)
    #[arg(long)]
    add: Option<String>,
    /// Anchor the new note to this section (e.g. `chorus#1`)
    #[arg(long)]
    section: Option<String>,
    /// Anchor the new note to this part
    #[arg(long)]
    part: Option<String>,
    /// Print notes as JSON
    #[arg(long)]
    json: bool,
}

/// `mz request` arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct RequestCmd {
    /// Path to the piece directory or a `.mz` file (default: `.`)
    path: Option<PathBuf>,
    /// Create a new listening request with this prompt (omit to list requests)
    #[arg(long, conflicts_with = "answer")]
    prompt: Option<String>,
    /// Hide recommendations during preference voting and omit the automatic first choice
    #[arg(long, requires = "prompt")]
    blind: bool,
    /// Add `id:label[:audio_path][:recommended|false]` (repeat for each option)
    #[arg(long = "candidate", requires = "prompt")]
    candidates: Vec<String>,
    /// Record an answer for this request ULID
    #[arg(long)]
    answer: Option<String>,
    /// Choose this candidate id when recording an answer (requires `--answer`)
    #[arg(long, requires = "answer")]
    pick: Option<String>,
    /// Attach a comment when recording an answer (requires `--answer`)
    #[arg(long, requires = "answer")]
    comment: Option<String>,
    /// Print requests and answers as JSON
    #[arg(long)]
    json: bool,
}

/// `mz stage` arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct StageCmd {
    /// Path to the `.mz` file or piece directory to edit
    path: PathBuf,
    /// Short human-readable summary of the change
    #[arg(long)]
    summary: String,
    /// Target device or node path (e.g. `lead.comp`)
    #[arg(long)]
    node: String,
    /// Parameter id to change (e.g. `gain_db`)
    #[arg(long)]
    param: String,
    /// Expected current value of the parameter
    #[arg(long, allow_hyphen_values = true)]
    from: f32,
    /// New value to write for the parameter
    #[arg(long, allow_hyphen_values = true)]
    to: f32,
    /// Numeric parameter index on the target device
    #[arg(long, default_value_t = 0)]
    param_idx: u16,
    /// Edit this bus even though more than one track feeds it (repeatable)
    #[arg(long = "acknowledge-bus")]
    acknowledge_bus: Vec<String>,
    /// Give just this track, bus or device a literal value
    #[arg(long, conflicts_with = "linked")]
    local: bool,
    /// Approve the exact linked controls shown by the previous stage attempt
    #[arg(long, value_name = "REVIEW_ID")]
    linked: Option<String>,
}

/// `mz apply` arguments.
#[derive(Debug, clap::Args)]
pub(crate) struct ApplyCmd {
    /// ULID of the staged change to apply
    change_ulid: String,
    /// Path to the piece directory or a `.mz` file (default: `.`)
    #[arg(long)]
    path: Option<PathBuf>,
    #[command(flatten)]
    daemon: cli_daemon::DaemonFlags,
}

/// `mz note`.
pub(crate) fn run_note_cmd(cmd: NoteCmd) -> Result<()> {
    let root = resolve_collab_root(cmd.path.as_deref())?;
    let out = run_note(&root, cmd.add.as_deref(), cmd.section, cmd.part, cmd.json)?;
    crate::cli_output::report(out)
}

/// `mz request`.
pub(crate) fn run_request_cmd(cmd: RequestCmd) -> Result<()> {
    let root = resolve_collab_root(cmd.path.as_deref())?;
    let out = run_request(&root, cmd)?;
    crate::cli_output::report(out)
}

/// `mz stage`.
pub(crate) fn run_stage_cmd(cmd: StageCmd) -> Result<()> {
    let root = resolve_collab_root(Some(&cmd.path))?;
    let target_file = collab_target_file(&cmd.path);
    let op = ParamOverrideOp {
        scope: cmd.local.then_some(muz_proto::ParamScope::Local),
        node_path: cmd.node,
        param: ParamIdx(cmd.param_idx),
        param_id: cmd.param,
        from_value: cmd.from,
        to_value: cmd.to,
    };
    let out = run_stage_param(
        &root,
        cmd.summary,
        op,
        target_file,
        cmd.acknowledge_bus,
        cmd.linked.as_deref(),
    )?;
    crate::cli_output::report(out)
}

/// `mz apply`: through the project's daemon when one runs.
pub(crate) fn run_apply_cmd(cmd: ApplyCmd) -> Result<()> {
    let root = resolve_collab_root(cmd.path.as_deref())?;
    let out = cli_daemon::apply(&cmd.daemon.choice(), &root, &cmd.change_ulid)?;
    crate::cli_output::report(out)
}

pub(crate) fn resolve_collab_root(path: Option<&Path>) -> Result<PathBuf> {
    let target = path.unwrap_or_else(|| Path::new("."));
    if target.is_dir() {
        return Ok(target.to_path_buf());
    }
    if target.is_file() {
        return Ok(target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf());
    }
    Err(usage(format!(
        "collaboration root does not exist: {}",
        target.display()
    )))
}

pub fn run_note(
    root: &Path,
    add_body: Option<&str>,
    section: Option<String>,
    part_id: Option<String>,
    json: bool,
) -> Result<String> {
    let store = CollaborationStore::open(root)?;
    if let Some(body) = add_body {
        let rev = store.revision()?;
        let rec = NoteRecord {
            ulid: generate_ulid(),
            base_revision: rev,
            section,
            span: None,
            part_id,
            body: body.to_owned(),
            attached_changes: Vec::new(),
        };
        store.write_note(&rec)?;
        if json {
            return Ok(serde_json::to_string_pretty(&rec)?);
        }
        return Ok(format!(
            "recorded note {} (rev {}): {}",
            rec.ulid, rec.base_revision, rec.body
        ));
    }
    let notes = store.list_notes()?;
    if json {
        return Ok(serde_json::to_string_pretty(&notes)?);
    }
    if notes.is_empty() {
        return Ok("notes: (none)".to_owned());
    }
    let mut out = format!("notes ({}):\n", notes.len());
    for n in &notes {
        out.push_str(&format!(
            "  - [{}] rev={} sec={} part={}: {}\n",
            n.ulid,
            n.base_revision,
            n.section.as_deref().unwrap_or("-"),
            n.part_id.as_deref().unwrap_or("-"),
            n.body
        ));
    }
    Ok(out.trim_end().to_owned())
}

fn request_candidates(specs: &[String], blind: bool) -> Result<Vec<RequestCandidate>> {
    let mut candidates = Vec::with_capacity(specs.len());
    let mut ids = std::collections::BTreeSet::new();
    let mut explicit = false;
    let mut first_declined = false;
    for spec in specs {
        let mut fields = spec.split(':');
        let id = fields.next().unwrap_or_default().trim();
        let label = fields.next().unwrap_or(id).trim();
        if id.is_empty() || label.is_empty() || !ids.insert(id) {
            return Err(usage(format!(
                "each candidate needs a unique ID and a label, check `{spec}`"
            )));
        }
        let audio_path = fields.next().filter(|s| !s.is_empty()).map(str::to_owned);
        let recommended = match fields.next() {
            None => false,
            Some("recommended" | "rec" | "true" | "1") => {
                if explicit {
                    return Err(usage("only one candidate can be recommended"));
                }
                explicit = true;
                true
            }
            Some("false" | "0") => {
                first_declined |= candidates.is_empty();
                false
            }
            Some(_) => {
                return Err(usage(format!(
                    "use `recommended` or `false` as the last field of candidate `{id}`"
                )));
            }
        };
        if fields.next().is_some() {
            return Err(usage(format!("too many fields in candidate `{id}`")));
        }
        candidates.push(RequestCandidate {
            id: id.to_owned(),
            label: label.to_owned(),
            audio_path,
            recommended,
        });
    }
    if !blind && !explicit && !first_declined && candidates.len() > 1 {
        candidates[0].recommended = true;
    }
    Ok(candidates)
}

pub(crate) fn run_request(root: &Path, cmd: RequestCmd) -> Result<String> {
    let RequestCmd {
        prompt,
        candidates: specs,
        blind,
        answer: answer_for,
        pick,
        comment,
        json,
        ..
    } = cmd;
    let store = CollaborationStore::open(root)?;
    if let Some(request_ulid) = answer_for {
        if pick.is_none() && comment.is_none() {
            return Err(usage(
                "an answer needs `--pick <candidate>`, `--comment <text>`, or both",
            ));
        }
        let ans = AnswerRecord {
            ulid: generate_ulid(),
            request_ulid: request_ulid.clone(),
            chosen_candidate_id: pick.clone(),
            comment,
        };
        store.write_answer(&ans)?;
        if json {
            return Ok(serde_json::to_string_pretty(&ans)?);
        }
        let what = match &pick {
            Some(candidate) => format!("picked {candidate}"),
            None => "comment only".to_owned(),
        };
        return Ok(format!(
            "recorded answer {} for request {request_ulid}: {what}",
            ans.ulid
        ));
    }
    if let Some(prompt_text) = prompt {
        let rev = store.revision()?;
        let candidates = request_candidates(&specs, blind)?;
        let req = RequestRecord {
            blind,
            ulid: generate_ulid(),
            base_revision: rev,
            prompt: prompt_text,
            candidates,
        };
        store.write_request(&req)?;
        if json {
            return Ok(serde_json::to_string_pretty(&req)?);
        }
        return Ok(format!(
            "recorded request {} (rev {}, {} candidates): {}",
            req.ulid,
            req.base_revision,
            req.candidates.len(),
            req.prompt
        ));
    }
    let requests = store.list_requests()?;
    let answers = store.list_answers()?;
    if json {
        return Ok(serde_json::to_string_pretty(&serde_json::json!({
            "requests": requests,
            "answers": answers,
        }))?);
    }
    if requests.is_empty() {
        return Ok("requests: (none)".to_owned());
    }
    let mut out = format!("requests ({}):\n", requests.len());
    for r in &requests {
        let ans_summary = answers
            .iter()
            .filter(|a| a.request_ulid == r.ulid)
            .map(|a| a.chosen_candidate_id.as_deref().unwrap_or("comment"))
            .collect::<Vec<_>>();
        let ans_summary = if ans_summary.is_empty() {
            "none".to_owned()
        } else {
            ans_summary.join(", ")
        };
        out.push_str(&format!(
            "  - [{}] rev={} ({} candidates, answers: {ans_summary}): {}\n",
            r.ulid,
            r.base_revision,
            r.candidates.len(),
            r.prompt
        ));
    }
    Ok(out.trim_end().to_owned())
}

/// The `target_file` of a change staged from `path` (the argument `resolve_collab_root` takes):
/// the file's name when it is a file, `.` when it is the root directory itself.
pub(crate) fn collab_target_file(path: &Path) -> Option<String> {
    if path.is_dir() {
        return Some(".".into());
    }
    path.file_name().and_then(|n| n.to_str()).map(str::to_owned)
}

/// Stage one parameter edit. It is resolved against the current tree first, exactly as
/// `mz apply` would resolve it, so an unknown node or parameter, a stale `from` value or an
/// unacknowledged shared bus is refused now instead of at apply time.
pub fn run_stage_param(
    root: &Path,
    summary: String,
    op: ParamOverrideOp,
    target_file: Option<String>,
    acknowledged_shared_buses: Vec<String>,
    linked: Option<&str>,
) -> Result<String> {
    let store = CollaborationStore::open(root)?;
    let rev = store.revision()?;
    let digest = store.base_digest(target_file.as_deref())?;
    let mut change = ChangeRecord {
        ulid: generate_ulid(),
        base_revision: rev,
        base_tree_digest: digest,
        summary,
        target_file,
        acknowledged_shared_buses,
        mutations: vec![ChangeMutation::Param(op)],
    };
    if let Some(impact) = store.review_param(&change)? {
        use sha2::{Digest, Sha256};
        let key = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(&impact, &change.mutations))?)
        );
        let id = &key[..16];
        if linked != Some(id) {
            bail!(
                "This binding moves several controls.\n{impact}\nUse --local for this control alone where possible, or --linked {id} to approve all listed changes."
            );
        }
        let ChangeMutation::Param(op) = &mut change.mutations[0] else {
            unreachable!()
        };
        op.scope = Some(muz_proto::ParamScope::Linked(impact));
        store.review_param(&change)?;
    } else if linked.is_some() {
        bail!("This edit no longer has the reviewed linked scope. Review the source again.");
    }
    store.stage_change(&change)?;
    Ok(format!("staged change {}", change.ulid))
}

pub fn run_apply(root: &Path, change_ulid: &str) -> Result<String> {
    if let Some(report) = cli_changes::already_applied(root, change_ulid)? {
        return Ok(report);
    }
    let t0 = std::time::Instant::now();
    let store = CollaborationStore::open(root)?;
    let new_rev = store.apply_staged_change(change_ulid, 0, None)?;
    Ok(apply_report(change_ulid, new_rev, t0))
}

/// What `mz apply` prints, in-process or through the daemon.
pub(crate) fn apply_report(change_ulid: &str, new_rev: u64, t0: std::time::Instant) -> String {
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
    format!("applied change {change_ulid} -> revision {new_rev} ({elapsed_ms:.2} ms)")
}
