//! Layout selection, floating/fullscreen toggles and the scratchpad. Split from `wm.rs`; same `Wm` inherent impl.

#![allow(clippy::cast_possible_truncation)]
use super::*;

impl Wm {
    pub fn set_layout(&mut self, index: usize) {
        let Some(kind) = self.config.layouts.get(index).copied() else {
            return;
        };
        let idx = self.focused_monitor;
        self.monitors[idx].set_layout_kind(kind);
        self.arrange(idx);
    }

    pub fn next_layout(&mut self) {
        let idx = self.focused_monitor;
        let current = self.monitors[idx].layout();
        let next = next_layout_kind(self.config.layouts, current);
        self.monitors[idx].set_layout_kind(next);
        self.arrange(idx);
    }

    /// `Mod+g`: tiling with gaps on and off.
    pub fn toggle_gaps(&mut self) {
        let idx = self.focused_monitor;
        let current = self.monitors[idx].layout();
        let next = toggle_gap_layout(self.config.layouts, current);
        if next != current {
            self.monitors[idx].set_layout_kind(next);
            self.arrange(idx);
        }
    }

    pub fn inc_nmaster(&mut self, delta: i32) {
        let idx = self.focused_monitor;
        let count = self.monitors[idx].master_count as i32 + delta;
        self.monitors[idx].master_count = count.clamp(0, 100) as usize;
        self.arrange(idx);
    }

    pub fn set_mfact(&mut self, delta: f32) {
        let idx = self.focused_monitor;
        let factor = (self.monitors[idx].master_factor + delta).clamp(0.05, 0.95);
        self.monitors[idx].master_factor = factor;
        self.arrange(idx);
    }

    pub fn zoom(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let idx = self.focused_monitor;
        let selected = self.monitors[idx].selected_tags;
        let layout = self.monitors[idx].layout();
        if self.clients[key].is_floating || layout == LayoutKind::Floating {
            return;
        }
        let tiled: Vec<usize> = self.monitors[idx]
            .clients
            .iter()
            .copied()
            .filter(|&k| {
                self.clients
                    .get(k)
                    .is_some_and(|c| !c.is_floating && c.is_visible_on(selected))
            })
            .collect();
        if tiled.first() == Some(&key) && tiled.len() == 1 {
            return;
        }
        // `pop()`: move the focused client to the head of the
        // tiling order, making it the master window.
        let mon = &mut self.monitors[idx];
        mon.clients.retain(|&k| k != key);
        mon.clients.insert(0, key);
        self.arrange(idx);
    }

    /// Show or hide the scratchpad terminal, spawning it on first use.
    /// Visibility is plain tag membership: hidden means `tags == 0`, which
    /// `show_hide` parks off-screen like a window on another tag, and shown
    /// means the focused monitor's current tagset, focused. A scratchpad
    /// living on another monitor moves here, like `tag_mon` moves a client.
    pub fn toggle_scratchpad(&mut self) {
        let mon_idx = self.focused_monitor;
        let Some(key) = self
            .clients
            .iter()
            .find_map(|(k, c)| c.is_scratchpad.then_some(k))
        else {
            self.spawn(self.config.scratchpad_cmd);
            return;
        };
        let sc_mon = self.clients[key].monitor;
        let visible = self.clients[key].is_visible_on(self.monitors[sc_mon].selected_tags);
        if visible {
            self.clients[key].tags = 0;
            self.update_client_desktop(key);
            self.arrange(sc_mon);
            if sc_mon == mon_idx {
                self.focus_visible();
            }
            return;
        }
        if sc_mon != mon_idx {
            self.monitors[sc_mon].detach(key);
            self.clients[key].monitor = mon_idx;
            self.attach_client(key, mon_idx);
            self.arrange(sc_mon);
        }
        self.clients[key].tags = self.monitors[mon_idx].selected_tags;
        self.clients[key].is_floating = true;
        self.update_client_desktop(key);
        self.arrange(mon_idx);
        self.focus(key);
    }

