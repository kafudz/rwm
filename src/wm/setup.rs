//! Bar-window creation, key/button grabs and the startup scan. Split from `wm.rs`; same `Wm` inherent impl.

#![allow(clippy::cast_possible_truncation)]
use super::*;

impl Wm {
    pub(crate) fn create_bar_windows(&mut self) -> Result<()> {
        let showbar = self.config.show_bar;
        let bar_height = self.bar.height;
        for mon in &mut self.monitors {
            mon.showbar = showbar;
            mon.sync_geometry(bar_height, self.config.top_bar);
        }
        self.place_bar_windows()
    }

    /// Create/configure and map/unmap bar windows from each monitor's current
    /// `showbar` state. Geometry is derived from `full_geometry`, so repeated
    /// calls are idempotent.
    pub(crate) fn place_bar_windows(&mut self) -> Result<()> {
        let bar_height = self.bar.height;
        for mon in &mut self.monitors {
            let (x, y, width) = (mon.full_geometry.x, mon.bar_y, mon.bar_width);
            let geometry = Rect::new(x, y, width, bar_height);
            if mon.bar_applied == Some((geometry, mon.showbar)) {
                continue;
            }
            if !mon.bar_created {
                self.bar.create_window(crate::bar::BarWindowSpec {
                    conn: &self.conn,
                    window: mon.bar_window,
                    root: self.root,
                    width,
                    x,
                    y,
                    bg: self.config.colors.norm_bg,
                    opacity: self.config.bar_opacity,
                })?;
                mon.bar_created = true;
            } else {
                self.conn.configure_window(
                    mon.bar_window,
                    &ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(width)
                        .height(bar_height),
                )?;
            }
            if mon.showbar {
                self.conn.map_window(mon.bar_window)?;
            } else {
                self.conn.unmap_window(mon.bar_window)?;
            }
            mon.bar_applied = Some((geometry, mon.showbar));
        }
        Ok(())
    }

    pub(crate) fn grab_keys(&mut self) -> Result<()> {
        // Clear previous grabs so MappingNotify can safely re-grab. Button
        // grabs matter too: a stale root ANY/ANY grab can preempt every
        // client's click-to-focus grab after an exec-style restart.
        self.conn.ungrab_key(0u8, self.root, ModMask::ANY)?;
        self.conn
            .ungrab_button(ButtonIndex::ANY, self.root, ModMask::ANY)?;

        let locks = [0u16, LOCK, MOD2, LOCK | MOD2];
        let mut grabs = Vec::new();
        for binding in self.config.keys {
            for keycode in self.keymap.codes_for(binding.key) {
                for &lock in &locks {
                    let cookie = self.conn.grab_key(
                        true,
                        self.root,
                        ModMask::from(binding.mods | lock),
                        keycode,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )?;
                    grabs.push((binding, lock, cookie));
                }
            }
        }
        for (binding, lock, cookie) in grabs {
            // Another program already owns the shortcut: say so, once per
            // binding, instead of leaving a key that silently does nothing.
            if cookie.check().is_err() && lock == 0 {
                tracing::warn!(
                    mods = binding.mods,
                    keysym = format_args!("{:#x}", binding.key),
                    action = ?binding.action,
                    "key shortcut is already grabbed by another program"
                );
            }
        }
        self.conn.flush()?;
        Ok(())
    }

