//! Manage/unmanage, window hints and client EWMH state. Split from `wm.rs`; same `Wm` inherent impl.

use super::*;

impl Wm {
    pub fn client_key(&self, window: Window) -> Option<usize> {
        self.client_index
            .get(&window)
            .copied()
            .filter(|&key| self.clients.contains(key))
    }

    pub fn focused_client(&self) -> Option<usize> {
        self.focused.filter(|&k| self.clients.contains(k))
    }

    /// Add a client at the end of the tiling order, so windows appear in the
    /// order they were opened: the clockwise layout puts the first one on
    /// the left, the second to its right, and so on. It still goes on top of the
    /// focus stack.
    pub(crate) fn attach_client(&mut self, key: usize, mon_idx: usize) {
        let Some(mon) = self.monitors.get_mut(mon_idx) else {
            return;
        };
        mon.detach(key);
        mon.clients.push(key);
        mon.stack.insert(0, key);
    }

    /// Reject windows the WM must never manage (override-redirect, input-only,
    /// duplicates, its own check/bar/tray windows) and read the geometry of
    /// the rest.
    fn check_manageable(&self, window: Window) -> Result<Rect> {
        let attrs = self.conn.get_window_attributes(window)?.reply()?;
        if attrs.override_redirect
            || attrs.class == x11rb::protocol::xproto::WindowClass::INPUT_ONLY
            || self.client_key(window).is_some()
            || window == self.wm_check
            || self.monitors.iter().any(|m| m.bar_window == window)
            || self.systray.as_ref().is_some_and(|s| s.window == window)
            || self.systray.as_ref().is_some_and(|s| s.is_icon(window))
        {
            return Err(anyhow!("window is not manageable"));
        }
        let geom = self.conn.get_geometry(window)?.reply()?;
        Ok(Rect::new(
            geom.x as i32,
            geom.y as i32,
            geom.width as u32,
            geom.height as u32,
        ))
    }

    /// Choose the monitor and tags for a new client: transient windows
    /// inherit from their parent; after a restart the recorded
    /// `_NET_WM_DESKTOP` wins over rules; otherwise rules, then the
    /// monitor's current selection. Also returns the transient-for window.
    fn placement_for(
        &self,
        window: Window,
        rect: &Rect,
        result: &rules::RuleResult,
    ) -> (usize, u32, Option<Window>) {
        // Transient windows inherit the tag and monitor of their parent.
        let trans = self
            .atoms
            .get_first_u32(&self.conn, window, self.atoms.wm_transient_for);
        if let Some(parent) = trans.and_then(|w| self.client_key(w)) {
            let parent = &self.clients[parent];
            return (parent.monitor, parent.tags, trans);
        }
        let last = self.monitors.len().saturating_sub(1);
        let default_monitor = if self.restoring {
            let (cx, cy) = (rect.x + rect.w as i32 / 2, rect.y + rect.h as i32 / 2);
            self.monitors
                .iter()
                .position(|m| m.full_geometry.contains(cx, cy))
                .unwrap_or(self.focused_monitor)
        } else {
            self.focused_monitor
        };
        let mon_idx = result.monitor.unwrap_or(default_monitor).min(last);
        let rule_tags = result.tags & TAGMASK;
        // After a restart the workspace dwm recorded in `_NET_WM_DESKTOP`
        // wins over the rules, so a window moved by hand stays where it is.
        let saved_tags = if self.restoring {
            self.atoms
                .get_first_u32(&self.conn, window, self.atoms.net_wm_desktop)
                .filter(|&d| (d as usize) < NUM_TAGS)
                .map(|d| 1u32 << d)
        } else {
            None
        };
        let tags = match saved_tags {
            Some(saved) => saved,
            None if rule_tags != 0 => rule_tags,
            None => self.monitors.get(mon_idx).map_or(1, |m| m.selected_tags),
        };
        (mon_idx, tags, trans)
    }

    fn window_type_flags(&self, window: Window) -> (bool, bool) {
        let window_types = self
            .atoms
            .get_u32(&self.conn, window, self.atoms.net_wm_window_type);
        (
            window_types.contains(&self.atoms.net_wm_window_type_dock),
            window_types.contains(&self.atoms.net_wm_window_type_dialog),
        )
    }

