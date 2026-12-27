//! What a desktop session owes the applications started in it.
//!
//! Browsers open a download's folder through D-Bus services, the desktop
//! portal or `xdg-open`. Services started by D-Bus or systemd do not inherit
//! rwm's environment, so without this they have no display to open a window
//! on and nothing happens.

use std::process::{Command, Stdio};

const EXPORTED: [&str; 3] = ["DISPLAY", "XAUTHORITY", "XDG_CURRENT_DESKTOP"];

/// Name the desktop and hand the display to D-Bus and systemd user services.
/// Call once at startup, before any thread or child exists.
pub fn export_environment() {
    if std::env::var_os("XDG_CURRENT_DESKTOP").is_none_or(|v| v.is_empty()) {
        std::env::set_var("XDG_CURRENT_DESKTOP", "rwm");
    }
    let present: Vec<&str> = EXPORTED
        .into_iter()
        .filter(|name| std::env::var_os(name).is_some())
        .collect();
    let status = Command::new("dbus-update-activation-environment")
        .arg("--systemd")
        .args(present)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !matches!(status, Ok(s) if s.success()) {
        tracing::debug!(?status, "D-Bus activation environment not updated");
    }
}
