//! Lets the tray and the settings app start each other, with one copy of each.

use std::path::PathBuf;

use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::Connection;

/// Bus name held by the running settings app.
pub const GUI_NAME: &str = "net.blackshark1.Gui";
/// Bus name held by the running tray.
pub const TRAY_NAME: &str = "net.blackshark1.Tray";

pub const GUI_BIN: &str = "blackshark-gui";
pub const TRAY_BIN: &str = "blackshark-tray";

/// Set by the desktop when it launches an app; Wayland only lets a window come to the
/// front if the request carries it.
pub const ACTIVATION_TOKEN_VAR: &str = "XDG_ACTIVATION_TOKEN";

/// Session variables to hand to the new process, since the systemd user manager
/// doesn't have them on every desktop.
const SESSION_VARS: [&str; 6] = [
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "DBUS_SESSION_BUS_ADDRESS",
];

/// Interface of the running settings app, called by a second launch.
#[zbus::proxy(
    interface = "net.blackshark1.Gui",
    default_service = "net.blackshark1.Gui",
    default_path = "/net/blackshark1/Gui"
)]
pub trait Gui {
    /// Bring the window to the front. `activation_token` may be empty.
    fn show(&self, activation_token: &str) -> zbus::Result<()>;
}

/// Take `name` on the session bus. False if another copy already holds it.
/// The bus frees the name when the process ends, so a crash leaves nothing stale.
pub async fn claim_name(conn: &Connection, name: &'static str) -> zbus::Result<bool> {
    match conn
        .request_name_with_flags(name, RequestNameFlags::DO_NOT_QUEUE)
        .await
    {
        Ok(reply) => Ok(matches!(
            reply,
            RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner
        )),
        Err(zbus::Error::NameTaken) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The program next to this one, or just its name (looked up on `PATH`) if it isn't there.
fn sibling(bin: &str) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join(bin)))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| bin.into())
}

/// Start `bin` in a systemd unit of its own, so that it outlives this process and the
/// terminal or app scope this process was started from.
pub async fn start(bin: &str, activation_token: Option<&str>) -> Result<(), String> {
    let mut cmd = tokio::process::Command::new("systemd-run");
    cmd.args(["--user", "--quiet", "--collect"]);
    for var in SESSION_VARS {
        if std::env::var_os(var).is_some() {
            cmd.arg(format!("--setenv={var}"));
        }
    }
    if let Some(token) = activation_token {
        cmd.arg(format!("--setenv={ACTIVATION_TOKEN_VAR}={token}"));
    }
    let out = cmd
        .arg(sibling(bin))
        .output()
        .await
        .map_err(|e| format!("Could not run systemd-run: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    Err(format!("Could not start {bin}: {}", stderr.trim()))
}
