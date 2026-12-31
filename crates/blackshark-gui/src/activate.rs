//! Brings the existing window to the front when the app is launched a second time.

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use slint::ComponentHandle;
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_registry, wl_surface::WlSurface};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::{self, XdgActivationV1};

use crate::MainWindow;

/// Must run on the event loop thread.
pub fn bring_to_front(window: &MainWindow, token: &str) {
    if !token.is_empty() {
        match activate_wayland(window.window(), token) {
            Ok(true) => return,
            Ok(false) => {} // not on Wayland
            Err(e) => eprintln!("blackshark-gui: could not activate the window: {e}"),
        }
    }
    // Without a token no app may raise its own window, but a newly mapped one opens in front.
    let _ = window.hide();
    if let Err(e) = window.show() {
        eprintln!("blackshark-gui: could not show the window: {e}");
    }
}

struct State;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgActivationV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &XdgActivationV1,
        _: xdg_activation_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Neither winit nor Slint can use a token on a window that already exists, so send the
/// request on their Wayland connection ourselves. False when not running on Wayland.
fn activate_wayland(
    window: &slint::Window,
    token: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    let handle = window.window_handle();
    let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) = (
        handle.display_handle()?.as_raw(),
        handle.window_handle()?.as_raw(),
    ) else {
        return Ok(false);
    };

    // SAFETY: both pointers come from the live window that `handle` keeps alive, and this
    // runs on the event loop thread, so the window can't be destroyed meanwhile. A foreign
    // display is not disconnected when the backend is dropped.
    let (conn, surface) = unsafe {
        let conn = Connection::from_backend(Backend::from_foreign_display(
            display.display.as_ptr().cast(),
        ));
        let id = ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast())?;
        let surface = WlSurface::from_id(&conn, id)?;
        (conn, surface)
    };

    let (globals, queue) = registry_queue_init::<State>(&conn)?;
    let activation: XdgActivationV1 = globals.bind(&queue.handle(), 1..=1, ())?;
    activation.activate(token.to_owned(), &surface);
    activation.destroy();
    conn.flush()?;
    Ok(true)
}