    /// Pull a window that hangs off the monitor's right/bottom edge (or was
    /// left hidden off-screen by a crashed predecessor) back into view.
    /// All edge math is i64 (via `Rect::right/bottom`) so extreme origins
    /// and sizes on ultrawide/8K roots cannot wrap.
    fn clamp_rect_to_monitor(&self, mon_idx: usize, rect: &mut Rect) {
        if mon_idx >= self.monitors.len() {
            return;
        }
        let area = self.monitors[mon_idx].geometry;
        if rect.right() > area.right() {
            rect.x = crate::util::sat_i32(area.right() - rect.w as i64).max(area.x);
        }
        if rect.bottom() > area.bottom() {
            rect.y = crate::util::sat_i32(area.bottom() - rect.h as i64).max(area.y);
        }
        // A window left hidden off-screen by a crashed dwm would stay
        // unreachable; pull it back to the monitor's left edge.
        if self.restoring && rect.right() <= area.x as i64 {
            rect.x = area.x;
        }
    }

    fn read_client_title(&self, window: Window) -> String {
        let title = self
            .atoms
            .get_text(&self.conn, window, self.atoms.net_wm_name);
        if title.is_empty() {
            self.atoms.get_text(&self.conn, window, self.atoms.wm_name)
        } else {
            title
        }
    }

    /// The first window titled `SCRATCHPAD_TITLE` becomes the scratchpad:
    /// always floating, visible on the current tagset when freshly spawned
    /// and hidden after a restart until toggled. There is only one; a
    /// second window with that title stays a normal client.
    fn claim_scratchpad(&mut self, key: usize, mon_idx: usize, title_is_scratchpad: bool) {
        if title_is_scratchpad && !self.clients.iter().any(|(_, c)| c.is_scratchpad) {
            let client = &mut self.clients[key];
            client.is_scratchpad = true;
            client.is_floating = true;
            client.tags = if self.restoring {
                0
            } else {
                self.monitors.get(mon_idx).map_or(1, |m| m.selected_tags)
            };
        }
    }

