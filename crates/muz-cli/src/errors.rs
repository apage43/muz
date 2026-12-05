//! How `mz` reports typed failures, and the process exit status each kind of
//! failure gives.

use muz_render::RenderError;
use muz_types::DiagCode;
use std::process::ExitCode;

/// A typed failure shown as `error[<code>]: <message>`, once: the wrapped
/// error stays reachable through `downcast_ref::<Coded<E>>()`.
#[derive(Debug)]
pub(crate) struct Coded<E>(pub(crate) E);

/// Errors that carry a diagnostic code.
pub(crate) trait HasCode {
    fn code(&self) -> DiagCode;
}

impl HasCode for RenderError {
    fn code(&self) -> DiagCode {
        RenderError::code(self)
    }
}

impl<E: HasCode + std::fmt::Display> std::fmt::Display for Coded<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "error[{}]: {}", self.0.code(), self.0)
    }
}

impl<E: HasCode + std::error::Error> std::error::Error for Coded<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// The exit status of `mz`, by what went wrong. Any failure not marked as
/// one of the others (a render, I/O, the daemon, a plugin) is
/// [`Exit::Runtime`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exit {
    /// The command did what it was asked.
    Success = 0,
    /// A check failed: `mz check` rules or assertions, `mz fmt --check`
    /// finding an unformatted file, `mz dawproject --strict` refusing an
    /// inexact export.
    CheckFailed = 1,
    /// The command line was wrong: unknown command or flag, a malformed or
    /// out-of-range argument (clap exits with this status too).
    Usage = 2,
    /// The source did not compile: parse, analysis, evaluation or
    /// performance errors.
    Compile = 3,
    /// Rendering or anything else at run time failed.
    Runtime = 4,
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        ExitCode::from(exit as u8)
    }
}

/// A failure that sets [`Exit`]: its message is what `mz` prints.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) exit: Exit,
    pub(crate) message: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

fn failure(exit: Exit, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Failure {
        exit,
        message: message.into(),
    })
}

/// A failed check ([`Exit::CheckFailed`]).
pub(crate) fn check_failed(message: impl Into<String>) -> anyhow::Error {
    failure(Exit::CheckFailed, message)
}

/// A wrong command line ([`Exit::Usage`]).
pub(crate) fn usage(message: impl Into<String>) -> anyhow::Error {
    failure(Exit::Usage, message)
}

/// Source that does not compile ([`Exit::Compile`]); its diagnostics have
/// been printed.
pub(crate) fn compile_failed(message: impl Into<String>) -> anyhow::Error {
    failure(Exit::Compile, message)
}

/// The exit status of a failed command: the first [`Failure`] in its chain,
/// otherwise [`Exit::Runtime`].
pub(crate) fn exit_of(error: &anyhow::Error) -> Exit {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<Failure>())
        .map_or(Exit::Runtime, |f| f.exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn each_failure_kind_has_its_own_exit_status() {
        let statuses = [
            Exit::Success,
            Exit::CheckFailed,
            Exit::Usage,
            Exit::Compile,
            Exit::Runtime,
        ]
        .map(|e| e as u8);
        assert_eq!(statuses, [0, 1, 2, 3, 4]);
        assert_eq!(exit_of(&check_failed("x")), Exit::CheckFailed);
        assert_eq!(exit_of(&usage("x")), Exit::Usage);
        assert_eq!(exit_of(&compile_failed("x")), Exit::Compile);
        assert_eq!(exit_of(&anyhow::anyhow!("disk full")), Exit::Runtime);
        // Context added on the way up keeps the status.
        let wrapped = Err::<(), _>(compile_failed("x")).context("while importing");
        assert_eq!(exit_of(&wrapped.unwrap_err()), Exit::Compile);
    }
}
