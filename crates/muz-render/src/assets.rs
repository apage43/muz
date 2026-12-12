//! Digests of the files kernels read, folded into each node's source digest
//! so the checkpoint key (and every downstream cache key) changes when a
//! sample, SFZ program or impulse response is edited in place.

use muz_types::DeviceInstanceSpec;
use sha2::{Digest, Sha256};
use std::path::Path;

/// Digest of every file `instance` reads (see
/// [`muz_kernels::device_asset_files`]); zero when it reads none.
///
/// Each file contributes its path and its identity on disk: device, inode,
/// length, and modification and status-change times to the nanosecond. Any
/// write to a file moves its status-change time, which no tool can set back,
/// so an edit is always seen without reading gigabytes of samples on every
/// render. A file that cannot be inspected contributes the error kind; the
/// kernel reports the failure itself.
pub fn asset_source_digest(instance: &DeviceInstanceSpec) -> u64 {
    let files = muz_kernels::device_asset_files(instance);
    if files.is_empty() {
        return 0;
    }
    let mut hash = Sha256::new();
    hash.update(b"mz-render-assets-v1");
    for file in &files {
        let path = file.to_string_lossy();
        hash.update((path.len() as u64).to_le_bytes());
        hash.update(path.as_bytes());
        identity(file, &mut hash);
    }
    u64::from_le_bytes(hash.finalize()[..8].try_into().unwrap_or_default())
}

fn identity(path: &Path, hash: &mut Sha256) {
    match std::fs::metadata(path) {
        Ok(meta) => {
            hash.update([1]);
            hash.update(meta.len().to_le_bytes());
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                hash.update(meta.dev().to_le_bytes());
                hash.update(meta.ino().to_le_bytes());
                hash.update(meta.mtime().to_le_bytes());
                hash.update(meta.mtime_nsec().to_le_bytes());
                hash.update(meta.ctime().to_le_bytes());
                hash.update(meta.ctime_nsec().to_le_bytes());
            }
            #[cfg(not(unix))]
            if let Ok(since) = meta
                .modified()
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
            {
                hash.update(since.as_nanos().to_le_bytes());
            }
        }
        Err(error) => {
            hash.update([0]);
            hash.update(error.raw_os_error().unwrap_or_default().to_le_bytes());
        }
    }
}
