use crate::paths::{digest, tree};
use anyhow::{Result, ensure};
use muz_proto::*;
use muz_syntax::Item;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
pub fn generate_ulid() -> String {
    static LAST: Mutex<u128> = Mutex::new(0);
    let mut last = LAST.lock().unwrap();
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let candidate = (time.as_millis() << 80)
        | ((std::process::id() as u128) << 48)
        | time.subsec_nanos() as u128;
    *last = candidate.max(*last + 1);
    let mut n = *last;
    let mut text = [0; 26];
    for b in text.iter_mut().rev() {
        *b = ALPHABET[(n & 31) as usize];
        n >>= 5;
    }
    String::from_utf8(text.to_vec()).unwrap()
}
fn valid(id: &str) -> bool {
    id.len() == 26 && id.as_bytes()[0] <= b'7' && id.bytes().all(|b| ALPHABET.contains(&b))
}
#[derive(Default, Serialize, Deserialize)]
struct State {
    revision: u64,
    applied: BTreeSet<String>,
    superseded: BTreeMap<String, String>,
}

pub struct CollaborationStore {
    root: PathBuf,
    desk: PathBuf,
}

mod desk_changes;
pub use desk_changes::ChangePreview;

fn directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists && fs::symlink_metadata(path)?.is_dir() =>
        {
            Ok(())
        }
        other => other,
    }
}
fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(toml::from_str(&fs::read_to_string(path)?)?)
}

