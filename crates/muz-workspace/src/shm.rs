//! Shared-memory telemetry region (`$XDG_RUNTIME_DIR/mz/telemetry.shm`).
//!
//! Ownership rule: the region has at most one writer at a time, the process whose open file
//! description holds an exclusive open-file-description (OFD) lock on the file. The process
//! running the live engine acquires it for as long as it publishes. `mz-daemon`
//! never keeps it: it takes it only to publish an idle frame (at start-up and when a
//! transport-lease holder goes away) and only if no engine owns it, so the daemon and a desk
//! coexist in either start order. A would-be writer that finds the region owned gets
//! `Ok(None)` from [`TelemetryShmWriter::try_acquire`] and may retry later; it is never an
//! error to start while another process publishes. Readers never take the lock: they test it
//! (`F_OFD_GETLK`) to tell a live publisher from a frame left behind by one that died.
use muz_proto::{SHM_TELEMETRY_MAGIC, ShmTelemetrySnapshot};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::atomic::{AtomicU64, Ordering::SeqCst},
};

const SIZE: usize = size_of::<ShmTelemetrySnapshot>();
const WORDS: usize = SIZE / 8;
const SEQ: usize = std::mem::offset_of!(ShmTelemetrySnapshot, sequence) / 8;
// The wire struct consists entirely of initialized integers and IEEE floats, without padding.
const _: () = assert!(SIZE == 600 && SEQ == 1);

/// How long a would-be writer waits for a region that is only briefly held: the daemon's idle
/// publish, or a lock that lingers while a concurrently forked child has not yet exec'd.
const BRIEF_HOLD: std::time::Duration = std::time::Duration::from_millis(100);

/// Path of the telemetry region inside `runtime_dir` (default `$XDG_RUNTIME_DIR/mz`).
pub fn telemetry_shm_path(runtime_dir: Option<&Path>) -> PathBuf {
    runtime_dir
        .map(PathBuf::from)
        .unwrap_or_else(crate::xdg_runtime_dir)
        .join("telemetry.shm")
}

/// Creates the private runtime directory (mode 0700) that holds the socket and the region,
/// and refuses one that exists but belongs to another ordinary user (someone squatting on the
/// path). A root-owned directory such as `/tmp`, named explicitly for a socket, is accepted.
pub fn ensure_runtime_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(dir)?;
    // SAFETY: plain syscall without arguments.
    let owner = fs::metadata(dir)?.uid();
    if owner != unsafe { libc::geteuid() } && owner != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("`{}` belongs to another user", dir.display()),
        ));
    }
    Ok(())
}

// The `F_*LCK` constants are `c_int` on Linux and `c_short` on macOS.
fn flock_record(kind: impl Into<libc::c_int>) -> libc::flock {
    // SAFETY: `flock` is a plain C struct for which all-zero is a valid value.
    let mut record: libc::flock = unsafe { std::mem::zeroed() };
    record.l_type = kind.into() as _;
    record.l_whence = libc::SEEK_SET as _;
    record
}

/// Takes the whole-file OFD write lock without blocking; `Ok(false)` when another open file
/// description holds a conflicting lock.
fn try_ofd_write_lock(file: &File) -> io::Result<bool> {
    let mut record = flock_record(libc::F_WRLCK);
    // SAFETY: valid descriptor and a properly initialised `flock`.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &mut record) } == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EAGAIN) | Some(libc::EACCES) => Ok(false),
        _ => Err(err),
    }
}

/// Whether another open file description holds the writer lock (without taking anything).
fn ofd_write_locked(file: &File) -> io::Result<bool> {
    let mut record = flock_record(libc::F_RDLCK);
    // SAFETY: valid descriptor and a properly initialised `flock`.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_GETLK, &mut record) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(record.l_type != libc::F_UNLCK as libc::c_short)
}

struct Mapping {
    ptr: NonNull<AtomicU64>,
    file: File,
}
// All accesses to the shared region use naturally aligned atomics.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}
impl Mapping {
    fn new(file: File, writable: bool) -> io::Result<Self> {
        if file.metadata()?.len() != SIZE as u64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let prot = libc::PROT_READ | if writable { libc::PROT_WRITE } else { 0 };
        let addr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                SIZE,
                prot,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if addr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            ptr: NonNull::new(addr.cast()).unwrap(),
            file,
        })
    }
    fn word(&self, index: usize) -> &AtomicU64 {
        debug_assert!(index < WORDS);
        unsafe { &*self.ptr.as_ptr().add(index) }
    }
    fn load(&self) -> [u64; WORDS] {
        std::array::from_fn(|i| self.word(i).load(SeqCst))
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), SIZE);
        }
    }
}

