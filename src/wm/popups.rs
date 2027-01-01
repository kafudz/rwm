//! Spawning the built-in popups and menus. Split from `wm.rs`; same `Wm` inherent impl.

use super::*;

impl Wm {
    pub fn spawn(&mut self, argv: &[&str]) {
        if argv.is_empty() {
            return;
        }
        let program = if argv[0] == crate::config::DEFAULT_TERMINAL {
            crate::config::terminal_program()
        } else {
            argv[0]
        };
        match Command::new(program)
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => Self::track_child(child),
            Err(e) => tracing::error!("failed to spawn {:?}: {e}", program),
        }
    }

    /// Start `rwm --notifications`. It exits at once if there is no session
    /// bus or another notification daemon already owns the name.
    pub fn spawn_notification_server(&mut self) {
        let exe = std::env::current_exe().unwrap_or_else(|_| "/proc/self/exe".into());
        match Command::new(strip_deleted_suffix(exe))
            .arg("--notifications")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(child) => Self::track_child(child),
            Err(e) => tracing::error!("failed to start the notification server: {e}"),
        }
    }

    /// Open the month-calendar popup beneath the actual clock position. The
    /// clock may shift dynamically when right-side controls need more room, so
    /// using the monitor midpoint here would desynchronise the popup from its
    /// overline and clickable bar span.
    pub fn spawn_calendar(&mut self) {
        let monitor_idx = self.focused_monitor;
        let anchor_center = self.monitors.get(monitor_idx).and_then(|monitor| {
            self.center_module_layout_for_monitor(monitor_idx)
                .map(|layout| {
                    monitor
                        .full_geometry
                        .x
                        .saturating_add(layout.clock_span.0)
                        .saturating_add((layout.clock_span.1 / 2) as i32)
                })
        });
        self.spawn_popup(
            PopupKind::Calendar,
            "--calendar",
            anchor_center,
            PopupAnchor::Clock,
        );
    }

    /// Open a status popup hanging exactly below its own bar icon: the popup is
    /// centred on the icon's centre.
    pub(crate) fn spawn_status_popup(&mut self, kind: PopupKind, flag: &str, icon: StatusIcon) {
        let anchor = self.monitors.get(self.focused_monitor).and_then(|mon| {
            self.status_label_span(self.focused_monitor, icon)
                .map(|(x, w)| mon.full_geometry.x + x + (w / 2) as i32)
        });
        self.spawn_popup(kind, flag, anchor, PopupAnchor::Status(icon));
    }

    /// Network status, Wi-Fi networks and the connection editor.
    pub fn spawn_network(&mut self) {
        self.spawn_status_popup(PopupKind::Network, "--network", StatusIcon::Network);
    }

    /// Volume slider.
    pub fn spawn_volume(&mut self) {
        self.spawn_status_popup(PopupKind::Volume, "--volume", StatusIcon::Volume);
    }

    /// Battery level, below the battery icon.
    pub fn spawn_battery(&mut self) {
        self.spawn_status_popup(PopupKind::System, "--system", StatusIcon::Battery);
    }

    /// Brightness and screen-on time, below the screen icon.
    pub fn spawn_screen(&mut self) {
        self.spawn_status_popup(PopupKind::Screen, "--screen", StatusIcon::Screen);
    }

    /// The power/session popup, below the right-edge power button.
    pub fn spawn_power(&mut self) {
        self.spawn_status_popup(PopupKind::Power, "--power", StatusIcon::Power);
    }

    /// Bluetooth controls, opened from the network popup's bar entry.
    pub fn spawn_bluetooth(&mut self) {
        self.spawn_status_popup(PopupKind::Network, "--network", StatusIcon::Bluetooth);
    }

    /// Start `rwm <flag> --geometry <work area> [--bottom]` as a child.
    pub(crate) fn spawn_popup(
        &mut self,
        kind: PopupKind,
        flag: &str,
        anchor_center: Option<i32>,
        anchor: PopupAnchor,
    ) {
        let mut finished = false;
        let mut active_kind = None;
        if let Some((active, child)) = self.popup_child.as_mut() {
            match child.try_wait() {
                Ok(None) => active_kind = Some(*active),
                Ok(Some(_)) => finished = true,
                Err(error) => {
                    // Never drop a possibly-live child after a wait error:
                    // it may still own the global X11 input grabs.
                    tracing::warn!("could not inspect popup child state: {error}; stopping it");
                    let _ = child.kill();
                    let _ = child.wait();
                    finished = true;
                }
            }
        }
        if finished {
            self.popup_child = None;
        }
        if let Some(active) = active_kind {
            // Clicking the same bar item toggles its popup closed. Choosing a
            // different popup replaces the old one instead of stacking grabs.
            self.stop_popup_child();
            if active == kind {
                return;
            }
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| "/proc/self/exe".into());
        let exe = strip_deleted_suffix(exe);
        let area = self
            .monitors
            .get(self.focused_monitor)
            .map(|mon| mon.geometry)
            .unwrap_or(self.screen_rect);
        let geometry = format!("{},{},{},{}", area.x, area.y, area.w, area.h);
        let mut cmd = Command::new(exe);
        cmd.args([flag, "--geometry", &geometry]);
        if !self.config.top_bar {
            cmd.arg("--bottom");
        }
        if let Some(centre) = anchor_center {
            cmd.arg("--anchor-center").arg(centre.to_string());
        }
        match cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(child) => {
                self.popup_child = Some((kind, child));
                self.set_active_popup(self.focused_monitor, anchor);
            }
            Err(e) => {
                self.clear_active_popup();
                tracing::error!("failed to open {flag} popup: {e}");
            }
        }
    }

    /// Open the menu as a child process, from the bar button or a key, and mark
    /// the button with the active-popup overline. Only one runs at a time; a
    /// second click closes it. Using the current executable avoids depending on
    /// an external `dmenu` binary.
    pub fn spawn_launcher_menu(&mut self, mode: MenuMode) {
        let menu_is_running = if let Some((kind, child)) = self.popup_child.as_mut() {
            if *kind == PopupKind::Menu {
                match child.try_wait() {
                    Ok(None) => true,
                    Ok(Some(_)) => false,
                    Err(error) => {
                        tracing::warn!("could not inspect launcher menu child: {error}");
                        let _ = child.kill();
                        let _ = child.wait();
                        false
                    }
                }
            } else {
                false
            }
        } else {
            false
        };
        if menu_is_running {
            self.stop_popup_child();
            return;
        }
        // Only one built-in popup/menu child may be active at a time.
        self.stop_popup_child();
        let exe = std::env::current_exe().unwrap_or_else(|_| "/proc/self/exe".into());
        let exe = strip_deleted_suffix(exe);
        let mode = mode.as_arg().to_owned();
        let monitor_idx = self.focused_monitor;
        let area = self
            .monitors
            .get(monitor_idx)
            .map(|mon| mon.full_geometry)
            .unwrap_or(self.screen_rect);
        let geometry = format!("{},{},{},{}", area.x, area.y, area.w, area.h);
        // The bar launcher opens the application menu at the top-centre of
        // the focused monitor, rather than anchoring the popup to the menu
        // button. `menu_rect` uses the monitor geometry to centre it and keeps
        // the existing top margin. Keyboard-invoked menus use the same layout.
        let mut command = Command::new(exe);
        command.args(["--menu", &mode, "--geometry", &geometry]);
        match command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(child) => {
                self.popup_child = Some((PopupKind::Menu, child));
                self.set_active_popup(monitor_idx, PopupAnchor::Launcher);
            }
            Err(error) => {
                tracing::error!("failed to open applications menu: {error}");
            }
        }
    }
}
