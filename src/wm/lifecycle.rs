//! Quit/restart/refresh and popup dismissal plumbing. Split from `wm.rs`; same `Wm` inherent impl.

use super::*;

impl Wm {
    pub fn kill_client(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let window = self.clients[key].window;
        if !self.request_close(window) {
            self.conn.kill_client(window).ok();
        }
    }

    pub fn force_kill_client(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        self.conn.kill_client(self.clients[key].window).ok();
        self.conn.flush().ok();
    }

    // -------------------------------------------------------------- popups

    pub fn popup_grab_active(&self) -> bool {
        self.popup_grab
    }

    /// Install or remove the root click grab depending on whether a dismissible
    /// popup is currently mapped. The grab is synchronous: every click is
    /// frozen until the handler has replayed it to the application below, so
    /// ordinary clicks still work while a popup is open.
    pub(crate) fn sync_popup_grab(&mut self) {
        let wanted = self.clients.iter().any(|(_, c)| {
            c.dismiss_on_outside_click
                && c.is_mapped
                && self
                    .monitors
                    .get(c.monitor)
                    .is_some_and(|m| c.is_visible_on(m.selected_tags))
        });
        if wanted == self.popup_grab {
            return;
        }
        if wanted {
            self.popup_grab = self
                .conn
                .grab_button(
                    false,
                    self.root,
                    EventMask::BUTTON_PRESS,
                    GrabMode::SYNC,
                    GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    ButtonIndex::ANY,
                    ModMask::ANY,
                )
                .is_ok();
        } else {
            self.conn
                .ungrab_button(ButtonIndex::ANY, self.root, ModMask::ANY)
                .ok();
            self.popup_grab = false;
        }
    }

    /// Whether a click on top-level `window` counts as "inside" a popup.
    pub(crate) fn is_popup_window(&self, window: Window) -> bool {
        if window == x11rb::NONE {
            return false;
        }
        self.client_key(window)
            .is_some_and(|key| self.clients[key].dismiss_on_outside_click)
    }

    /// Close every mapped dismissible popup. Clients that do not speak
    /// `WM_DELETE_WINDOW` are unmapped, never killed: `XKillClient` would take
    /// down the whole connection of a client that may own other windows.
    pub(crate) fn dismiss_popups(&mut self) {
        let windows: Vec<Window> = self
            .clients
            .iter()
            .filter(|(_, c)| c.dismiss_on_outside_click && c.is_mapped)
            .map(|(_, c)| c.window)
            .collect();
        for window in windows {
            if !self.request_close(window) {
                self.conn.unmap_window(window).ok();
                // Reflect the unmap now; waiting for UnmapNotify kept the
                // synchronous root grab installed one event cycle too long.
                if let Some(key) = self.client_key(window) {
                    if let Some(c) = self.clients.get_mut(key) {
                        c.is_mapped = false;
                    }
                }
            }
        }
        self.sync_popup_grab();
        self.conn.flush().ok();
    }

    /// Close the built-in popup process and any dismissible popup window.
    pub(crate) fn close_popups(&mut self) {
        self.stop_popup_child();
        self.dismiss_popups();
    }

    /// Move every window hidden for another workspace back to its real
    /// position. Hidden windows live at a far-negative x; without this a
    /// restarted (or replaced) window manager would adopt them there.
    pub(crate) fn reveal_hidden_windows(&mut self) {
        for (_, client) in self.clients.iter_mut() {
            if client.offscreen {
                let (window, x, y) = (client.window, client.geom.x, client.geom.y);
                self.conn
                    .configure_window(window, &ConfigureWindowAux::new().x(x).y(y))
                    .ok();
                // Keep the compositor in sync when recovering windows parked
                // off-screen by a previous WM instance.
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.move_window(window, x, y);
                }
                client.offscreen = false;
            }
        }
    }

    /// Re-select the workspaces recorded by the previous rwm process.
    pub(crate) fn restore_selected_tags(&mut self, saved: &[u32]) {
        for (mon, &mask) in self.monitors.iter_mut().zip(saved) {
            let mask = mask & TAGMASK;
            if mask != 0 {
                mon.selected_tags = mask;
                mon.switch_tag_settings();
            }
        }
    }

    pub fn quit(&mut self) {
        self.stop_popup_child();
        self.update_focus().ok();
        self.reveal_hidden_windows();
        // Show the final state before dropping the redirect, otherwise the
        // screen would flash with windows still parked off-screen.
        self.present_compositor();
        self.stop_compositor();
        self.conn.flush().ok();
        self.running = false;
    }

    pub fn restart(&mut self) -> Result<()> {
        self.stop_popup_child();
        // Record the visible workspaces and put hidden windows back where they
        // belong, so the new process adopts them in place.
        self.update_focus().ok();
        self.reveal_hidden_windows();
        let exe = std::env::current_exe().unwrap_or_else(|_| "/proc/self/exe".into());
        // After a package upgrade the running process still points at the old,
        // replaced file: /proc/self/exe ends in " (deleted)". Exec the installed
        // path instead so Alt+Shift+R works without a full session restart.
        let exe = strip_deleted_suffix(exe);

        // Drop any pointer/root button grabs owned by this connection before
        // exec. Normally the socket close does this, but doing it explicitly
        // keeps a failed exec from leaving the session with dead mouse input.
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
        self.conn
            .ungrab_button(ButtonIndex::ANY, self.root, ModMask::ANY)
            .ok();
        self.popup_grab = false;
        // The new process must be able to claim the screen itself.
        self.present_compositor();
        self.stop_compositor();
        self.conn.flush().ok();

        let err = std::os::unix::process::CommandExt::exec(&mut Command::new(exe));
        // exec failed: the grabs were already dropped, so restore them or the
        // session is left with dead keyboard/mouse input until next restart.
        self.start_compositor();
        self.grab_keys().ok();
        self.refresh();
        self.draw_all_bars();
        self.present_compositor();
        Err(anyhow!("failed to restart rwm: {err}"))
    }

    pub fn refresh(&mut self) {
        self.update_geometry().ok();
        let count = self.monitors.len();
        for i in 0..count {
            self.arrange(i);
        }
        self.sync_popup_grab();
        self.update_status();
        self.refresh_systray().ok();
        self.conn.flush().ok();
    }

    // ----------------------------------------------------------- status
}
