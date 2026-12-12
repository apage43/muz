//! `.muzdesk/` collaboration store: immutable ULID records, the staged-change lifecycle, and
//! the CAS-guarded, journalled, durable `apply` of staged changes onto `.mz` sources.
//!
//! Layout under `<root>/.muzdesk/`:
//! * `notes/`, `requests/`, `answers/` — immutable `<ulid>.toml` records.
//! * `changes/<ulid>.toml` — staged changes; `changes/applied/`, `changes/superseded/` and
//!   `changes/discarded/` hold the same immutable record once it leaves the staged state.
//! * `operations/` — immutable receipts for fenced commands, keyed by client and operation.
//! * `state.toml` — revision counter and the applied / superseded / discarded sets.
//! * `pending.json` — redo journal of an in-flight commit; `tmp/` — temporary files.

use crate::paths::{digest, read_files, tree};
use anyhow::{Result, ensure};
use muz_proto::*;
use muz_score::{CompileSession, CompiledWorkspace, LensEditError};
use muz_types::Diagnostic;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::{self, File},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

/// What a commit re-checks just before publishing: the whole `.mz` tree, or the files a change
/// was based on, against a digest.
#[derive(Clone, Copy)]
enum Fence<'a> {
    Tree(&'a str),
    Target(Option<&'a Path>, &'a str),
}

impl Fence<'_> {
    fn digest(&self) -> &str {
        match self {
            Self::Tree(d) | Self::Target(_, d) => d,
        }
    }
}

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

fn random_80() -> u128 {
    let mut buf = [0u8; 10];
    let mut filled = 0;
    while filled < buf.len() {
        // SAFETY: the pointer and length describe the unfilled tail of `buf`.
        let n =
            unsafe { libc::getrandom(buf[filled..].as_mut_ptr().cast(), buf.len() - filled, 0) };
        if n > 0 {
            filled += n as usize;
        } else if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            // No kernel randomness: fall back to the hasher's per-process random keys.
            use std::hash::{BuildHasher, Hasher};
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u128(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos(),
            );
            let a = h.finish() as u128;
            h.write_u64(a as u64);
            return ((a << 64) | h.finish() as u128) & ((1 << 80) - 1);
        }
    }
    buf.iter().fold(0u128, |acc, b| (acc << 8) | *b as u128)
}

/// A ULID: 48-bit Unix-millisecond timestamp and 80 random bits, Crockford base32.
/// Identifiers made in the same millisecond by one process increase monotonically.
pub fn generate_ulid() -> String {
    static LAST: Mutex<(u64, u128)> = Mutex::new((0, 0));
    let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
        & ((1 << 48) - 1);
    let (ms, rand) = if now > last.0 {
        (now, random_80())
    } else if last.1 + 1 < (1 << 80) {
        (last.0, last.1 + 1)
    } else {
        (last.0 + 1, random_80())
    };
    *last = (ms, rand);
    encode_id(((ms as u128) << 80) | rand)
}

fn encode_id(mut n: u128) -> String {
    let mut text = [0; 26];
    for b in text.iter_mut().rev() {
        *b = ALPHABET[(n & 31) as usize];
        n >>= 5;
    }
    String::from_utf8(text.to_vec()).expect("ASCII alphabet")
}

fn valid(id: &str) -> bool {
    id.len() == 26 && id.as_bytes()[0] <= b'7' && id.bytes().all(|b| ALPHABET.contains(&b))
}

// Store errors come back on the cold apply path; boxing a variant would make
// matching on them awkward for no gain.
#[allow(clippy::result_large_err)]
fn check_id(id: &str) -> Result<(), StoreError> {
    if valid(id) {
        Ok(())
    } else {
        Err(StoreError::InvalidId { id: id.to_owned() })
    }
}

/// Where a change record is in its lifecycle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeStatus {
    Staged,
    Applied,
    Superseded { by: String },
    Discarded,
}

impl ChangeStatus {
    fn dir(&self) -> &'static str {
        match self {
            Self::Staged => "changes",
            Self::Applied => "changes/applied",
            Self::Superseded { .. } => "changes/superseded",
            Self::Discarded => "changes/discarded",
        }
    }
}

const CHANGE_DIRS: [&str; 4] = [
    "changes",
    "changes/applied",
    "changes/superseded",
    "changes/discarded",
];

/// Typed failure of a store operation. Each variant names the record, file, node, parameter or
/// part involved; [`StoreError::code`] gives a stable machine code.
#[derive(Debug)]
pub enum StoreError {
    /// The id is not a record id (a 26-character ULID).
    InvalidId {
        id: String,
    },
    /// The change is not in the staged state (unknown id, or already applied or discarded).
    NotStaged {
        id: String,
    },
    Superseded {
        id: String,
        by: String,
    },
    Discarded {
        id: String,
    },
    /// A record with this id exists with different contents; records are immutable.
    RecordExists {
        id: String,
    },
    /// A replacement must carry a new id.
    SameId {
        id: String,
    },
    /// An answer names a request that is not recorded.
    UnknownRequest {
        request: String,
    },
    /// An answer picks a candidate the request does not offer.
    UnknownCandidate {
        request: String,
        candidate: String,
        candidates: Vec<String>,
    },
    /// The record's `target_file` is not a `.mz` file under the collaboration root.
    TargetFile {
        file: String,
    },
    /// No candidate `.mz` file declares the item a mutation edits.
    MissingAnchor {
        anchor: String,
    },
    /// Several candidate files declare it.
    AmbiguousAnchor {
        anchor: String,
        files: Vec<PathBuf>,
    },
    /// The file declaring the anchor has syntax errors (`diagnostics`, with spans) or is not
    /// UTF-8 (`diagnostics` empty).
    InvalidAnchor {
        file: PathBuf,
        diagnostics: Vec<Diagnostic>,
    },
    /// A parameter mutation was refused.
    Param {
        file: PathBuf,
        node: String,
        param: String,
        source: LensEditError,
    },
    /// A score mutation was refused.
    Score {
        file: PathBuf,
        part: String,
        source: LensEditError,
    },
    /// The project does not compile before the change, so it cannot be resolved.
    BaseDoesNotCompile {
        file: PathBuf,
        diagnostics: Vec<Diagnostic>,
    },
    /// The edited project does not compile; nothing was written.
    EditedProjectDoesNotCompile {
        file: PathBuf,
        diagnostics: Vec<Diagnostic>,
    },
    /// The file a commit would replace has other hard links (`links` in all). Replacing it by
    /// rename would detach it from them, so nothing was written.
    HardLinked {
        file: PathBuf,
        links: u64,
    },
    /// An extended attribute of the file a commit would replace could not be carried over to
    /// the replacement, so nothing was written.
    Xattr {
        file: PathBuf,
        name: String,
        source: io::Error,
    },
}

impl StoreError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidId { .. } => "store.ulid",
            Self::NotStaged { .. } => "store.not_staged",
            Self::Superseded { .. } => "store.superseded",
            Self::Discarded { .. } => "store.discarded",
            Self::RecordExists { .. } => "store.collision",
            Self::SameId { .. } => "store.same_id",
            Self::UnknownRequest { .. } => "store.unknown_request",
            Self::UnknownCandidate { .. } => "store.unknown_candidate",
            Self::TargetFile { .. } => "store.target_file",
            Self::MissingAnchor { .. } => "store.missing_anchor",
            Self::AmbiguousAnchor { .. } => "store.ambiguous_anchor",
            Self::InvalidAnchor { .. } => "store.invalid_anchor",
            Self::Param { .. } => "store.param_anchor",
            Self::Score { .. } => "store.score_anchor",
            Self::BaseDoesNotCompile { .. } => "store.base_compile",
            Self::EditedProjectDoesNotCompile { .. } => "store.edited_compile",
            Self::HardLinked { .. } => "store.hard_linked",
            Self::Xattr { .. } => "store.xattr",
        }
    }
}

