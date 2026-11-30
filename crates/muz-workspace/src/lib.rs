//! Multi-client lease-fenced `mz-daemon`, supervised out-of-process render &
//! plugin-scan worker pool, `~/.cache/mz/{stems,vocals}` bounded LRU memoizer,
//! and `.muzdesk/` ULID CAS event store.

use std::path::PathBuf;

pub fn xdg_pack_vault_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .map(|base| base.join("mz/packs"))
}
