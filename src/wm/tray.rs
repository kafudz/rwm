//! System-tray residence and XEmbed icon/dock handling for the WM. Split from `wm.rs`; same `Wm` inherent impl.

use super::*;

impl Wm {
    pub fn refresh_systray(&mut self) -> Result<()> {
        // On a fast `exec` restart the previous X connection can take a short
        // moment to release _NET_SYSTEM_TRAY_S0. Do not leave the tray
        // permanently disabled after one failed startup attempt: the status
        // ticker heartbeat calls this method again and lets us retry.
        if self.systray.as_ref().is_some_and(|tray| tray.failed) {
            match Systray::start(&self.conn, &self.atoms, self.root, self.config) {
                Ok(Some(tray)) => self.systray = Some(tray),
                Ok(None) => self.systray = None,
                Err(error) => tracing::warn!("could not retry system tray startup: {error}"),
            }
        }
        self.adopt_orphaned_icons();
        let target = self.systray.as_ref().and_then(|tray| {
            tray.target_monitor_index(&self.monitors, self.focused_monitor, self.config)
        });
        let (status_width, controls_left, caps_right, clock_text_right) = match target {
            Some(idx) => {
                // Placement still needs an anchor when Caps is hidden so
                // after-Caps mode can keep its slot; public spans stay hidden.
                let caps = self.caps_anchor(idx);
                let caps_centered =
                    self.config.caps_lock_centered_with_clock() && self.config.theme.show_clock;
                let tray_controls_left = if caps_centered {
                    self.launcher_span(idx)
                        .map(|(x, _)| x)
                        .or_else(|| self.right_controls_left(idx))
                } else if self.config.theme.show_caps {
                    caps.map(|(x, _)| x)
                } else {
                    self.right_controls_left(idx)
                };
                (
                    self.status_width(idx),
                    // In the new centred group, the launcher is the first
                    // control to the right of the clock/tray. Legacy modes keep
                    // their Caps-left anchor for compatibility.
                    tray_controls_left,
                    caps.map(|(x, width)| x.saturating_add(width.min(i32::MAX as u32) as i32)),
                    if self.config.systray_after_caps_lock_active() {
                        None
                    } else {
                        self.center_module_layout_for_monitor(idx)
                            .and_then(|layout| layout.tray_clock_right)
                    },
                )
            }
            None => (self.status_width(self.focused_monitor), None, None, None),
        };
        if let Some(tray) = self.systray.as_mut() {
            tray.refresh(crate::systray::TrayRefresh {
                conn: &self.conn,
                monitors: &self.monitors,
                focused: self.focused_monitor,
                config: self.config,
                bar_height: self.bar.height,
                text_center_y: self.bar.font.cap_center_y(self.bar.height),
                status_width,
                controls_left,
                caps_right,
                clock_text_right,
            })?;
        }
        if let Some(tray) = self.systray.as_mut() {
            crate::util::discard_logged(
                tray.publish_icon_list(&self.conn, &self.atoms, self.root),
                "publish tray icon list",
            );
        }
        Ok(())
    }

    /// Re-dock tray icons that ended up orphaned on the root window (their
    /// tray host died or was recreated and the app did not re-embed).
    /// Candidates are windows recorded in `_RWM_TRAY_ICONS` or still
    /// carrying `_XEMBED_INFO`, excluding managed clients and our own
    /// bar/check windows. Scans are throttled to one per 30 s and skipped
    /// entirely while every saved icon is already docked.
    fn adopt_orphaned_icons(&mut self) {
        let Some(tray) = self.systray.as_ref() else {
            return;
        };
        if tray.failed {
            return;
        }
        if let Some(at) = self.tray_orphan_scan_at {
            if at.elapsed() < Duration::from_secs(30) {
                return;
            }
        }
        let saved = self
            .atoms
            .get_u32(&self.conn, self.root, self.atoms.rwm_tray_icons);
        let missing_saved = saved.iter().any(|id| !tray.is_icon(*id));
        if !missing_saved && !tray.icons.is_empty() {
            return;
        }
        self.tray_orphan_scan_at = Some(Instant::now());
        let Some(children) = self
            .conn
            .query_tree(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|tree| tree.children)
        else {
            return;
        };
        let atoms = self.atoms;
        let config = self.config;
        for child in children {
            if child == self.wm_check || self.client_key(child).is_some() {
                continue;
            }
            if self.monitors.iter().any(|m| m.bar_window == child) {
                continue;
            }
            let Some(tray) = self.systray.as_mut() else {
                return;
            };
            if tray.is_icon(child) || tray.window == child {
                continue;
            }
            if saved.contains(&child)
                || crate::systray::xembed_flags(&atoms, &self.conn, child).is_some()
            {
                if let Err(err) =
                    tray.handle_dock_request(&self.conn, &atoms, child, self.root, config)
                {
                    tracing::debug!(window = child, %err, "could not adopt orphaned tray icon");
                }
            }
        }
    }

    /// Reposition the tray and redraw the bar from the same layout state,
    /// so the clock never sits under a stale tray position (or vice versa)
    /// after the tray width changes.
    pub(crate) fn relayout_tray_and_bar(&mut self) {
        crate::util::discard_logged(self.refresh_systray(), "systray refresh");
        self.draw_all_bars();
    }

    pub fn handle_tray_message(&mut self, window: Window, data: [u32; 5]) -> Result<()> {
        let Some(tray) = self.systray.as_ref() else {
            return Ok(());
        };
        if tray.window != window {
            return Ok(());
        }
        if data[1] != crate::systray::SYSTEM_TRAY_REQUEST_DOCK {
            return Ok(());
        }
        let icon = data[2];
        if icon == 0
            || icon == self.root
            || icon == self.wm_check
            || self.client_key(icon).is_some()
            || self.monitors.iter().any(|m| m.bar_window == icon)
        {
            return Ok(());
        }
        let atoms = self.atoms;
        if let Some(tray) = self.systray.as_mut() {
            tray.handle_dock_request(&self.conn, &atoms, icon, self.root, self.config)?;
        }
        self.relayout_tray_and_bar();
        Ok(())
    }

    pub(crate) fn update_systray_icon_state(&mut self, window: Window) {
        let atoms = self.atoms;
        let mut changed = false;
        if let Some(tray) = self.systray.as_mut() {
            match tray.update_icon_state(&self.conn, &atoms, window) {
                Ok(flipped) => changed = flipped,
                Err(err) => tracing::warn!("failed to update tray icon state: {err}"),
            }
        }
        if changed {
            self.relayout_tray_and_bar();
        }
    }

    pub(crate) fn on_systray_icon_map(&mut self, window: Window) {
        let atoms = self.atoms;
        let mut ok = false;
        if let Some(tray) = self.systray.as_mut() {
            match tray.on_icon_map(&self.conn, &atoms, window) {
                Ok(()) => ok = true,
                Err(err) => tracing::warn!("failed to activate tray icon: {err}"),
            }
        }
        if ok {
            self.relayout_tray_and_bar();
        }
    }

    // ------------------------------------------------------- mouse support
}