    pub fn toggle_floating(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let Some(client) = self.clients.get(key) else {
            return;
        };
        if client.is_fullscreen {
            return;
        }

        let mon_idx = client.monitor;
        let is_fixed = client.is_fixed;
        let will_float = !client.is_floating || is_fixed;
        let floating_geom = client.floating_geom;
        let old_geom = client.geom;
        let window = client.window;
        let bw = client.border_width;

        if will_float {
            let Some(area) = self.monitors.get(mon_idx).map(|m| m.geometry) else {
                return;
            };
            // Restore the size from before tiling instead of floating the
            // tiled rectangle, then centre that original window.
            let mut geom = floating_geom;
            geom.w = geom.w.max(1);
            geom.h = geom.h.max(1);
            geom.x = (area.x + (area.w as i32 - geom.w as i32) / 2).max(area.x);
            geom.y = (area.y + (area.h as i32 - geom.h as i32) / 2).max(area.y);

            if let Some(client) = self.clients.get_mut(key) {
                client.is_floating = true;
                client.geom = geom;
                client.remember_floating_geom();
            }
            // `arrange` skips floating clients, so push the restored geometry
            // to the X window here.
            self.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(geom.x)
                        .y(geom.y)
                        .width(geom.w)
                        .height(geom.h)
                        .border_width(bw as u32),
                )
                .ok();
            self.sync_compositor_geometry(window, old_geom, bw, geom, bw);
            self.send_configure_notify(key);
        } else if let Some(client) = self.clients.get_mut(key) {
            client.is_floating = false;
        }
        self.arrange(mon_idx);
    }

    /// `setfullscreen()`. Entering fullscreen saves the
    /// floating/border state and resizes and raises the client; leaving it
    /// restores that state and rearranges the monitor.
    pub fn set_fullscreen(&mut self, key: usize, enabled: bool) {
        let Some(client) = self.clients.get(key) else {
            return;
        };
        if client.is_fullscreen == enabled {
            return;
        }
        let (window, mon_idx) = (client.window, client.monitor);
        // Fullscreen covers the whole output, including the bar area.
        let Some(area) = self.monitors.get(mon_idx).map(|m| m.full_geometry) else {
            return;
        };
        let old = (client.geom, client.is_floating, client.border_width);
        if enabled {
            self.write_net_wm_state(window, &[self.atoms.net_wm_state_fullscreen]);
            {
                let client = &mut self.clients[key];
                client.is_fullscreen = true;
                client.restore_geom = Some(old.0);
                client.restore_floating = old.1;
                client.restore_border = old.2;
                client.is_floating = true;
                client.border_width = 0;
            }
            self.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(area.x)
                        .y(area.y)
                        .width(area.w)
                        .height(area.h)
                        .border_width(0)
                        .stack_mode(StackMode::ABOVE),
                )
                .ok();
            self.sync_compositor_geometry(window, old.0, old.2, area, 0);
            if let Some(client) = self.clients.get_mut(key) {
                client.geom = area;
            }
            return;
        }
        self.write_net_wm_state(window, &[]);
        let restore = self.clients[key].restore_geom.take().unwrap_or(old.0);
        let floating = self.clients[key].restore_floating;
        let border = self.clients[key].restore_border;
        {
            let client = &mut self.clients[key];
            client.is_fullscreen = false;
            client.is_floating = floating;
            client.border_width = border;
            client.restore_border = border;
            client.geom = restore;
        }
        self.conn
            .configure_window(
                window,
                &ConfigureWindowAux::new()
                    .x(restore.x)
                    .y(restore.y)
                    .width(restore.w)
                    .height(restore.h)
                    .border_width(border as u32),
            )
            .ok();
        self.sync_compositor_geometry(window, old.0, old.2, restore, border);
        self.arrange(mon_idx);
    }

    pub fn toggle_fullscreen(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let enabled = self.clients[key].is_fullscreen;
        self.set_fullscreen(key, !enabled);
    }

    // -------------------------------------------------------------- layout
}
