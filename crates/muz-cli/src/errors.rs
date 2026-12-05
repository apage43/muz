//! How `mz` reports typed failures.

use muz_render::RenderError;

/// A typed failure shown as `error[<code>]: <message>`, once: the wrapped
/// error stays reachable through `downcast_ref::<Coded<E>>()`.
#[derive(Debug)]
pub(crate) struct Coded<E>(pub(crate) E);

/// Errors that carry a diagnostic code.
pub(crate) trait HasCode {
    fn code(&self) -> &str;
}

impl HasCode for RenderError {
    fn code(&self) -> &str {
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