    /// Select the events a managed client reports, set its border width and
    /// colour, and grab its buttons.
    fn select_events_and_border(&mut self, window: Window, key: usize) {
        // The client is tracked from this point on. Later X requests report
        // errors instead of returning early, because a half-managed entry in
        // the slab (and its reverse index) would otherwise leak forever.
        if let Err(err) = self.conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::ENTER_WINDOW
                    | EventMask::FOCUS_CHANGE
                    | EventMask::PROPERTY_CHANGE
                    | EventMask::STRUCTURE_NOTIFY,
            ),
        ) {
            tracing::warn!("failed to select events on {window:#x}: {err}");
        }

        self.clients[key].border_width = self.config.border_px;

        // `Wm::new()` manages existing windows before starting the compositor.
        // Use the configuration rather than `compositor.is_active()` here so
        // newly managed startup/restored clients get Forget gravity before the
        // border-width request can trigger a backing-pixmap resize.
        if self.config.compositor {
            if let Err(err) = crate::compositor::forget_contents_on_resize(&self.conn, window) {
                tracing::debug!(
                    window = window,
                    error = %err,
                    "could not set Forget bit gravity while managing client"
                );
            }
            // Give every managed window a black background. The protocol
            // cannot report whether a window already has one (the
            // GetWindowAttributes reply carries the backing-store pixel,
            // not the background), so this cannot be conditional. Without
            // a background, the areas a resize exposes keep whatever
            // texels the reallocating pixmap reuses — including the old
            // border — while the compositor samples the pixmap before the
            // client repaints, which showed as border-colour lines
            // trailing inside the window during fast resizes. Clients
            // repaint exposed areas on Expose (the resize settle repaints
            // ask for exactly that), so the fill only covers the brief
            // pre-repaint window; a client that sets its own background
            // after being mapped overrides this again.
            if let Err(err) = self.conn.change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().background_pixel(0),
            ) {
                tracing::debug!(
                    window = window,
                    error = %err,
                    "could not set background pixel while managing client"
                );
            }
        }

        if let Err(err) = self.conn.configure_window(
            window,
            &ConfigureWindowAux::new().border_width(self.config.border_px as u32),
        ) {
            tracing::warn!("failed to set border width on {window:#x}: {err}");
        }
        if let Err(err) = self.conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new()
                .border_pixel(opaque_border(self.config.colors.norm_border)),
        ) {
            tracing::warn!("failed to set border colour on {window:#x}: {err}");
        }
        if let Err(err) = self.grab_buttons(key, false) {
            tracing::warn!("failed to grab buttons on {window:#x}: {err}");
        }
    }

    /// Centre a freshly spawned floating window on its monitor. Restored
    /// windows keep the geometry they were parked with. Runs before the
    /// first map, and the compositor is told about the move so its cached
    /// entry (created by sync_tree) matches the server geometry and the
    /// first frame damages the centred rect, not the spawn corner.
    fn center_new_floating(&mut self, window: Window, key: usize, mon_idx: usize) {
        if mon_idx >= self.monitors.len() {
            return;
        }
        let area = self.monitors[mon_idx].geometry;
        let (x, y) = {
            let client = &self.clients[key];
            if !client.is_floating || client.is_fullscreen || self.restoring {
                return;
            }
            Rect::centered_origin(area, client.geom.w, client.geom.h)
        };
        self.clients[key].geom.x = x;
        self.clients[key].geom.y = y;
        self.clients[key].remember_floating_geom();
        self.conn
            .configure_window(window, &ConfigureWindowAux::new().x(x).y(y))
            .ok();
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.move_window(window, x, y);
        }
    }

    fn map_client(&mut self, window: Window, key: usize) {
        // Tiling will overwrite `geom`; keep the mapped size for floating mode.
        self.clients[key].remember_floating_geom();
        match self.conn.map_window(window) {
            Ok(_) => self.clients[key].is_mapped = true,
            Err(err) => tracing::warn!("failed to map {window:#x}: {err}"),
        }
        self.atoms
            .set_u32_as(
                &self.conn,
                window,
                self.atoms.wm_state,
                self.atoms.wm_state,
                &[1, 0],
            )
            .ok();
    }

    pub fn manage(&mut self, window: Window) -> Result<usize> {
        let mut rect = self.check_manageable(window)?;

        let (instance, class) = self.atoms.get_wm_class(&self.conn, window);
        let result = rules::apply(self.config.rules, &self.atoms, &self.conn, window);

        let (mon_idx, tags, trans) = self.placement_for(window, &rect, &result);
        let (is_dock, is_dialog) = self.window_type_flags(window);
        self.clamp_rect_to_monitor(mon_idx, &mut rect);

        let key = self
            .clients
            .insert(Client::new(window, mon_idx, tags, rect));
        self.client_index.insert(window, key);

        let title = self.read_client_title(window);
        let client = &mut self.clients[key];
        client.class = class.to_owned();
        client.is_floating = result.floating || trans.is_some() || is_dock || is_dialog;
        client.dismiss_on_outside_click = self
            .config
            .dismiss_classes
            .iter()
            .any(|name| *name == class || *name == instance);
        client.never_focus = is_dock;
        client.hints = read_size_hints(&self.atoms, &self.conn, window);
        client.is_fixed = client.hints.is_fixed();
        client.title = title;
        client.is_floating |= client.is_fixed;
        let title_is_scratchpad = self.clients[key].title == crate::config::SCRATCHPAD_TITLE;
        self.claim_scratchpad(key, mon_idx, title_is_scratchpad);

        self.select_events_and_border(window, key);

        if mon_idx < self.monitors.len() {
            self.attach_client(key, mon_idx);
        }
        self.update_window_type(key);
        self.update_wm_hints(key);
        // `update_wm_hints` derives never_focus purely from WM_HINTS; a dock
        // that advertises input=True must still never take keyboard focus.
        if is_dock {
            if let Some(c) = self.clients.get_mut(key) {
                c.never_focus = true;
            }
        }
        self.update_client_desktop(key);

        self.center_new_floating(window, key, mon_idx);

        self.map_client(window, key);

        self.arrange(mon_idx);
        self.focus(key);
        self.sync_popup_grab();
        crate::util::discard_logged(self.update_client_list(), "_NET_CLIENT_LIST update");
        Ok(key)
    }

    pub fn unmanage(&mut self, window: Window) {
        let Some(key) = self.client_key(window) else {
            return;
        };
        // Must be computed before the slab entry goes away, otherwise focus
        // stays on a dead window after every close.
        let was_focused = self.focused == Some(key);
        self.client_index.remove(&window);
        let client = self.clients.remove(key);
        let mon_idx = client.monitor;
        if let Some(mon) = self.monitors.get_mut(mon_idx) {
            mon.detach(key);
        }
        if was_focused {
            self.focused = None;
        }
        self.arrange(mon_idx);
        if was_focused {
            self.focus_visible();
        }
        self.sync_popup_grab();
        crate::util::discard_logged(self.update_client_list(), "_NET_CLIENT_LIST update");
        crate::util::discard_logged(self.update_focus(), "_NET_ACTIVE_WINDOW update");
    }

    /// Replace a client's `_NET_WM_STATE` with the given ATOM list, using the
    /// correct property type. Keep this list to one state at a time
    /// (`_NET_WM_STATE_FULLSCREEN` or `_NET_WM_STATE_DEMANDS_ATTENTION`).
    pub(crate) fn write_net_wm_state(&self, window: Window, states: &[u32]) {
        if states.is_empty() {
            self.atoms
                .delete(&self.conn, window, self.atoms.net_wm_state)
                .ok();
        } else {
            self.atoms
                .set_atom(&self.conn, window, self.atoms.net_wm_state, states)
                .ok();
        }
    }

    /// `updatewindowtype()`: fullscreen and dialog hints are
    /// applied when a client is managed or changes `_NET_WM_WINDOW_TYPE`.
    pub(crate) fn update_window_type(&mut self, key: usize) {
        let Some(client) = self.clients.get(key) else {
            return;
        };
        let (window, fullscreen) = (client.window, client.is_fullscreen);
        let is_fullscreen_hint = self
            .atoms
            .get_u32(&self.conn, window, self.atoms.net_wm_state)
            .contains(&self.atoms.net_wm_state_fullscreen);
        if is_fullscreen_hint && !fullscreen {
            self.set_fullscreen(key, true);
        }
        let is_dialog = self
            .atoms
            .get_u32(&self.conn, window, self.atoms.net_wm_window_type)
            .contains(&self.atoms.net_wm_window_type_dialog);
        if is_dialog {
            if let Some(client) = self.clients.get_mut(key) {
                client.is_floating = true;
            }
        }
    }

    /// `updatewmhints()`: urgency and keyboard-input hints.
    pub(crate) fn update_wm_hints(&mut self, key: usize) {
        let Some(client) = self.clients.get(key) else {
            return;
        };
        let window = client.window;
        let is_focused = self.focused_client() == Some(key);
        let mut values = self.atoms.get_u32(&self.conn, window, self.atoms.wm_hints);
        if values.is_empty() {
            return;
        }
        const INPUT_HINT: u32 = 1 << 0;
        const URGENCY_HINT: u32 = 1 << 8;
        let flags = values[0];
        let urgent = flags & URGENCY_HINT != 0;
        let mut clear_focused_urgency = false;
        if is_focused && urgent {
            // Clears the hint in the property but leaves the
            // in-memory urgency bit alone for the selected client.
            values[0] &= !URGENCY_HINT;
            clear_focused_urgency = true;
        }
        let never_focus = flags & INPUT_HINT != 0 && values.get(1).copied().unwrap_or(0) == 0;
        if let Some(client) = self.clients.get_mut(key) {
            client.never_focus = never_focus;
            if !is_focused {
                client.is_urgent = urgent;
            }
        }
        if clear_focused_urgency {
            self.atoms
                .set_u32_as(
                    &self.conn,
                    window,
                    self.atoms.wm_hints,
                    self.atoms.wm_hints,
                    &values,
                )
                .ok();
        }
    }

    /// `seturgent()`: urgency lives in `WM_HINTS`, not in
    /// `_NET_WM_STATE`. The latter is reserved for the fullscreen property this
    /// fork replaces wholesale.
    pub fn set_urgent(&mut self, key: usize, urgent: bool) {
        let Some(client) = self.clients.get_mut(key) else {
            return;
        };
        if client.is_urgent == urgent {
            return;
        }
        client.is_urgent = urgent;
        let (window, mon) = (client.window, client.monitor);
        const URGENCY_HINT: u32 = 1 << 8;
        let mut values = self.atoms.get_u32(&self.conn, window, self.atoms.wm_hints);
        if values.is_empty() {
            values.resize(9, 0);
        }
        if urgent {
            values[0] |= URGENCY_HINT;
        } else {
            values[0] &= !URGENCY_HINT;
        }
        self.atoms
            .set_u32_as(
                &self.conn,
                window,
                self.atoms.wm_hints,
                self.atoms.wm_hints,
                &values,
            )
            .ok();
        self.draw_bar(mon);
    }

    // --------------------------------------------------------------- focus
}