fn first_error(diagnostics: &[Diagnostic]) -> String {
    diagnostics
        .iter()
        .find(|d| d.severity == muz_types::DiagnosticSeverity::Error)
        .or(diagnostics.first())
        .map(|d| format!("{}: error[{}]: {}", d.file, d.code, d.message))
        .unwrap_or_default()
}

/// How a message names a record's compile entry: the root directory itself is the empty path.
fn entry_name(file: &Path) -> String {
    if file.as_os_str().is_empty() {
        "the project".to_owned()
    } else {
        file.display().to_string()
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = self.code();
        match self {
            Self::InvalidId { id } => {
                write!(
                    f,
                    "{code}: `{id}` is not a valid record id (expected a 26-character ULID)"
                )
            }
            Self::NotStaged { id } => write!(f, "{code}: change `{id}` is not staged"),
            Self::Superseded { id, by } => {
                write!(f, "{code}: change `{id}` was replaced by `{by}`")
            }
            Self::Discarded { id } => write!(f, "{code}: change `{id}` was discarded"),
            Self::RecordExists { id } => {
                write!(
                    f,
                    "{code}: record {id} already exists with different contents"
                )
            }
            Self::SameId { id } => write!(f, "{code}: replacement for `{id}` needs a new id"),
            Self::UnknownRequest { request } => write!(f, "{code}: unknown request `{request}`"),
            Self::UnknownCandidate {
                request,
                candidate,
                candidates,
            } => write!(
                f,
                "{code}: request {request} has no candidate `{candidate}`; candidates: {}",
                candidates.join(", ")
            ),
            Self::TargetFile { file } => {
                write!(
                    f,
                    "{code}: `{file}` is not a `.mz` file under the collaboration root"
                )
            }
            Self::MissingAnchor { anchor } => {
                write!(f, "{code}: no `.mz` file declares `{anchor}`")
            }
            Self::AmbiguousAnchor { anchor, files } => {
                let files: Vec<String> = files.iter().map(|p| p.display().to_string()).collect();
                write!(
                    f,
                    "{code}: `{anchor}` is declared in multiple files: {}",
                    files.join(", ")
                )
            }
            Self::InvalidAnchor { file, diagnostics } if diagnostics.is_empty() => {
                write!(f, "{code}: `{}` is not valid UTF-8", file.display())
            }
            Self::InvalidAnchor { file, diagnostics } => write!(
                f,
                "{code}: {} does not parse: {}",
                file.display(),
                first_error(diagnostics)
            ),
            Self::Param {
                file,
                node,
                param,
                source,
            } => write!(
                f,
                "{code}: {}: `{node}` `{param}`: {source}",
                file.display()
            ),
            Self::Score { file, part, source } => {
                write!(f, "{code}: {}: part `{part}`: {source}", file.display())
            }
            Self::BaseDoesNotCompile { file, diagnostics } => write!(
                f,
                "{code}: {} does not compile before the change: {}",
                entry_name(file),
                first_error(diagnostics)
            ),
            Self::EditedProjectDoesNotCompile { file, diagnostics } => write!(
                f,
                "{code}: the change would break {}: {}",
                entry_name(file),
                first_error(diagnostics)
            ),
            Self::HardLinked { file, links } => write!(
                f,
                "{code}: {} has {links} hard links; replacing it would split them",
                file.display()
            ),
            Self::Xattr { file, name, source } => write!(
                f,
                "{code}: {}: cannot copy extended attribute `{name}`: {source}",
                file.display()
            ),
        }
    }
}

/// The message of every variant already ends with the text of its `source` field, so no
/// variant reports it again as an error source (an error chain would print it twice: in
/// `Caused by:`, in `{:#}` and in daemon error messages).
impl std::error::Error for StoreError {}

#[derive(Default, Serialize, Deserialize)]
struct State {
    revision: u64,
    applied: BTreeSet<String>,
    superseded: BTreeMap<String, String>,
    #[serde(default)]
    discarded: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    reviewed: BTreeMap<String, Vec<Reviewed>>,
}

impl State {
    fn status(&self, id: &str) -> Option<ChangeStatus> {
        if self.applied.contains(id) {
            Some(ChangeStatus::Applied)
        } else if let Some(by) = self.superseded.get(id) {
            Some(ChangeStatus::Superseded { by: by.clone() })
        } else if self.discarded.contains(id) {
            Some(ChangeStatus::Discarded)
        } else {
            None
        }
    }
}

#[derive(Debug)]
pub struct CollaborationStore {
    root: PathBuf,
    desk: PathBuf,
    /// One [`CompileSession`] per compile entry (relative to the root), kept for the store's
    /// lifetime: the compiles one apply makes (the base, each edited overlay, the read-back)
    /// and the applies after it reuse every memoised analysis and lowering that still applies
    /// (DESIGN 29). Keep one store open per project to keep them warm.
    compiles: Mutex<BTreeMap<PathBuf, CompileSession>>,
    memberships: Mutex<BTreeMap<PathBuf, membership::Membership>>,
}

mod desk_changes;
mod membership;
mod review;
use review::{Resolution, Reviewed};
pub(crate) mod operations;
pub use desk_changes::ChangePreview;
pub use membership::ChangeListing;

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
fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}
fn same_device(a: &Path, b: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::metadata(a)?.dev() == fs::metadata(b)?.dev())
}

/// A fully written and fsynced temporary file, removed on drop unless renamed away.
struct Temp(PathBuf);
impl Temp {
    fn write(dir: &Path, data: &[u8]) -> Result<Self> {
        Self::write_like(dir, data, None)
    }
    /// Write `data` to a new temporary file in `dir`. With `like` (the file it will replace and
    /// that file's metadata) the temporary file first takes that file's identity, see
    /// [`copy_identity`].
    fn write_like(dir: &Path, data: &[u8], like: Option<(&Path, &fs::Metadata)>) -> Result<Self> {
        let path = dir.join(format!(".tmp-{}", generate_ulid()));
        let mut file = File::create_new(&path)?;
        let temp = Self(path);
        file.write_all(data)?;
        if let Some((like, meta)) = like {
            copy_identity(&temp.0, like, meta)?;
        }
        file.sync_all()?;
        Ok(temp)
    }
}

/// Give `temp` the identity of `like`, the file it is about to replace by rename: its owner and
/// group where the process may set them (a group it belongs to; any owner as root), its
/// extended attributes (ACLs included), then its mode. The mode goes last so that `chown`
/// cannot clear set-id bits and a read-only mode cannot block setting attributes.
fn copy_identity(temp: &Path, like: &Path, meta: &fs::Metadata) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, chown};
    let mine = fs::metadata(temp)?;
    if (mine.uid(), mine.gid()) != (meta.uid(), meta.gid()) {
        match chown(temp, Some(meta.uid()), Some(meta.gid())) {
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => {
                if mine.gid() != meta.gid() {
                    match chown(temp, None, Some(meta.gid())) {
                        Err(e) if e.raw_os_error() == Some(libc::EPERM) => {}
                        other => other?,
                    }
                }
            }
            other => other?,
        }
    }
    xattr::copy_all(like, temp)?;
    fs::set_permissions(temp, meta.permissions())?;
    Ok(())
}

/// Extended attributes through `libc`. Linux only; elsewhere there are none to copy.
mod xattr {
    use super::StoreError;
    use std::{io, path::Path};