struct Temp(PathBuf);
impl Temp {
    fn write(parent: &Path, data: &[u8]) -> Result<Self> {
        let path = parent.join(format!(".tmp-{}", generate_ulid()));
        let mut file = File::create_new(&path)?;
        let temp = Self(path);
        file.write_all(data)?;
        Ok(temp)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

macro_rules! records {
    ($write:ident, $list:ident, $kind:literal, $ty:ty) => {
        pub fn $write(&self, record: &$ty) -> Result<()> {
            let _lock = self.lock()?;
            let path = self.record_path($kind, &record.ulid)?;
            let tmp = Temp::write(path.parent().unwrap(), toml::to_string(record)?.as_bytes())?;
            Ok(fs::hard_link(&tmp.0, path)?)
        }
        pub fn $list(&self) -> Result<Vec<$ty>> {
            let _lock = self.lock()?;
            self.list($kind)
        }
    };
}

#[derive(Serialize, Deserialize)]
struct Update {
    path: PathBuf,
    contents: String,
}
struct Prepared {
    temp: Temp,
    dest: PathBuf,
    immutable: bool,
}

impl CollaborationStore {
    pub fn open(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        let desk = root.join(".muzdesk");
        directory(&desk)?;
        for kind in ["notes", "requests", "answers", "changes"] {
            directory(&desk.join(kind))?;
        }
        let store = Self { root, desk };
        drop(store.lock()?);
        Ok(store)
    }
    fn lock(&self) -> Result<File> {
        let file = File::open(&self.desk)?;
        file.lock()?;
        let journal = self.desk.join("pending.json");
        match fs::read(&journal) {
            Ok(bytes) => {
                let updates = serde_json::from_slice::<Vec<Update>>(&bytes)?;
                self.publish(self.prepare(&updates)?)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        Ok(file)
    }
    // Publish state last. A process interrupted between renames leaves its redo journal
    // for the next lock holder, including independently opened CLI store handles.
    fn prepare(&self, updates: &[Update]) -> Result<Vec<Prepared>> {
        let mut prepared = Vec::with_capacity(updates.len());
        for update in updates {
            let rel = &update.path;
            ensure!(
                rel.components().all(|c| matches!(c, Component::Normal(_))),
                "store.path"
            );
            let immutable = rel.parent() == Some(Path::new(".muzdesk/changes"))
                && rel.extension().is_some_and(|e| e == "toml")
                && rel.file_stem().and_then(|s| s.to_str()).is_some_and(valid);
            ensure!(
                immutable
                    || rel == Path::new(".muzdesk/state.toml")
                    || (!rel.starts_with(".muzdesk") && rel.extension().is_some_and(|e| e == "mz")),
                "store.path"
            );
            let dest = self.root.join(rel);
            let parent = dest.parent().unwrap();
            ensure!(parent.canonicalize()? == parent, "store.path");
            let tmp = Temp::write(parent, update.contents.as_bytes())?;
            match fs::symlink_metadata(&dest) {
                Ok(meta) => {
                    ensure!(meta.is_file(), "store.path");
                    if immutable {
                        ensure!(
                            fs::read(&dest)? == update.contents.as_bytes(),
                            "store.collision"
                        );
                        continue;
                    }
                    fs::set_permissions(&tmp.0, meta.permissions())?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            prepared.push(Prepared {
                temp: tmp,
                dest,
                immutable,
            });
        }
        Ok(prepared)
    }
    fn publish(&self, prepared: Vec<Prepared>) -> Result<()> {
        for file in prepared {
            if file.immutable {
                fs::hard_link(&file.temp.0, &file.dest)?;
            } else {
                fs::rename(&file.temp.0, &file.dest)?;
            }
        }
        Ok(fs::remove_file(self.desk.join("pending.json"))?)
    }
    fn commit(&self, state: &State, mut updates: Vec<Update>, base: &str) -> Result<()> {
        updates.push(Update {
            path: ".muzdesk/state.toml".into(),
            contents: toml::to_string(state)?,
        });
        let journal = Temp::write(&self.desk, &serde_json::to_vec(&updates)?)?;
        let prepared = self.prepare(&updates)?;
        ensure!(
            crate::compute_mz_tree_digest(&self.root)? == base,
            FenceError::DirtySourceTreeMismatch
        );
        fs::rename(&journal.0, self.desk.join("pending.json"))?;
        self.publish(prepared)
    }
    fn state(&self) -> Result<State> {
        match fs::read_to_string(self.desk.join("state.toml")) {
            Ok(s) => Ok(toml::from_str(&s)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e.into()),
        }
    }
    pub(crate) fn compile_snapshot(
        &self,
        path: &Path,
    ) -> Result<(u64, muz_score::CompiledWorkspace)> {
        let _lock = self.lock()?;
        let revision = self.state()?.revision;
        let ws = muz_score::compile_target(path).map_err(|errors| anyhow::anyhow!("{errors:?}"))?;
        Ok((revision, ws))
    }
    pub(crate) fn snapshot(&self) -> Result<DaemonResponse> {
        let _lock = self.lock()?;
        Ok(DaemonResponse::CollaborationSnapshot {
            notes: self.list("notes")?,
            requests: self.list("requests")?,
            answers: self.list("answers")?,
            changes: self.list("changes")?,
        })
    }
    pub fn revision(&self) -> Result<u64> {
        let _lock = self.lock()?;
        Ok(self.state()?.revision)
    }
    fn record_path(&self, kind: &str, id: &str) -> Result<PathBuf> {
        ensure!(valid(id), "store.ulid");
        Ok(self.desk.join(kind).join(format!("{id}.toml")))
    }
    fn list<T: DeserializeOwned>(&self, kind: &str) -> Result<Vec<T>> {
        let mut paths = Vec::new();
        for entry in fs::read_dir(self.desk.join(kind))? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "toml") {
                ensure!(entry.file_type()?.is_file(), "store.path");
                paths.push(path);
            }
        }
        paths.sort();
        paths.iter().map(|path| read(path)).collect()
    }
    records!(write_note, list_notes, "notes", NoteRecord);
    records!(write_request, list_requests, "requests", RequestRecord);
    records!(write_answer, list_answers, "answers", AnswerRecord);
    records!(stage_change, list_changes, "changes", ChangeRecord);
    pub fn load_change(&self, id: &str) -> Result<ChangeRecord> {
        let _lock = self.lock()?;
        read(&self.record_path("changes", id)?)
    }
    pub fn apply_staged_change(
        &self,
        id: &str,
        client_id: u64,
        edit_holder: Option<u64>,
    ) -> Result<u64> {
        if let Some(holder_client_id) = edit_holder.filter(|h| *h != client_id) {
            return Err(FenceError::ActiveAgentLease { holder_client_id }.into());
        }
        let _lock = self.lock()?;
        let mut state = self.state()?;
        let change: ChangeRecord = read(&self.record_path("changes", id)?)?;
        ensure!(!state.superseded.contains_key(id), "store.superseded");
        if state.applied.contains(id) {
            return Ok(state.revision);
        }
        let files = tree(&self.root)?;
        ensure!(
            digest(&files) == change.base_tree_digest,
            FenceError::DirtySourceTreeMismatch
        );
        ensure!(
            state.revision == change.base_revision,
            FenceError::StaleRevision {
                current: state.revision,
                received: change.base_revision
            }
        );
        let updates = self.resolve(&files, &change)?;
        state.applied.insert(id.to_owned());
        state.revision += 1;
        self.commit(&state, updates, &change.base_tree_digest)?;
        Ok(state.revision)
    }
    fn resolve(&self, files: &[(PathBuf, Vec<u8>)], change: &ChangeRecord) -> Result<Vec<Update>> {
        let mut edits: BTreeMap<PathBuf, String> = BTreeMap::new();
        for mutation in &change.mutations {
            let mut target = None;
            for (path, data) in files {
                let src = match edits.get(path) {
                    Some(s) => s,
                    None => std::str::from_utf8(data)?,
                };
                let parsed = muz_syntax::parse("<anchor>", src);
                for item in &parsed.file.items {
                    let matches = match mutation {
                        ChangeMutation::Param(op) => {
                            let name = match item {
                                Item::Track(d) => &d.name,
                                Item::Bus(d) => &d.name,
                                Item::Patch(d) => &d.name,
                                Item::Let(d) => &d.name,
                                _ => continue,
                            };
                            op.node_path.split('.').next() == Some(name.name.as_str())
                        }
                        ChangeMutation::Score(op) => match item {
                            Item::Part(part) if part.name.name == op.part_id => {
                                match (&part.section, op.occurrence.0.first()) {
                                    (Some(section), Some(key)) if section.occurrence.is_some() => {
                                        section.display_key() == *key
                                    }
                                    (Some(section), Some(key)) => {
                                        key.split('#').next() == Some(&section.name)
                                    }
                                    _ => true,
                                }
                            }
                            _ => false,
                        },
                    };
                    if !matches {
                        continue;
                    }
                    ensure!(parsed.diagnostics.is_empty(), "store.invalid_anchor");
                    ensure!(target.is_none(), "store.ambiguous_anchor");
                    let updated = match mutation {
                        ChangeMutation::Param(op) => {
                            verify_param_node(item, op)?;
                            let span = item.span();
                            let range = span.start as usize..span.end as usize;
                            let owner = muz_types::ControlOwner::ExclusiveTrack {
                                part_id: op.node_path.clone(),
                            };
                            let result =
                                muz_score::put_param_iso(&src[range.clone()], op, &owner, None)
                                    .map_err(|_| anyhow::anyhow!("store.param_anchor"))?;
                            let mut out = src.to_string();
                            out.replace_range(range, &result.updated_source);
                            out
                        }
                        ChangeMutation::Score(op) => {
                            let ws = muz_score::compile_target(&self.root.join(path))
                                .map_err(|_| anyhow::anyhow!("store.score_anchor"))?;
                            let spine = &ws.topology.spine;
                            if let Some(key) = op.occurrence.0.first() {
                                ensure!(
                                    spine.sections.iter().any(|s| &s.id == key),
                                    "store.section_anchor"
                                );
                            }
                            let one = ChangeRecord {
                                mutations: vec![mutation.clone()],
                                ..change.clone()
                            };
                            muz_score::apply_change_to_source(src, &one, spine)
                                .map_err(|_| anyhow::anyhow!("store.score_anchor"))?
                                .0
                        }
                    };
                    target = Some((path.clone(), updated));
                }
            }
            let (path, src) = target.ok_or_else(|| anyhow::anyhow!("store.missing_anchor"))?;
            edits.insert(path, src);
        }
        Ok(edits
            .into_iter()
            .map(|(path, contents)| Update { path, contents })
            .collect())
    }
    pub fn rebase_changes(&self, new_tree_digest: &str) -> Result<(Vec<String>, Vec<String>)> {
        let _lock = self.lock()?;
        let files = tree(&self.root)?;
        ensure!(
            digest(&files) == new_tree_digest,
            FenceError::DirtySourceTreeMismatch
        );
        let mut state = self.state()?;
        let mut rebased = Vec::new();
        let mut conflicts = Vec::new();
        let mut updates = Vec::new();
        for mut change in self.list::<ChangeRecord>("changes")? {
            if state.applied.contains(&change.ulid)
                || state.superseded.contains_key(&change.ulid)
                || (change.base_tree_digest == new_tree_digest
                    && change.base_revision == state.revision)
            {
                continue;
            }
            if self.resolve(&files, &change).is_err() {
                conflicts.push(change.ulid);
                continue;
            }
            let id = generate_ulid();
            state.superseded.insert(change.ulid, id.clone());
            change.ulid = id.clone();
            change.base_tree_digest = new_tree_digest.to_owned();
            change.base_revision = state.revision;
            updates.push(Update {
                path: Path::new(".muzdesk/changes").join(format!("{id}.toml")),
                contents: toml::to_string(&change)?,
            });
            rebased.push(id);
        }
        if !updates.is_empty() {
            self.commit(&state, updates, new_tree_digest)?;
        }
        Ok((rebased, conflicts))
    }
}

// The score lens accepts short device names. Check uniqueness before its first-match lookup.
fn verify_param_node(item: &Item, op: &ParamOverrideOp) -> Result<()> {
    let Some((_, qualifier)) = op.node_path.split_once('.') else {
        return Ok(());
    };
    let mut devices = match item {
        Item::Track(track) => std::slice::from_ref(&track.device)
            .iter()
            .chain(track.inserts.iter()),
        Item::Bus(bus) => [].iter().chain(bus.inserts.iter()),
        _ => anyhow::bail!("store.param_anchor"),
    };
    let short = qualifier.split('.').next().unwrap();
    let mut candidates = devices
        .by_ref()
        .filter_map(|device| match &device.kind {
            muz_syntax::ExprKind::Call { callee, .. } => muz_sema::expr_dotted_name(callee),
            _ => None,
        })
        .filter(|name| {
            name == short
                || name.starts_with(&format!("{short}."))
                || name.ends_with(&format!(".{short}"))
        });
    let device = candidates
        .next()
        .ok_or_else(|| anyhow::anyhow!("store.param_anchor"))?;
    ensure!(candidates.next().is_none(), "store.ambiguous_anchor");
    ensure!(
        !qualifier.contains('.') || device == qualifier,
        "store.param_anchor"
    );
    Ok(())
}