/// Exclusive writer of the telemetry region (see the module documentation for the rule).
pub struct TelemetryShmWriter {
    map: Mapping,
    last: ShmTelemetrySnapshot,
}
impl TelemetryShmWriter {
    /// Becomes the writer if no other process owns the region, creating the runtime directory
    /// and the file as needed. `Ok(None)` means another writer owns it right now.
    pub fn try_acquire(path: &Path) -> io::Result<Option<Self>> {
        if let Some(dir) = path.parent() {
            ensure_runtime_dir(dir)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        if !try_ofd_write_lock(&file)? {
            return Ok(None);
        }
        file.set_len(SIZE as u64)?;
        let map = Mapping::new(file, true)?;
        let words = map.load();
        let last = if words[0] == SHM_TELEMETRY_MAGIC {
            // SAFETY: every bit pattern is a valid `ShmTelemetrySnapshot` (integers and floats).
            unsafe { std::mem::transmute::<[u64; WORDS], ShmTelemetrySnapshot>(words) }
        } else {
            ShmTelemetrySnapshot::default()
        };
        Ok(Some(Self { map, last }))
    }
    /// Like [`Self::try_acquire`] but reports an owned region as `ErrorKind::WouldBlock`, and
    /// publishes a default frame so readers see a valid region at once. A region held only
    /// for an instant (the daemon publishing an idle frame) is waited for briefly, so an engine
    /// starting at that moment still becomes the writer; only a region another engine keeps
    /// is `WouldBlock`.
    pub fn create(path: &Path) -> io::Result<Self> {
        let give_up = std::time::Instant::now() + BRIEF_HOLD;
        let mut writer = loop {
            if let Some(writer) = Self::try_acquire(path)? {
                break writer;
            }
            if std::time::Instant::now() >= give_up {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        writer.publish(&ShmTelemetrySnapshot::default());
        Ok(writer)
    }
    /// The frame most recently published to this region (by any writer, before this one).
    pub fn last_published(&self) -> ShmTelemetrySnapshot {
        self.last
    }
    pub fn publish(&mut self, frame: &ShmTelemetrySnapshot) {
        let mut frame = *frame;
        frame.magic = SHM_TELEMETRY_MAGIC;
        let seq = self.map.word(SEQ);
        let odd = seq.load(SeqCst).wrapping_add(1) | 1;
        frame.sequence = odd.wrapping_add(1);
        let words: [u64; WORDS] = unsafe { std::mem::transmute(frame) };
        seq.store(odd, SeqCst);
        for (i, value) in words.into_iter().enumerate() {
            if i != SEQ {
                self.map.word(i).store(value, SeqCst);
            }
        }
        seq.store(frame.sequence, SeqCst);
        self.last = frame;
    }
    /// Publishes the last frame with transport stopped and meters cleared.
    pub fn publish_idle(&mut self) {
        let frame = idle_frame(self.last);
        self.publish(&frame);
    }
}
impl Drop for TelemetryShmWriter {
    /// A writer that goes away stops claiming to play: readers would otherwise see its last
    /// frame frozen. (A writer that crashes leaves it; readers detect that as `Stale`.)
    fn drop(&mut self) {
        if self.last.playing != 0 || self.last.generation != 0 {
            self.publish_idle();
        }
    }
}

/// `frame` with transport stopped and meters and load cleared; position, rate and underrun
/// count are kept.
pub fn idle_frame(frame: ShmTelemetrySnapshot) -> ShmTelemetrySnapshot {
    ShmTelemetrySnapshot {
        generation: 0,
        playing: 0,
        cpu_load_permille: 0,
        peak_load_permille: 0,
        active_strips: 0,
        strip_peak_l: [0.0; 64],
        strip_peak_r: [0.0; 64],
        master_peak_l: 0.0,
        master_peak_r: 0.0,
        ..frame
    }
}

/// Publishes an idle frame if, and only if, no other process owns the region; returns whether
/// it published. Used by `mz-daemon`, which must never displace an engine. A lock can linger
/// for an instant after its owner closed the file (a child forked concurrently still holds
/// the description until it execs), so a busy region is retried for a few milliseconds.
pub fn publish_idle_if_unowned(path: &Path) -> io::Result<bool> {
    let give_up = std::time::Instant::now() + BRIEF_HOLD;
    loop {
        if let Some(mut writer) = TelemetryShmWriter::try_acquire(path)? {
            writer.publish_idle();
            return Ok(true);
        }
        if std::time::Instant::now() >= give_up {
            return Ok(false);
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// One consistent read of the region, classified by whether its writer is still alive.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TelemetryRead {
    /// A writer owns the region and is publishing.
    Live(ShmTelemetrySnapshot),
    /// No writer owns the region and the last frame says the transport is stopped.
    Idle(ShmTelemetrySnapshot),
    /// No writer owns the region but the last frame still claims to be playing: its publisher
    /// died without a final frame. The values are not current.
    Stale(ShmTelemetrySnapshot),
}
impl TelemetryRead {
    pub fn snapshot(&self) -> &ShmTelemetrySnapshot {
        match self {
            Self::Live(s) | Self::Idle(s) | Self::Stale(s) => s,
        }
    }
}

pub struct TelemetryShmReader(Mapping);
impl TelemetryShmReader {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        Ok(Self(Mapping::new(file, false)?))
    }
    /// One attempt; `None` while a write is in progress or before any frame was published.
    pub fn try_read(&self) -> Option<ShmTelemetrySnapshot> {
        let sequence = self.0.word(SEQ).load(SeqCst);
        if sequence & 1 != 0 {
            return None;
        }
        let words = self.0.load();
        if sequence != self.0.word(SEQ).load(SeqCst) || words[0] != SHM_TELEMETRY_MAGIC {
            return None;
        }
        Some(unsafe { std::mem::transmute::<[u64; WORDS], ShmTelemetrySnapshot>(words) })
    }
    /// Whether some process currently owns the region as its writer.
    pub fn writer_alive(&self) -> io::Result<bool> {
        ofd_write_locked(&self.0.file)
    }
    /// A consistent frame with its liveness. Retries torn reads briefly; a region that stays
    /// unreadable (never published, or a writer died mid-frame) is `ErrorKind::InvalidData`.
    pub fn read(&self) -> io::Result<TelemetryRead> {
        for attempt in 0..1000 {
            let alive = self.writer_alive()?;
            if let Some(frame) = self.try_read() {
                return Ok(if alive {
                    TelemetryRead::Live(frame)
                } else if frame.playing == 0 {
                    TelemetryRead::Idle(frame)
                } else {
                    TelemetryRead::Stale(frame)
                });
            }
            if !alive && attempt > 0 {
                break;
            }
            std::thread::yield_now();
        }
        Err(io::ErrorKind::InvalidData.into())
    }
}