    #[cfg(target_os = "linux")]
    pub(super) fn copy_all(from: &Path, to: &Path) -> anyhow::Result<()> {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let cpath = |p: &Path| {
            CString::new(p.as_os_str().as_bytes())
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
        };
        let (src, dst) = (cpath(from)?, cpath(to)?);
        for name in names(&src)? {
            let Some(value) = get(&src, &name)? else {
                continue;
            };
            if get(&dst, &name).ok().flatten().as_ref() == Some(&value) {
                continue;
            }
            // SAFETY: both strings are NUL-terminated and `value` outlives the call.
            let set = unsafe {
                libc::setxattr(
                    dst.as_ptr(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            };
            if set != 0 {
                let source = io::Error::last_os_error();
                let name = name.to_string_lossy().into_owned();
                // Security labels and `trusted.` attributes can need privileges the process
                // lacks; like ownership they are kept only where permitted. Any other failure
                // (user attributes, ACLs) refuses the write.
                let privileged = !name.starts_with("user.")
                    && !name.starts_with("system.posix_acl")
                    && matches!(
                        source.raw_os_error(),
                        Some(libc::EPERM | libc::EACCES | libc::ENOTSUP)
                    );
                if !privileged {
                    return Err(StoreError::Xattr {
                        file: from.to_owned(),
                        name,
                        source,
                    }
                    .into());
                }
            }
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn copy_all(_from: &Path, _to: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    /// Names of the attributes set on `path` (none where the filesystem has no support).
    #[cfg(target_os = "linux")]
    fn names(path: &std::ffi::CStr) -> io::Result<Vec<std::ffi::CString>> {
        loop {
            // SAFETY: a NUL-terminated path and a null buffer of length 0 (size query).
            let len = unsafe { libc::listxattr(path.as_ptr(), std::ptr::null_mut(), 0) };
            if len < 0 {
                let e = io::Error::last_os_error();
                return match e.raw_os_error() {
                    Some(libc::ENOTSUP) => Ok(Vec::new()),
                    _ => Err(e),
                };
            }
            let mut buf = vec![0u8; len as usize];
            // SAFETY: `buf` is writable for `buf.len()` bytes.
            let got = unsafe { libc::listxattr(path.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
            if got < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::ERANGE) {
                    continue;
                }
                return Err(e);
            }
            buf.truncate(got as usize);
            return Ok(buf
                .split(|b| *b == 0)
                .filter(|n| !n.is_empty())
                .filter_map(|n| std::ffi::CString::new(n).ok())
                .collect());
        }
    }

    /// The value of attribute `name` on `path`; `None` when it is not set.
    #[cfg(target_os = "linux")]
    fn get(path: &std::ffi::CStr, name: &std::ffi::CStr) -> io::Result<Option<Vec<u8>>> {
        loop {
            // SAFETY: NUL-terminated strings and a null buffer of length 0 (size query).
            let len =
                unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
            if len < 0 {
                let e = io::Error::last_os_error();
                return match e.raw_os_error() {
                    Some(libc::ENODATA | libc::ENOTSUP) => Ok(None),
                    _ => Err(e),
                };
            }
            let mut buf = vec![0u8; len as usize];
            // SAFETY: `buf` is writable for `buf.len()` bytes.
            let got = unsafe {
                libc::getxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if got < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::ERANGE) {
                    continue;
                }
                return Err(e);
            }
            buf.truncate(got as usize);
            return Ok(Some(buf));
        }
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[derive(Serialize, Deserialize)]
struct Update {
    path: PathBuf,
    #[serde(default)]
    contents: String,
    /// Delete `path` instead of writing it (moving a record between lifecycle directories).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    remove: bool,
}
impl Update {
    fn write(path: PathBuf, contents: String) -> Self {
        Self {
            path,
            contents,
            remove: false,
        }
    }
    fn remove(path: PathBuf) -> Self {
        Self {
            path,
            contents: String::new(),
            remove: true,
        }
    }
}
enum Action {
    /// Hard-link an immutable record into place.
    Link(Temp),
    /// Atomically replace a mutable file.
    Rename(Temp),
    Remove,
}
struct Prepared {
    action: Action,
    dest: PathBuf,
}

fn record_rel(dir: &str, id: &str) -> PathBuf {
    Path::new(".muzdesk").join(dir).join(format!("{id}.toml"))
}

fn is_record_path(rel: &Path) -> bool {
    rel.parent().is_some_and(|p| {
        p == Path::new(".muzdesk/operations")
            || CHANGE_DIRS
                .iter()
                .any(|d| p == Path::new(".muzdesk").join(d))
    }) && rel.extension().is_some_and(|e| e == "toml")
        && rel.file_stem().and_then(|s| s.to_str()).is_some_and(valid)
}

macro_rules! records {
    ($write:ident, $list:ident, $kind:literal, $ty:ty) => {
        pub fn $write(&self, record: &$ty) -> Result<()> {
            let _lock = self.lock()?;
            self.write_immutable($kind, &record.ulid, &toml::to_string(record)?)
        }
        pub fn $list(&self) -> Result<Vec<$ty>> {
            let _lock = self.lock()?;
            self.list($kind)
        }
    };
}

impl CollaborationStore {
    pub fn open(root: &Path) -> Result<Self> {
        let root = root.canonicalize()?;
        let desk = root.join(".muzdesk");
        directory(&desk)?;
        for kind in ["notes", "requests", "answers", "tmp", "operations"]
            .into_iter()
            .chain(CHANGE_DIRS)
        {
            directory(&desk.join(kind))?;
        }
        let store = Self {
            root,
            desk,
            compiles: Mutex::default(),
            memberships: Mutex::default(),
        };
        let _lock = store.lock()?;
        store.migrate_finished_changes()?;
        Ok(store)
    }
    fn lock(&self) -> Result<File> {
        let file = File::open(&self.desk)?;
        file.lock()?;
        // Temporary files are only created by the lock holder, so any left over are from a
        // holder that died; the journal below carries everything needed to redo its commit.
        let tmp = self.desk.join("tmp");
        if let Ok(entries) = fs::read_dir(&tmp) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        // Writability probes `prepare` left in record directories.
        for dir in CHANGE_DIRS {
            if let Ok(entries) = fs::read_dir(self.desk.join(dir)) {
                for entry in entries.flatten() {
                    if entry.file_name().as_encoded_bytes().starts_with(b".tmp-") {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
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
    /// Older stores left applied and superseded records in `changes/`; move them to their
    /// lifecycle directory so `changes/` holds only staged records.
    fn migrate_finished_changes(&self) -> Result<()> {
        let state = self.state()?;
        let mut updates = Vec::new();
        for id in self.ids_in("changes")? {
            if let Some(status) = state.status(&id) {
                let from = record_rel("changes", &id);
                let contents = fs::read_to_string(self.root.join(&from))?;
                updates.push(Update::write(record_rel(status.dir(), &id), contents));
                updates.push(Update::remove(from));
            }
        }
        if !updates.is_empty() {
            self.commit(&state, updates, None)?;
        }
        Ok(())
    }
    // Publish state last. A process interrupted between renames leaves its redo journal
    // for the next lock holder, including independently opened CLI store handles.
    fn prepare(&self, updates: &[Update]) -> Result<Vec<Prepared>> {
        let mut prepared = Vec::with_capacity(updates.len());
        let tmp_dir = self.desk.join("tmp");
        // A record directory that cannot be written would fail the publish after the commit
        // point, leaving a journal that a later lock holder completes. Probe each one first so
        // the failure is reported before anything is committed.
        let record_dirs: BTreeSet<PathBuf> = updates
            .iter()
            .filter(|u| is_record_path(&u.path))
            .filter_map(|u| u.path.parent().map(|p| self.root.join(p)))
            .collect();
        for dir in &record_dirs {
            drop(Temp::write(dir, b"")?);
        }
        for update in updates {
            let rel = &update.path;
            ensure!(
                rel.components().all(|c| matches!(c, Component::Normal(_))),
                "store.path"
            );
            let immutable = is_record_path(rel);
            ensure!(
                immutable
                    || (!update.remove
                        && (rel == Path::new(".muzdesk/state.toml")
                            || (!rel.starts_with(".muzdesk")
                                && rel.extension().is_some_and(|e| e == "mz")))),
                "store.path"
            );
            let dest = self.root.join(rel);
            let parent = dest.parent().unwrap();
            ensure!(parent.canonicalize()? == parent, "store.path");
            if update.remove {
                ensure!(!rel.starts_with(".muzdesk/operations"), "store.path");
                prepared.push(Prepared {
                    action: Action::Remove,
                    dest,
                });
                continue;
            }
            let (tmp, dest) = match fs::symlink_metadata(&dest) {
                Ok(meta) if immutable => {
                    ensure!(meta.is_file(), "store.path");
                    ensure!(
                        fs::read(&dest)? == update.contents.as_bytes(),
                        "store.collision"
                    );
                    continue;
                }
                Ok(link) => {
                    // Write through a symlink to the file it names, so the link stays a link.
                    let target = if link.file_type().is_symlink() {
                        fs::canonicalize(&dest)?
                    } else {
                        dest
                    };
                    let meta = fs::metadata(&target)?;
                    ensure!(meta.is_file(), "store.path");
                    let links = std::os::unix::fs::MetadataExt::nlink(&meta);
                    if links > 1 {
                        let file = target.strip_prefix(&self.root).unwrap_or(&target);
                        return Err(StoreError::HardLinked {
                            file: file.to_owned(),
                            links,
                        }
                        .into());
                    }
                    // Stage on the target's filesystem so the rename stays atomic.
                    let dir = target.parent().unwrap();
                    let dir = if same_device(dir, &tmp_dir)? {
                        tmp_dir.as_path()
                    } else {
                        dir
                    };
                    let tmp =
                        Temp::write_like(dir, update.contents.as_bytes(), Some((&target, &meta)))?;
                    (tmp, target)
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    (Temp::write(&tmp_dir, update.contents.as_bytes())?, dest)
                }
                Err(e) => return Err(e.into()),
            };
            prepared.push(Prepared {
                action: if immutable {
                    Action::Link(tmp)
                } else {
                    Action::Rename(tmp)
                },
                dest,
            });
        }
        Ok(prepared)
    }
    fn publish(&self, prepared: Vec<Prepared>) -> Result<()> {
        let mut dirs = BTreeSet::new();
        #[cfg(test)]
        publication_boundary()?;
        for file in prepared {
            let parent = file.dest.parent().unwrap().to_path_buf();
            match file.action {
                Action::Link(temp) => match fs::hard_link(&temp.0, &file.dest) {
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    other => other?,
                },
                Action::Rename(temp) => {
                    if let Err(e) = fs::rename(&temp.0, &file.dest) {
                        if e.raw_os_error() != Some(libc::EXDEV) {
                            return Err(e.into());
                        }
                        // `.muzdesk/tmp` is on another mount: stage beside the target.
                        let data = fs::read(&temp.0)?;
                        let local = match fs::metadata(&file.dest) {
                            Ok(meta) => {
                                Temp::write_like(&parent, &data, Some((&file.dest, &meta)))?
                            }
                            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                                let local = Temp::write(&parent, &data)?;
                                let mode = fs::metadata(&temp.0)?.permissions();
                                fs::set_permissions(&local.0, mode)?;
                                local
                            }
                            Err(e) => return Err(e.into()),
                        };
                        fs::rename(&local.0, &file.dest)?;
                    }
                }
                Action::Remove => match fs::remove_file(&file.dest) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    other => other?,
                },
            }
            dirs.insert(parent);
            #[cfg(test)]
            publication_boundary()?;
        }
        for dir in &dirs {
            sync_dir(dir)?;
            #[cfg(test)]
            publication_boundary()?;
        }
        match fs::remove_file(self.desk.join("pending.json")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            other => other?,
        }
        #[cfg(test)]
        publication_boundary()?;
        Ok(sync_dir(&self.desk)?)
    }
    /// Journal and publish `updates` plus `state`. With `fence`, refuses unless the sources it
    /// names still have its digest.
    fn commit(
        &self,
        state: &State,
        mut updates: Vec<Update>,
        fence: Option<Fence<'_>>,
    ) -> Result<()> {
        updates.push(Update::write(
            ".muzdesk/state.toml".into(),
            toml::to_string(state)?,
        ));
        let journal = Temp::write(&self.desk.join("tmp"), &serde_json::to_vec(&updates)?)?;
        let prepared = self.prepare(&updates)?;
        if let Some(fence) = fence {
            let now = match fence {
                Fence::Tree(_) => digest(&tree(&self.root)?),
                Fence::Target(target, _) => digest(&self.source_files(target, true)?),
            };
            ensure!(now == fence.digest(), FenceError::DirtySourceTreeMismatch);
        }
        fs::rename(&journal.0, self.desk.join("pending.json"))?;
        sync_dir(&self.desk)?;
        self.publish(prepared)
    }
    fn state(&self) -> Result<State> {
        match fs::read_to_string(self.desk.join("state.toml")) {
            Ok(s) => Ok(toml::from_str(&s)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e.into()),
        }
    }
    fn write_immutable(&self, dir: &str, id: &str, contents: &str) -> Result<()> {
        let path = self.record_path(dir, id)?;
        match fs::read(&path) {
            Ok(existing) if existing == contents.as_bytes() => return Ok(()),
            Ok(_) => {
                return Err(StoreError::RecordExists { id: id.to_owned() }.into());
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let tmp = Temp::write(&self.desk.join("tmp"), contents.as_bytes())?;
        fs::hard_link(&tmp.0, &path)?;
        Ok(sync_dir(path.parent().unwrap())?)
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
        check_id(id)?;
        Ok(self.desk.join(kind).join(format!("{id}.toml")))
    }
    fn ids_in(&self, kind: &str) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(self.desk.join(kind))? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "toml") {
                ensure!(entry.file_type()?.is_file(), "store.path");
                if let Some(stem) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .filter(|s| valid(s))
                {
                    ids.push(stem.to_owned());
                }
            }
        }
        ids.sort();
        Ok(ids)
    }
    fn list<T: DeserializeOwned>(&self, kind: &str) -> Result<Vec<T>> {
        self.ids_in(kind)?
            .iter()
            .map(|id| read(&self.desk.join(kind).join(format!("{id}.toml"))))
            .collect()
    }
    records!(write_note, list_notes, "notes", NoteRecord);
    records!(write_request, list_requests, "requests", RequestRecord);
    /// Record an answer to a recorded request. The request must exist and a chosen candidate
    /// must be one the request offers.
    pub fn write_answer(&self, record: &AnswerRecord) -> Result<()> {
        let _lock = self.lock()?;
        let path = self
            .record_path("requests", &record.request_ulid)
            .map_err(|_| StoreError::UnknownRequest {
                request: record.request_ulid.clone(),
            })?;
        if !path.is_file() {
            return Err(StoreError::UnknownRequest {
                request: record.request_ulid.clone(),
            }
            .into());
        }
        let request: RequestRecord = read(&path)?;
        if let Some(pick) = &record.chosen_candidate_id
            && !request.candidates.iter().any(|c| &c.id == pick)
        {
            return Err(StoreError::UnknownCandidate {
                request: record.request_ulid.clone(),
                candidate: pick.clone(),
                candidates: request.candidates.iter().map(|c| c.id.clone()).collect(),
            }
            .into());
        }
        self.write_immutable("answers", &record.ulid, &toml::to_string(record)?)
    }
    pub fn list_answers(&self) -> Result<Vec<AnswerRecord>> {
        let _lock = self.lock()?;
        self.list("answers")
    }

    /// Stage a change. Staging the same record again is a no-op; reusing an id with different
    /// contents is [`StoreError::RecordExists`] — use [`Self::replace_staged_change`].
    pub fn stage_change(&self, record: &ChangeRecord) -> Result<()> {
        let _lock = self.lock()?;
        self.stage_locked(self.state()?, record, Vec::new())
    }

    fn stage_locked(
        &self,
        mut state: State,
        record: &ChangeRecord,
        mut writes: Vec<Update>,
    ) -> Result<()> {
        self.validate_stage(&state, record)?;
        let rel = record_rel("changes", &record.ulid);
        let contents = toml::to_string(record)?;
        match fs::read(self.root.join(&rel)) {
            Ok(bytes) => ensure!(
                bytes == contents.as_bytes(),
                StoreError::RecordExists {
                    id: record.ulid.clone()
                }
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.remember_review(&mut state, record)?;
                writes.push(Update::write(rel, contents));
            }
            Err(e) => return Err(e.into()),
        }
        if writes.is_empty() {
            return Ok(());
        }
        self.commit(&state, writes, None)
    }

    // A proposal can be parked while its source is broken or unavailable.
    // Only a successful preview on its recorded base authorizes later rebases.
    fn remember_review(&self, state: &mut State, record: &ChangeRecord) -> Result<()> {
        let target = self.check_target_file(record)?;
        if !record.mutations.is_empty()
            && let Ok(files) = self.source_files(target.as_deref(), false)
            && digest(&files) == record.base_tree_digest
            && let Ok(resolved) = self.resolve(&files, record)
        {
            state
                .reviewed
                .insert(record.ulid.clone(), resolved.reviewed);
        }
        Ok(())
    }

    fn validate_stage(&self, state: &State, record: &ChangeRecord) -> Result<()> {
        check_id(&record.ulid)?;
        if let Some(status) = state.status(&record.ulid) {
            return Err(self.not_staged_error(&record.ulid, status).into());
        }
        self.check_target_file(record)?;
        Ok(())
    }
    /// Staged changes (not applied, superseded or discarded), oldest id first.
    pub fn list_changes(&self) -> Result<Vec<ChangeRecord>> {
        let _lock = self.lock()?;
        self.list("changes")
    }
    /// Every change record with its lifecycle status, oldest id first.
    pub fn change_history(&self) -> Result<Vec<(ChangeStatus, ChangeRecord)>> {
        let _lock = self.lock()?;
        self.history(&self.state()?)
    }

    fn history(&self, state: &State) -> Result<Vec<(ChangeStatus, ChangeRecord)>> {
        let mut out = Vec::new();
        for dir in CHANGE_DIRS {
            for id in self.ids_in(dir)? {
                let status = state.status(&id).unwrap_or(ChangeStatus::Staged);
                out.push((
                    status,
                    read::<ChangeRecord>(&self.desk.join(dir).join(format!("{id}.toml")))?,
                ));
            }
        }
        out.sort_by(|a, b| a.1.ulid.cmp(&b.1.ulid));
        Ok(out)
    }
    pub fn change_status(&self, id: &str) -> Result<ChangeStatus> {
        let _lock = self.lock()?;
        check_id(id)?;
        match self.state()?.status(id) {
            Some(status) => Ok(status),
            None if self.record_path("changes", id)?.is_file() => Ok(ChangeStatus::Staged),
            None => Err(StoreError::NotStaged { id: id.to_owned() }.into()),
        }
    }
    pub fn load_change(&self, id: &str) -> Result<ChangeRecord> {
        let _lock = self.lock()?;
        self.find_change(id)
    }
    fn find_change(&self, id: &str) -> Result<ChangeRecord> {
        for dir in CHANGE_DIRS {
            let path = self.record_path(dir, id)?;
            if path.is_file() {
                return read(&path);
            }
        }
        Err(StoreError::NotStaged { id: id.to_owned() }.into())
    }
    fn not_staged_error(&self, id: &str, status: ChangeStatus) -> StoreError {
        let id = id.to_owned();
        match status {
            ChangeStatus::Superseded { by } => StoreError::Superseded { id, by },
            ChangeStatus::Discarded => StoreError::Discarded { id },
            ChangeStatus::Applied | ChangeStatus::Staged => StoreError::NotStaged { id },
        }
    }
    /// The record's compile entry relative to the root: a `.mz` file, or a directory compiled as
    /// one project (`.` is the root itself, returned as an empty path).
    fn check_target_file(&self, record: &ChangeRecord) -> Result<Option<PathBuf>> {
        self.check_target(record.target_file.as_deref())
    }

    fn check_target(&self, target_file: Option<&str>) -> Result<Option<PathBuf>> {
        let Some(file) = target_file else {
            return Ok(None);
        };
        let rel: PathBuf = if file == "." || file == "./" {
            PathBuf::new()
        } else {
            PathBuf::from(file)
        };
        let normal = rel.components().all(|c| match c {
            Component::Normal(name) => !name.as_encoded_bytes().starts_with(b"."),
            _ => false,
        });
        let abs = self.root.join(&rel);
        let ok = normal
            && if rel.extension().is_some_and(|e| e == "mz") {
                abs.is_file()
            } else {
                abs.is_dir()
            };
        if !ok {
            return Err(StoreError::TargetFile {
                file: file.to_owned(),
            }
            .into());
        }
        Ok(Some(rel.components().collect()))
    }

    /// Hash just the piece and its transitive imports. No target requests
    /// the broad digest of the entire collaboration root.
    pub fn base_digest(&self, target_file: Option<&str>) -> Result<String> {
        let _lock = self.lock()?;
        let target = self.check_target(target_file)?;
        Ok(digest(&self.source_files(target.as_deref(), false)?))
    }

    /// The compile context a mutation is resolved in.
    ///
    /// Score mutations compile exactly the record's target, because their `Opaque` origin hashes
    /// were taken from that compile and event hashes depend on what else is loaded. Parameter
    /// mutations compile the target's whole piece ([`Self::project_entry`]) so the shared-bus
    /// guard sees every track feeding a bus declared in a spine. Records without a target use the
    /// piece of the file declaring the anchor.
    fn entry_for(
        &self,
        target: Option<&PathBuf>,
        file: &Path,
        mutation: &ChangeMutation,
    ) -> PathBuf {
        match (target, mutation) {
            (Some(rel), ChangeMutation::Score(_)) => rel.clone(),
            (Some(rel), ChangeMutation::Param(_)) => self.project_entry(rel),
            (None, _) => self.project_entry(file),
        }
    }

    /// The project a `.mz` file belongs to: the directory holding it when that directory has a
    /// `spine.mz` (a spine-first piece, compiled as one project so buses declared in the spine
    /// see every track that feeds them), otherwise the file itself. Directories are returned
    /// unchanged.
    fn project_entry(&self, rel: &Path) -> PathBuf {
        if rel.extension().is_some_and(|e| e == "mz") {
            let dir = rel.parent().unwrap_or(Path::new(""));
            if self.root.join(dir).join("spine.mz").is_file() {
                return dir.to_path_buf();
            }
        }
        rel.to_path_buf()
    }
    /// Read a staged record, refusing ids that are superseded, discarded or unknown.
    fn staged(&self, state: &State, id: &str) -> Result<(ChangeRecord, String)> {
        check_id(id)?;
        if let Some(status) = state.status(id) {
            return Err(self.not_staged_error(id, status).into());
        }
        let path = self.record_path("changes", id)?;
        match fs::read_to_string(&path) {
            Ok(text) => Ok((toml::from_str(&text)?, text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err(StoreError::NotStaged { id: id.to_owned() }.into())
            }
            Err(e) => Err(e.into()),
        }
    }
    /// Move a staged record's file into the directory for `status` (part of a commit).
    fn retire(updates: &mut Vec<Update>, id: &str, text: String, status: &ChangeStatus) {
        updates.push(Update::write(record_rel(status.dir(), id), text));
        updates.push(Update::remove(record_rel("changes", id)));
    }

    /// Replace staged change `old_id` with `new` (a record with a new id): `new` is staged and
    /// `old_id` becomes superseded by it. Use this instead of deleting record files.
    pub fn replace_staged_change(&self, old_id: &str, new: &ChangeRecord) -> Result<()> {
        let _lock = self.lock()?;
        let mut state = self.state()?;
        let (_, text) = self.staged(&state, old_id)?;
        check_id(&new.ulid)?;
        if new.ulid == old_id {
            return Err(StoreError::SameId {
                id: old_id.to_owned(),
            }
            .into());
        }
        if let Some(status) = state.status(&new.ulid) {
            return Err(self.not_staged_error(&new.ulid, status).into());
        }
        self.remember_review(&mut state, new)?;
        state.reviewed.remove(old_id);
        let status = ChangeStatus::Superseded {
            by: new.ulid.clone(),
        };
        let mut updates = vec![Update::write(
            record_rel("changes", &new.ulid),
            toml::to_string(new)?,
        )];
        Self::retire(&mut updates, old_id, text, &status);
        state.superseded.insert(old_id.to_owned(), new.ulid.clone());
        self.commit(&state, updates, None)
    }

    /// Withdraw staged change `id` without applying it. The record is kept under
    /// `changes/discarded/`.
    pub fn discard_staged_change(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut state = self.state()?;
        let (_, text) = self.staged(&state, id)?;
        let mut updates = Vec::new();
        Self::retire(&mut updates, id, text, &ChangeStatus::Discarded);
        state.reviewed.remove(id);
        state.discarded.insert(id.to_owned());
        self.commit(&state, updates, None)
    }

    /// Apply staged change `id` to the sources. Refused (with nothing written) unless the `.mz`
    /// tree still has the record's base digest and revision, every mutation resolves, and the
    /// edited project compiles. Applying an already applied change returns the revision.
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
        self.apply_locked(id, self.state()?, Vec::new())
    }
    fn apply_locked(&self, id: &str, mut state: State, mut updates: Vec<Update>) -> Result<u64> {
        check_id(id)?;
        if state.applied.contains(id) {
            if !updates.is_empty() {
                self.commit(&state, updates, None)?;
            }
            return Ok(state.revision);
        }
        let (change, text) = self.staged(&state, id)?;
        let target = self.check_target_file(&change)?;
        let files = self.source_files(target.as_deref(), false)?;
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
        let resolved = self.resolve(&files, &change)?;
        state.compare(&change, &resolved.reviewed, false)?;
        state.reviewed.remove(id);
        updates.extend(resolved.writes);
        Self::retire(&mut updates, id, text, &ChangeStatus::Applied);
        state.applied.insert(id.to_owned());
        state.revision += 1;
        self.commit(
            &state,
            updates,
            Some(Fence::Target(target.as_deref(), &change.base_tree_digest)),
        )?;
        Ok(state.revision)
    }

    /// The [`CompileSession`] of compile entry `rel`.
    fn with_session<R>(&self, rel: &Path, compile: impl FnOnce(&mut CompileSession) -> R) -> R {
        let mut sessions = self.compiles.lock().unwrap_or_else(PoisonError::into_inner);
        compile(sessions.entry(rel.to_owned()).or_default())
    }

    /// Refuse to mix an anchor from the locked tree with newer compiler inputs.
    fn compile_entry(&self, rel: &Path, files: &[(PathBuf, Vec<u8>)]) -> Result<CompiledWorkspace> {
        let ws = self
            .with_session(rel, |session| session.compile_target(&self.root.join(rel)))
            .map_err(|diagnostics| StoreError::BaseDoesNotCompile {
                file: rel.to_owned(),
                diagnostics,
            })?;
        for (path, src) in &ws.source.files {
            let key = membership::file_key(&self.root, path)?;
            if let Some((_, expected)) = files.iter().find(|(file, _)| *file == key) {
                ensure!(
                    expected == src.as_bytes(),
                    FenceError::DirtySourceTreeMismatch
                );
            } else {
                // Broad records cover only the collaboration root.
                ensure!(key.is_absolute(), FenceError::DirtySourceTreeMismatch);
            }
        }
        Ok(ws)
    }

    /// `base` (compiled from entry `rel`) with `edits` in place of the files they name.
    #[allow(clippy::result_large_err)] // see `compile_entry`
    fn recompile_entry(
        &self,
        rel: &Path,
        base: &CompiledWorkspace,
        edits: &BTreeMap<PathBuf, String>,
    ) -> Result<CompiledWorkspace, StoreError> {
        let replaced = self.overlay(base, edits);
        self.with_session(rel, |session| {
            muz_score::recompile_with_sources(session, base, &replaced)
        })
        .map_err(|diagnostics| StoreError::EditedProjectDoesNotCompile {
            file: rel.to_owned(),
            diagnostics,
        })
    }

    /// The loaded-file keys of `ws` paired with edited text, for an in-memory recompile.
    fn overlay(
        &self,
        ws: &CompiledWorkspace,
        edits: &BTreeMap<PathBuf, String>,
    ) -> BTreeMap<PathBuf, String> {
        let mut out = BTreeMap::new();
        for (rel, text) in edits {
            let abs = self.root.join(rel);
            if let Some(key) = ws
                .source
                .loaded_files
                .iter()
                .find(|p| muz_score::lens::same_file(p, &abs))
            {
                out.insert(key.clone(), text.clone());
            }
        }
        out
    }

    fn resolve(&self, files: &[(PathBuf, Vec<u8>)], change: &ChangeRecord) -> Result<Resolution> {
        self.resolve_over(files, change, BTreeMap::new())
    }

    /// [`Self::resolve`] on top of `edits`, source texts (relative path to text) that earlier
    /// records already produced from `files` without writing them. The returned updates carry
    /// `edits` as well as this record's own edits.
    fn resolve_over(
        &self,
        files: &[(PathBuf, Vec<u8>)],
        change: &ChangeRecord,
        edits: BTreeMap<PathBuf, String>,
    ) -> Result<Resolution> {
        let target = self.check_target_file(change)?;
        if let Some(rel) = &target
            && rel.extension().is_some_and(|e| e == "mz")
        {
            ensure!(
                files.iter().any(|(p, _)| p == rel),
                StoreError::TargetFile {
                    file: rel.display().to_string()
                }
            );
        }
        if let Some(narrowed) = self.track_param_files(files, target.as_ref(), change, &edits) {
            // The narrowed compile is a shortcut, not a different verdict: a part file that
            // does not compile on its own (it leans on another file in a way only the whole
            // piece resolves) goes through the general resolution, which decides.
            match self.resolve_in(
                files,
                target.as_ref(),
                change,
                edits.clone(),
                Some(&narrowed),
            ) {
                Err(e)
                    if matches!(
                        e.downcast_ref::<StoreError>(),
                        Some(StoreError::BaseDoesNotCompile { .. })
                    ) => {}
                resolved => return resolved,
            }
        }
        self.resolve_in(files, target.as_ref(), change, edits, None)
    }

    /// The file declaring the track each mutation edits a parameter of, when every mutation of
    /// `change` is such an edit, the file is a part file beside a `spine.mz` (not the spine
    /// itself), and it is the only file in the tree declaring that name and one the target loads,
    /// so that it is the file the general resolution would pick. A part file of a spine-first
    /// piece sees only the spine and its own imports, and such an edit replaces or inserts one
    /// literal in one track declaration, which no other part file can observe: it is resolved and
    /// validated against the spine and that file alone (`compile_target` of the file) instead of
    /// compiling the whole piece twice. Bus edits need every track feeding the bus, `let`s and
    /// patches can be used anywhere, and the spine alone does not see the other files'
    /// declarations, so those never narrow.
    fn track_param_files(
        &self,
        files: &[(PathBuf, Vec<u8>)],
        target: Option<&PathBuf>,
        change: &ChangeRecord,
        edits: &BTreeMap<PathBuf, String>,
    ) -> Option<Vec<PathBuf>> {
        use muz_syntax::ast::Item;
        let mut out = Vec::new();
        for mutation in &change.mutations {
            let ChangeMutation::Param(op) = mutation else {
                return None;
            };
            let anchor = op.node_path.split('.').next().unwrap_or("");
            let mut found = None;
            for (rel, data) in files {
                if rel.is_absolute() {
                    continue;
                }
                let src = match edits.get(rel) {
                    Some(s) => s.as_str(),
                    None => std::str::from_utf8(data).ok()?,
                };
                if anchor.is_empty() || !src.contains(anchor) {
                    continue;
                }
                // Decide before parsing: a file without a spine beside it never narrows.
                let dir = rel.parent().unwrap_or(Path::new(""));
                if !self.root.join(dir).join("spine.mz").is_file() {
                    return None;
                }
                let parsed = muz_syntax::parse(&rel.display().to_string(), src);
                if !muz_score::lens::declares_anchor(&parsed.file, mutation) {
                    continue;
                }
                // The spine compiled alone is the piece's root, not a part file: it does not see
                // the parts and buses the other files declare.
                if rel.file_name().is_some_and(|n| n == "spine.mz") {
                    return None;
                }
                let only_tracks = parsed.file.items.iter().all(|item| match item {
                    Item::Bus(d) => d.name.name != anchor,
                    Item::Patch(d) => d.name.name != anchor,
                    Item::Let(_) => false, // A literal here may feed another file or a shared bus.
                    _ => true,
                });
                let clean = !parsed
                    .diagnostics
                    .iter()
                    .any(|d| d.severity == muz_types::DiagnosticSeverity::Error);
                if found.is_some() || !only_tracks || !clean {
                    return None;
                }
                found = Some(rel);
            }
            let file = found?;
            let dir = file.parent().unwrap_or(Path::new(""));
            let loaded = match target {
                None => true,
                Some(t) if t.extension().is_some_and(|e| e == "mz") => t == file,
                Some(t) => t == dir,
            };
            if !loaded {
                return None;
            }
            out.push(file.clone());
        }
        Some(out)
    }

    /// [`Self::resolve_over`] once the target is checked. With `narrowed` (from
    /// [`Self::track_param_files`]) anchors resolve among those files and each compiles alone
    /// with its spine; otherwise they resolve among the files the target loads.
    fn resolve_in(
        &self,
        files: &[(PathBuf, Vec<u8>)],
        target: Option<&PathBuf>,
        change: &ChangeRecord,
        mut edits: BTreeMap<PathBuf, String>,
        narrowed: Option<&[PathBuf]>,
    ) -> Result<Resolution> {
        // Compile contexts by entry (see `entry_for`). Anchors resolve among the files the target
        // loads; older records without a target resolve across the whole tree.
        let mut contexts: BTreeMap<PathBuf, CompiledWorkspace> = BTreeMap::new();
        let candidates: Vec<&PathBuf> = match (narrowed, target) {
            (Some(narrowed), _) => narrowed.iter().collect(),
            (None, Some(rel)) => {
                let ws = self.compile_entry(rel, files)?;
                let loaded: Vec<&PathBuf> = files
                    .iter()
                    .map(|(p, _)| p)
                    .filter(|p| {
                        if p.is_absolute() {
                            return false;
                        }
                        let abs = self.root.join(p);
                        ws.source
                            .loaded_files
                            .iter()
                            .any(|l| muz_score::lens::same_file(l, &abs))
                    })
                    .collect();
                contexts.insert(rel.clone(), ws);
                loaded
            }
            (None, None) => files.iter().map(|(p, _)| p).collect(),
        };
        let original: BTreeMap<&PathBuf, &[u8]> =
            files.iter().map(|(p, d)| (p, d.as_slice())).collect();
        // (mutation, file, compile entry) of each parameter edit, read back after all edits.
        let mut written: Vec<(&ParamOverrideOp, PathBuf, PathBuf)> = Vec::new();
        let mut reviewed = Vec::new();
        let mut last_compile = None;
        for mutation in &change.mutations {
            let anchor = match mutation {
                ChangeMutation::Param(op) => {
                    op.node_path.split('.').next().unwrap_or("").to_owned()
                }
                ChangeMutation::Score(op) => op.part_id.clone(),
            };
            let mut hits = Vec::new();
            for rel in &candidates {
                let src = match edits.get(*rel) {
                    Some(s) => s.as_str(),
                    None => std::str::from_utf8(original[rel]).map_err(|_| {
                        StoreError::InvalidAnchor {
                            file: (*rel).clone(),
                            diagnostics: Vec::new(),
                        }
                    })?,
                };
                // A file that never spells the name cannot declare it; skip parsing it.
                if !anchor.is_empty() && !src.contains(anchor.as_str()) {
                    continue;
                }
                let parsed = muz_syntax::parse(&rel.display().to_string(), src);
                if muz_score::lens::declares_anchor(&parsed.file, mutation) {
                    if parsed
                        .diagnostics
                        .iter()
                        .any(|d| d.severity == muz_types::DiagnosticSeverity::Error)
                    {
                        return Err(StoreError::InvalidAnchor {
                            file: (*rel).clone(),
                            diagnostics: parsed.diagnostics,
                        }
                        .into());
                    }
                    hits.push((*rel).clone());
                }
            }
            let file = match hits.len() {
                0 => return Err(StoreError::MissingAnchor { anchor }.into()),
                1 => hits.remove(0),
                _ => {
                    return Err(StoreError::AmbiguousAnchor {
                        anchor,
                        files: hits,
                    }
                    .into());
                }
            };
            let entry = match narrowed {
                Some(_) => file.clone(),
                None => self.entry_for(target, &file, mutation),
            };
            if !contexts.contains_key(&entry) {
                let ws = self.compile_entry(&entry, files)?;
                contexts.insert(entry.clone(), ws);
            }
            let base = &contexts[&entry];
            let current;
            let ws = if edits.is_empty() {
                base
            } else {
                current = self.recompile_entry(&entry, base, &edits)?;
                &current
            };
            let src = match edits.get(&file) {
                Some(s) => s.clone(),
                None => String::from_utf8(original[&file].to_vec()).map_err(|_| {
                    StoreError::InvalidAnchor {
                        file: file.clone(),
                        diagnostics: Vec::new(),
                    }
                })?,
            };
            let res = muz_score::apply_mutation_checked(
                ws,
                &src,
                mutation,
                &change.acknowledged_shared_buses,
            )
            .map_err(|source| match mutation {
                ChangeMutation::Param(op) => StoreError::Param {
                    file: file.clone(),
                    node: op.node_path.clone(),
                    param: op.param_id.clone(),
                    source,
                },
                ChangeMutation::Score(op) => StoreError::Score {
                    file: file.clone(),
                    part: op.part_id.clone(),
                    source,
                },
            })?;
            reviewed.push(Reviewed::capture(ws, mutation, res.reference));
            edits.insert(file.clone(), res.updated_source);
            last_compile = None;
            if let ChangeMutation::Param(op) = mutation {
                let next = self.recompile_entry(&entry, base, &edits)?;
                let check = || {
                    muz_score::verify_param_written(&next, &edits[&file], op)?;
                    muz_score::lens::verify_param_scope(
                        &ws.topology,
                        &next.topology,
                        &file,
                        &src,
                        &edits[&file],
                        op,
                        &change.acknowledged_shared_buses,
                    )
                };
                check().map_err(|source| StoreError::Param {
                    file: file.clone(),
                    node: op.node_path.clone(),
                    param: op.param_id.clone(),
                    source,
                })?;
                last_compile = Some((entry.clone(), next));
                // A later edit of the same parameter replaces this one's value.
                written.retain(|(o, f, _)| {
                    !(f == &file && o.node_path == op.node_path && o.param_id == op.param_id)
                });
                written.push((op, file.clone(), entry.clone()));
            }
        }
        // The edited project must still compile in every context it was resolved in, and every
        // edited parameter must compile to the value the record asks for.
        let mut edited_contexts = BTreeMap::new();
        for (entry, base) in &contexts {
            let ws = match last_compile.take_if(|(key, _)| key == entry) {
                Some((_, ws)) => ws,
                None => self.recompile_entry(entry, base, &edits)?,
            };
            edited_contexts.insert(entry.clone(), ws);
        }
        for (op, file, entry) in written {
            muz_score::verify_param_written(&edited_contexts[&entry], &edits[&file], op).map_err(
                |source| StoreError::Param {
                    file: file.clone(),
                    node: op.node_path.clone(),
                    param: op.param_id.clone(),
                    source,
                },
            )?;
        }
        Ok(Resolution {
            reviewed,
            writes: edits
                .into_iter()
                .map(|(path, contents)| Update::write(path, contents))
                .collect(),
        })
    }

    /// Re-stage every staged change that no longer matches the current tree against
    /// `new_tree_digest`: changes that still resolve get a new record (the old one becomes
    /// superseded by it); the rest are reported as conflicts and left staged. See
    /// [`Self::rebase_changes_explained`] for why each conflict did not resolve.
    pub fn rebase_changes(&self, new_tree_digest: &str) -> Result<(Vec<String>, Vec<String>)> {
        let (rebased, conflicts) = self.rebase_changes_explained(new_tree_digest)?;
        Ok((rebased, conflicts.into_iter().map(|(id, _)| id).collect()))
    }

    /// [`Self::rebase_changes`], with each conflict paired with the error that stopped it from
    /// resolving against the current tree (usually a [`StoreError`]).
    #[allow(clippy::type_complexity)] // rebased ids, and each conflict with its error
    pub fn rebase_changes_explained(
        &self,
        new_tree_digest: &str,
    ) -> Result<(Vec<String>, Vec<(String, anyhow::Error)>)> {
        let _lock = self.lock()?;
        self.rebase_locked(new_tree_digest, self.state()?, Vec::new())
    }

    #[allow(clippy::type_complexity)]
    fn rebase_locked(
        &self,
        new_tree_digest: &str,
        mut state: State,
        mut updates: Vec<Update>,
    ) -> Result<(Vec<String>, Vec<(String, anyhow::Error)>)> {
        let files = tree(&self.root)?;
        ensure!(
            digest(&files) == new_tree_digest,
            FenceError::DirtySourceTreeMismatch
        );
        let mut rebased = Vec::new();
        let mut conflicts = Vec::new();
        for id in self.ids_in("changes")? {
            if state.status(&id).is_some() {
                continue;
            }
            let (mut change, text) = self.staged(&state, &id)?;
            let base = match self
                .check_target_file(&change)
                .and_then(|target| match target {
                    None => Ok(digest(&files)),
                    Some(path) => Ok(digest(&self.source_files(Some(&path), false)?)),
                }) {
                Ok(base) => base,
                Err(reason) => {
                    conflicts.push((change.ulid, reason));
                    continue;
                }
            };
            if change.base_tree_digest == base && change.base_revision == state.revision {
                continue;
            }
            if let Err(reason) = self.resolve(&files, &change).and_then(|resolved| {
                state.compare(&change, &resolved.reviewed, base != change.base_tree_digest)
            }) {
                conflicts.push((change.ulid, reason));
                continue;
            }
            let new_id = generate_ulid();
            let status = ChangeStatus::Superseded { by: new_id.clone() };
            Self::retire(&mut updates, &id, text, &status);
            if let Some(reviewed) = state.reviewed.remove(&id) {
                state.reviewed.insert(new_id.clone(), reviewed);
            }
            state.superseded.insert(id, new_id.clone());
            change.ulid = new_id.clone();
            change.base_tree_digest = base;
            change.base_revision = state.revision;
            updates.push(Update::write(
                record_rel("changes", &new_id),
                toml::to_string(&change)?,
            ));
            rebased.push(new_id);
        }
        if !updates.is_empty() {
            self.commit(&state, updates, Some(Fence::Tree(new_tree_digest)))?;
        }
        Ok((rebased, conflicts))
    }
}

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "D_store_lens_store.rs"]
mod D_store_lens_store;

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "D_store_lens_verify.rs"]
mod D_store_lens_verify;

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "W_desk_store.rs"]
mod W_desk_store;

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "W_desk_apply_time.rs"]
mod W_desk_apply_time;

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "W_desk_store_verify.rs"]
mod W_desk_store_verify;

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "X_desk_store_scope.rs"]
mod X_desk_store_scope;

#[cfg(test)]
#[allow(non_snake_case)]
#[path = "X_desk_apply_latency.rs"]
mod X_desk_apply_latency;

#[cfg(test)]
thread_local! {
    pub(crate) static INTERRUPT_AFTER: std::cell::Cell<Option<usize>> = const {std::cell::Cell::new(None)};
}

#[cfg(test)]
fn publication_boundary() -> Result<()> {
    if let Some(left) = INTERRUPT_AFTER.get() {
        INTERRUPT_AFTER.set(left.checked_sub(1));
        ensure!(left != 0, "simulated publication interruption");
    }
    Ok(())
}

#[test]
fn every_journal_boundary_recovers_sources_revision_and_immutable_history() -> Result<()> {
    let mut observed_intermediate = false;
    for boundary in 0..20 {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let store = CollaborationStore::open(root)?;
        let mut ops = Vec::new();
        for id in ["first", "second"] {
            fs::write(root.join(format!("{id}.mz")), format!("let {id} = 1\n"))?;
            ops.push(ChangeMutation::Param(ParamOverrideOp {
                scope: None,
                node_path: id.into(),
                param_id: id.into(),
                param: muz_types::ParamIdx(0),
                from_value: 1.,
                to_value: 2.,
            }));
        }
        let edit = ChangeRecord::new(generate_ulid(), 0, store.base_digest(None)?, "both", ops);
        store.stage_change(&edit)?;
        INTERRUPT_AFTER.set(Some(boundary));
        let result = store.apply_staged_change(&edit.ulid, 1, None);
        INTERRUPT_AFTER.set(None);
        let done = result.is_ok();
        if let Err(e) = result {
            assert!(e.to_string().contains("simulated publication"), "{e:#}");
        }
        // A reader outside the lock can see one rename before the other.
        let changed = |id: &str| {
            fs::read_to_string(root.join(format!("{id}.mz")))
                .unwrap()
                .contains("= 2")
        };
        observed_intermediate |= changed("first") != changed("second");
        let reader = CollaborationStore::open(root)?;
        assert_eq!(reader.revision()?, 1);
        assert!(changed("first") && changed("second"));
        assert_eq!(reader.load_change(&edit.ulid)?, edit);
        assert_eq!(reader.change_status(&edit.ulid)?, ChangeStatus::Applied);
        assert!(reader.list_pending_changes()?.is_empty());
        assert!(!root.join(".muzdesk/pending.json").exists());
        if done {
            assert!(observed_intermediate);
            return Ok(());
        }
    }
    panic!("no successful publication after testing every boundary")
}