    pub fn grab_buttons(&self, key: usize, focused: bool) -> Result<()> {
        let Some(client) = self.clients.get(key) else {
            return Ok(());
        };
        let locks = [0u16, LOCK, MOD2, LOCK | MOD2];
        self.conn
            .ungrab_button(ButtonIndex::ANY, client.window, ModMask::ANY)?;
        if !focused {
            // Click-to-focus: freeze the pointer
            // on any click in an unfocused client; the button handler focuses
            // it and replays the click to the application.
            self.conn.grab_button(
                false,
                client.window,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
                GrabMode::SYNC,
                GrabMode::SYNC,
                x11rb::NONE,
                x11rb::NONE,
                ButtonIndex::ANY,
                ModMask::ANY,
            )?;
        }
        for binding in self.config.buttons {
            if binding.click != crate::keys::Click::ClientWin {
                continue;
            }
            for &lock in &locks {
                self.conn.grab_button(
                    false,
                    client.window,
                    EventMask::NO_EVENT,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    self.root,
                    x11rb::NONE,
                    binding.button.into(),
                    ModMask::from(binding.mods | lock),
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn scan(&mut self) -> Result<()> {
        let children = self.conn.query_tree(self.root)?.reply()?.children;
        let mut candidates = Vec::new();
        for window in children {
            let attrs = self
                .conn
                .get_window_attributes(window)
                .ok()
                .and_then(|c| c.reply().ok());
            if let Some(attrs) = attrs {
                if !attrs.override_redirect
                    && attrs.map_state == MapState::VIEWABLE
                    && !self.monitors.iter().any(|m| m.bar_window == window)
                {
                    candidates.push(window);
                }
            }
        }
        for window in candidates {
            if let Err(error) = self.manage(window) {
                tracing::debug!(window, %error, "scan could not manage window");
            }
        }
        Ok(())
    }

    /// WM selection handshake: claiming SUBSTRUCTURE_REDIRECT fails if
    /// another WM already owns it.
    pub(super) fn claim_root(conn: &RustConnection, root: Window) -> Result<()> {
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::SUBSTRUCTURE_REDIRECT
                    | EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::BUTTON_PRESS
                    | EventMask::ENTER_WINDOW
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::PROPERTY_CHANGE,
            ),
        )?
        .check()
        .map_err(|_| anyhow!("another window manager is already running"))?;
        Ok(())
    }

    /// The 1x1 override-redirect window that carries
    /// `_NET_SUPPORTING_WM_CHECK`, so other clients can tell a WM is live.
    pub(super) fn create_wm_check_window(conn: &RustConnection, root: Window) -> Result<Window> {
        let wm_check = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            wm_check,
            root,
            0,
            0,
            1,
            1,
            0,
            x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &x11rb::protocol::xproto::CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(EventMask::STRUCTURE_NOTIFY),
        )?;
        Ok(wm_check)
    }

    /// Publish the root-window EWMH properties (`_NET_SUPPORTED`, desktop
    /// count/names, the supporting-wm-check pair).
    pub(super) fn publish_root_properties(
        conn: &RustConnection,
        root: Window,
        atoms: &Atoms,
        config: &Config,
        wm_check: Window,
    ) -> Result<()> {
        // Same order and membership as the `netatom[NetLast]` array.
        let supported = [
            atoms.net_supported,
            atoms.net_wm_name,
            atoms.net_wm_state,
            atoms.net_supporting_wm_check,
            atoms.net_system_tray_s0,
            atoms.net_system_tray_opcode,
            atoms.net_system_tray_orientation,
            atoms.net_wm_state_fullscreen,
            atoms.net_active_window,
            atoms.net_wm_window_type,
            atoms.net_wm_window_type_dialog,
            atoms.net_client_list,
        ];
        atoms.set_atom(conn, root, atoms.net_supported, &supported)?;
        atoms.set_u32(
            conn,
            root,
            atoms.net_number_of_desktops,
            &[config.tags.len() as u32],
        )?;
        atoms.set_u32(conn, root, atoms.net_current_desktop, &[0])?;

        let mut names = Vec::new();
        for tag in config.tags {
            names.extend_from_slice(tag.as_bytes());
            names.push(0);
        }
        atoms.set_text(
            conn,
            root,
            atoms.net_desktop_names,
            atoms.utf8_string,
            &names,
        )?;

        for win in [root, wm_check] {
            atoms.set_window(conn, win, atoms.net_supporting_wm_check, &[wm_check])?;
        }
        atoms.set_utf8(conn, wm_check, atoms.net_wm_name, "rwm")?;
        Ok(())
    }

    pub(super) fn load_keymap(conn: &RustConnection) -> Result<KeyMap> {
        let reply = conn
            .get_keyboard_mapping(
                conn.setup().min_keycode,
                conn.setup().max_keycode - conn.setup().min_keycode + 1,
            )?
            .reply()?;
        Ok(KeyMap::new(
            conn.setup().min_keycode,
            reply.keysyms_per_keycode,
            reply.keysyms.clone(),
        ))
    }

    /// Probe RandR once at startup. It is optional: a missing or broken
    /// extension must never keep the WM from starting.
    pub(super) fn query_randr(conn: &RustConnection) -> bool {
        conn.query_extension(b"RANDR")
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| reply.present)
    }

    pub(super) fn initial_monitor(
        config: &Config,
        screen_rect: Rect,
        bar_window: Window,
    ) -> Monitor {
        let mut monitor = Monitor::new(0, screen_rect, bar_window);
        monitor.master_count = config.master_count;
        monitor.master_factor = config.master_factor;
        monitor.showbar = config.show_bar;
        monitor.init_per_tag();
        monitor
    }

    /// Post-construction startup, in order: status ticker thread, bar
    /// windows, key grabs, RandR subscription, geometry restore, systray,
    /// then scan/manage the windows that already exist.
    pub(super) fn finish_startup(&mut self, root: Window, config: &'static Config) -> Result<()> {
        let _clock_ticker = crate::clock::spawn_ticker(
            root,
            self.atoms.clock_tick,
            self.atoms.network_status,
            self.atoms.system_status,
            self.atoms.utf8_string,
        )?;

        self.create_bar_windows()?;
        self.grab_keys()?;
        if self.randr {
            crate::util::discard_logged(
                self.conn.randr_select_input(
                    root,
                    RandrNotifyMask::SCREEN_CHANGE
                        | RandrNotifyMask::CRTC_CHANGE
                        | RandrNotifyMask::OUTPUT_CHANGE,
                ),
                "select RandR input",
            );
        }
        // Read what the previous process recorded before `update_geometry`
        // overwrites it with the defaults.
        let saved_tags = self
            .atoms
            .get_u32(&self.conn, self.root, self.atoms.dwm_selected_tags);
        self.update_geometry()?;
        self.systray = Systray::start(&self.conn, &self.atoms, self.root, config)?;
        self.restore_selected_tags(&saved_tags);
        self.restoring = true;
        self.scan()?;
        self.restoring = false;
        self.update_client_list()?;
        self.update_focus()?;
        self.update_status();
        self.conn.flush()?;

        self.start_compositor();
        if self.compositor.is_some() {
            // The bar was painted before redirection. Repaint it into the
            // redirected storage and show the first complete frame.
            self.draw_all_bars();
            self.present_compositor();
            self.conn.flush()?;
        }
        Ok(())
    }

    // ----------------------------------------------------------- event loop
}
