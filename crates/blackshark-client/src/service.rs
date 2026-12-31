//! Controls the `blacksharkd` systemd user service for the tray and the settings app.

use std::time::Duration;

const UNIT: &str = "blacksharkd";

/// How long to let the service settle before deciding that a start worked: systemd
/// reports success as soon as the process is spawned, even if it exits right away.
const SETTLE: Duration = Duration::from_secs(1);

/// Shown instead of systemd's "inactive" when the unit file doesn't exist.
pub const NOT_INSTALLED: &str = "not installed";

const NOT_INSTALLED_HELP: &str = "The BlackShark background service isn't installed. \
    Run ./install.sh from the folder you extracted, then try again.";

/// The service state: systemd's `ActiveState`, [`NOT_INSTALLED`], or "unknown".
pub async fn status() -> String {
    let out = tokio::process::Command::new("systemctl")
        .args([
            "--user",
            "show",
            UNIT,
            "-p",
            "LoadState",
            "-p",
            "ActiveState",
        ])
        .output()
        .await;
    match out {
        Ok(o) if o.status.success() => parse_status(&String::from_utf8_lossy(&o.stdout)),
        _ => "unknown".into(),
    }
}

fn parse_status(show: &str) -> String {
    let get = |key: &str| {
        show.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .map(str::trim)
    };
    match (get("LoadState"), get("ActiveState")) {
        // A unit deleted while running stays active until it is stopped.
        (Some("not-found"), Some("inactive" | "failed")) => NOT_INSTALLED.into(),
        (_, Some(active)) if !active.is_empty() => active.into(),
        _ => "unknown".into(),
    }
}

/// Run `systemctl --user <action> blacksharkd`. The error is a message for the user.
pub async fn control(action: &str) -> Result<(), String> {
    let out = tokio::process::Command::new("systemctl")
        .args(["--user", action, UNIT])
        .output()
        .await
        .map_err(|e| format!("Could not run systemctl: {e}"))?;
    if !out.status.success() {
        if status().await == NOT_INSTALLED {
            return Err(NOT_INSTALLED_HELP.into());
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "Could not {action} the background service: {}",
            stderr.trim()
        ));
    }
    if action != "stop" {
        tokio::time::sleep(SETTLE).await;
        let now = status().await;
        if now != "active" {
            return Err(format!(
                "The background service started but didn't stay running (now: {now}). \
                 To see why, run: journalctl --user -u {UNIT} -n 30"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unit_state() {
        assert_eq!(
            parse_status("LoadState=loaded\nActiveState=active\n"),
            "active"
        );
        assert_eq!(
            parse_status("ActiveState=failed\nLoadState=loaded\n"),
            "failed"
        );
        assert_eq!(
            parse_status("LoadState=not-found\nActiveState=inactive\n"),
            NOT_INSTALLED
        );
        assert_eq!(
            parse_status("LoadState=not-found\nActiveState=active\n"),
            "active"
        );
        assert_eq!(parse_status(""), "unknown");
    }
}
