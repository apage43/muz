//! Loader-owned X11 / XWayland top level for a plugin that can only embed.
//! All requests and events stay on the controller's thread.
use super::{EditorError, EditorRect, ParentWindowHandle, PluginEditorSession};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask, PropMode,
    Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT};

pub(super) struct TopLevel {
    connection: RustConnection,
    window: Window,
    protocols: Atom,
    delete: Atom,
}

impl TopLevel {
    pub(super) fn new() -> Result<Self, EditorError> {
        Self::create().map_err(|_| EditorError::DisplayUnavailable)
    }

    fn create() -> Result<Self, Box<dyn std::error::Error>> {
        let (connection, screen) = x11rb::connect(None)?;
        let root = connection.setup().roots[screen].root;
        let window = connection.generate_id()?;
        connection
            .create_window(
                COPY_DEPTH_FROM_PARENT,
                window,
                root,
                0,
                0,
                640,
                480,
                0,
                WindowClass::INPUT_OUTPUT,
                COPY_FROM_PARENT,
                &CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
            )?
            .check()?;
        let protocols = connection
            .intern_atom(false, b"WM_PROTOCOLS")?
            .reply()?
            .atom;
        let delete = connection
            .intern_atom(false, b"WM_DELETE_WINDOW")?
            .reply()?
            .atom;
        connection
            .change_property32(
                PropMode::REPLACE,
                window,
                protocols,
                AtomEnum::ATOM,
                &[delete],
            )?
            .check()?;
        connection
            .change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                b"mz - Plugin editor",
            )?
            .check()?;
        Ok(Self {
            connection,
            window,
            protocols,
            delete,
        })
    }

    pub(super) fn parent(&self) -> ParentWindowHandle {
        ParentWindowHandle::X11Window(self.window.into())
    }

    pub(super) fn show(&self, size: EditorRect) -> Result<(), EditorError> {
        self.resize(size)?;
        self.connection
            .map_window(self.window)
            .map_err(|_| EditorError::ShowFailed)?
            .check()
            .map_err(|_| EditorError::ShowFailed)
    }

    pub(super) fn resize(&self, size: EditorRect) -> Result<(), EditorError> {
        if size.width == 0 || size.height == 0 {
            return Ok(());
        }
        let bounds = ConfigureWindowAux::new()
            .width(size.width)
            .height(size.height);
        self.connection
            .configure_window(self.window, &bounds)
            .map_err(|_| EditorError::ResizeRejected)?
            .check()
            .map_err(|_| EditorError::ResizeRejected)
    }

    /// False on a native close or lost display. The session detaches its
    /// view first, then dropping this connection destroys the parent.
    pub(super) fn poll(&self, editor: &mut PluginEditorSession) -> bool {
        for _ in 0..32 {
            match self.connection.poll_for_event() {
                Ok(None) => break,
                Ok(Some(Event::ClientMessage(event)))
                    if event.type_ == self.protocols
                        && event.data.as_data32()[0] == self.delete =>
                {
                    return false;
                }
                Ok(Some(Event::DestroyNotify(_))) | Err(_) => return false,
                Ok(Some(Event::ConfigureNotify(event))) => {
                    let size = EditorRect {
                        width: event.width.into(),
                        height: event.height.into(),
                    };
                    if editor.rect() != size {
                        let accepted = editor.resize(size).unwrap_or_else(|_| editor.rect());
                        if size != accepted && self.resize(accepted).is_err() {
                            return false;
                        }
                    }
                }
                _ => {}
            }
        }
        true
    }
}
