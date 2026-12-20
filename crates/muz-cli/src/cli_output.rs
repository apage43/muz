use anyhow::{Context, Result, anyhow};
use std::io::{self, Write};
use std::path::Path;

// A reader such as head can stop consuming a report. Handle that only
// here, so a failed subprocess pipe or a command error still propagates.
pub(crate) fn write_stdout(
    write: impl FnOnce(&mut io::StdoutLock<'_>) -> io::Result<()>,
) -> Result<()> {
    let mut out = io::stdout().lock();
    output_result(write(&mut out).and_then(|()| out.flush()))
}

pub(crate) fn output_result(result: io::Result<()>) -> Result<()> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => result.map_err(Into::into),
    }
}

pub(crate) fn report(text: impl std::fmt::Display) -> Result<()> {
    write_stdout(|out| writeln!(out, "{text}"))
}

/// Writes `bytes` beside `out` and renames them over it, so `out` is never half written (and
/// `--load` and `-o` may name the same file).
pub(crate) fn write_atomically(out: &Path, bytes: &[u8]) -> Result<()> {
    let dir = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = out
        .file_name()
        .and_then(|n| n.to_str())
        .with_context(|| format!("`{}` has no file name", out.display()))?;
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes).with_context(|| format!("failed writing `{}`", tmp.display()))?;
    std::fs::rename(&tmp, out).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow!("failed writing `{}`: {e}", out.display())
    })
}
