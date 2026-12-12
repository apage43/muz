//! Native and embedded plugin editors. A standalone session never borrows
//! another process's display connection, window or surface.

#[cfg(target_os = "linux")]
mod window;
use crate::{HostError, PluginController};

use std::sync::atomic::{AtomicU64, Ordering};

/// Native parent handle owned by the embedding application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParentWindowHandle {
    X11Window(u64),
    WaylandSurface(usize),
    /// No foreign window. Ask for a top-level plugin-owned editor.
    Standalone,
}

impl ParentWindowHandle {
    pub fn is_null(self) -> bool {
        matches!(self, Self::X11Window(0) | Self::WaylandSurface(0))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EditorRect {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorMode {
    /// The plugin view is a child of the parent handle.
    Embedded,
    /// The plugin owns a top-level window marked transient for the parent.
    Floating,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorError {
    NullParent,
    NoGui,
    UnsupportedWindowApi,
    DisplayUnavailable,
    CreateFailed,
    AttachFailed,
    ShowFailed,
    NotResizable,
    ResizeRejected,
}

impl std::fmt::Display for EditorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NullParent => "parent window handle is null",
            Self::NoGui => "plugin has no GUI editor",
            Self::DisplayUnavailable => "this editor needs an X11 or XWayland display",
            Self::UnsupportedWindowApi => "plugin does not support this window system",
            Self::CreateFailed => "could not create plugin editor",
            Self::AttachFailed => "could not attach plugin editor to parent window",
            Self::ShowFailed => "could not show plugin editor",
            Self::NotResizable => "plugin editor is not resizable",
            Self::ResizeRejected => "plugin editor rejected the requested size",
        })
    }
}

impl std::error::Error for EditorError {}

/// Format-specific half of an editor. Calls happen on the plugin main thread in
/// the order `supports`, `create`, `size`, `attach`, `show`, then any number of
/// `resize` / `apply_resize_request`, and finally `destroy`.
pub trait EditorView {
    fn supports(&mut self, parent: ParentWindowHandle, mode: EditorMode) -> bool;
    fn create(&mut self, parent: ParentWindowHandle, mode: EditorMode) -> Result<(), EditorError>;
    fn size(&mut self) -> Option<EditorRect>;
    fn attach(&mut self, parent: ParentWindowHandle, mode: EditorMode) -> Result<(), EditorError>;
    fn show(&mut self) -> Result<(), EditorError>;
    fn resize(&mut self, rect: EditorRect) -> Result<EditorRect, EditorError>;
    fn take_resize_request(&mut self) -> Option<EditorRect> {
        None
    }
    /// Acknowledges a size the plugin itself asked for.
    fn apply_resize_request(&mut self, rect: EditorRect) -> Result<EditorRect, EditorError> {
        self.resize(rect)
    }
    fn closed(&self) -> bool {
        false
    }
    fn destroy(&mut self);
}

/// An open editor. Dropping the session destroys the plugin view exactly once.
pub struct PluginEditorSession {
    view: Box<dyn EditorView>,
    parent: ParentWindowHandle,
    mode: EditorMode,
    rect: EditorRect,
    #[cfg(target_os = "linux")]
    window: Option<window::TopLevel>,
}

impl PluginEditorSession {
    pub(crate) fn floating(controller: &mut dyn PluginController) -> Result<Self, HostError> {
        let result = controller.open_editor(ParentWindowHandle::Standalone);
        #[cfg(target_os = "linux")]
        if matches!(
            result,
            Err(HostError::Editor(EditorError::UnsupportedWindowApi))
        ) {
            let window = window::TopLevel::new()?;
            let mut editor = controller.open_editor(window.parent())?;
            if editor.mode() == EditorMode::Embedded {
                window.show(editor.rect())?;
            }
            editor.window = Some(window);
            return Ok(editor);
        }
        result
    }

    pub(crate) fn closed(&mut self) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(window) = self.window.take() {
            let alive = window.poll(self);
            self.window = Some(window);
            if !alive {
                return true;
            }
        }
        self.view.closed()
    }

    pub fn open(
        mut view: Box<dyn EditorView>,
        parent: ParentWindowHandle,
    ) -> Result<Self, EditorError> {
        if parent.is_null() {
            return Err(EditorError::NullParent);
        }
        let mode = [EditorMode::Embedded, EditorMode::Floating]
            .into_iter()
            .filter(|&mode| {
                parent != ParentWindowHandle::Standalone || mode == EditorMode::Floating
            })
            .find(|&mode| view.supports(parent, mode))
            .ok_or(EditorError::UnsupportedWindowApi)?;
        view.create(parent, mode)?;
        // From here on `Drop` guarantees `destroy` on every failure path.
        let mut session = Self {
            view,
            parent,
            mode,
            rect: EditorRect::default(),
            #[cfg(target_os = "linux")]
            window: None,
        };
        if mode == EditorMode::Embedded {
            session.rect = session.view.size().unwrap_or_default();
        }
        if parent != ParentWindowHandle::Standalone {
            session.view.attach(parent, mode)?;
        }
        session.view.show()?;
        Ok(session)
    }

    pub fn parent(&self) -> ParentWindowHandle {
        self.parent
    }

    pub fn mode(&self) -> EditorMode {
        self.mode
    }

    pub fn rect(&self) -> EditorRect {
        self.rect
    }

    /// Host-initiated resize; returns the size the plugin actually accepted.
    pub fn resize(&mut self, rect: EditorRect) -> Result<EditorRect, EditorError> {
        self.rect = self.view.resize(rect)?;
        Ok(self.rect)
    }

    /// Applies a pending plugin-initiated resize. A returned rect is the new
    /// size the embedding application should give the parent window.
    pub fn pump(&mut self) -> Option<EditorRect> {
        let requested = self.view.take_resize_request()?;
        self.rect = self.view.apply_resize_request(requested).ok()?;
        #[cfg(target_os = "linux")]
        if let Some(window) = &self.window {
            let _ = window.resize(self.rect);
        }
        Some(self.rect)
    }

    pub fn close(self) {}
}

impl Drop for PluginEditorSession {
    fn drop(&mut self) {
        self.view.destroy();
    }
}

/// Lock-free mailbox for a plugin-initiated resize (`0` means empty).
#[derive(Default)]
pub(crate) struct ResizeRequest(AtomicU64);

impl ResizeRequest {
    pub(crate) fn post(&self, rect: EditorRect) -> bool {
        if rect.width == 0 || rect.height == 0 {
            return false;
        }
        self.0.store(
            (u64::from(rect.width) << 32) | u64::from(rect.height),
            Ordering::Release,
        );
        true
    }

    pub(crate) fn take(&self) -> Option<EditorRect> {
        let packed = self.0.swap(0, Ordering::AcqRel);
        (packed != 0).then_some(EditorRect {
            width: (packed >> 32) as u32,
            height: packed as u32,
        })
    }
}
