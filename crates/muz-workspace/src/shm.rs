use muz_proto::{SHM_TELEMETRY_MAGIC, ShmTelemetrySnapshot};
use std::{
    fs::{File, OpenOptions},
    io,
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::Path,
    ptr::NonNull,
    sync::atomic::{AtomicU64, Ordering::SeqCst},
};

const SIZE: usize = size_of::<ShmTelemetrySnapshot>();
const WORDS: usize = SIZE / 8;
const SEQ: usize = std::mem::offset_of!(ShmTelemetrySnapshot, sequence) / 8;
// The wire struct consists entirely of initialized integers and IEEE floats, without padding.
const _: () = assert!(SIZE == 576 && SEQ == 1);
struct Mapping {
    ptr: NonNull<AtomicU64>,
    _file: File,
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
            _file: file,
        })
    }
    fn word(&self, index: usize) -> &AtomicU64 {
        debug_assert!(index < WORDS);
        unsafe { &*self.ptr.as_ptr().add(index) }
    }
}
impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), SIZE);
        }
    }
}
pub struct TelemetryShmWriter(Mapping);
impl TelemetryShmWriter {
    pub fn create(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        file.try_lock()?;
        file.set_len(SIZE as u64)?;
        let mut writer = Self(Mapping::new(file, true)?);
        writer.publish(&ShmTelemetrySnapshot::default());
        Ok(writer)
    }
    pub fn publish(&mut self, frame: &ShmTelemetrySnapshot) {
        let mut frame = *frame;
        frame.magic = SHM_TELEMETRY_MAGIC;
        let words: [u64; WORDS] = unsafe { std::mem::transmute(frame) };
        let seq = self.0.word(SEQ);
        let odd = seq.load(SeqCst).wrapping_add(1) | 1;
        seq.store(odd, SeqCst);
        for (i, value) in words.into_iter().enumerate() {
            if i != SEQ {
                self.0.word(i).store(value, SeqCst);
            }
        }
        seq.store(odd.wrapping_add(1), SeqCst);
    }
}
pub struct TelemetryShmReader(Mapping);
impl TelemetryShmReader {
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self(Mapping::new(File::open(path)?, false)?))
    }
    pub fn try_read(&self) -> Option<ShmTelemetrySnapshot> {
        let sequence = self.0.word(SEQ).load(SeqCst);
        if sequence & 1 != 0 {
            return None;
        }
        let words: [u64; WORDS] = std::array::from_fn(|i| self.0.word(i).load(SeqCst));
        if sequence != self.0.word(SEQ).load(SeqCst) || words[0] != SHM_TELEMETRY_MAGIC {
            return None;
        }
        Some(unsafe { std::mem::transmute::<[u64; WORDS], ShmTelemetrySnapshot>(words) })
    }
}
