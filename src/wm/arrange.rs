//! Applying layout geometry, restacking and show/hide parking. Split from `wm.rs`; same `Wm` inherent impl.

use super::*;
use crate::util::{clamp_i16, clamp_u16};

impl Wm {
    /// Update the compositor's cached geometry alongside a WM-owned
    /// `ConfigureWindow`.
    ///
    /// The server's `ConfigureNotify` only reaches the compositor on a later
    /// event-loop iteration, but a frame is presented before then. Without
    /// this the frame shown right after a layout change can still contain the
    /// previous border seam: the surviving window paints only its old extent,
    /// leaving the neighbour's old border line inside the area it now covers.
    /// Keeping the cache in step makes that first frame correct, exactly as
    /// the interactive move/resize paths already do.
    pub(crate) fn sync_compositor_geometry(
        &mut self,
        window: Window,
        old: Rect,
        old_border: u16,
        new: Rect,
        new_border: u16,
    ) {
        let Some(compositor) = self.compositor.as_mut() else {
            return;
        };
        // Resize BEFORE moving: resize_window damages old-union-new at
        // the entry's current (old) position. Moving first would shrink
        // that union to the new neighbourhood and leave the strip the
        // window vacated on its way (e.g. its old right border column
        // after a centred toggle-float shrink) undamaged forever.
        if old.w != new.w || old.h != new.h || old_border != new_border {
            compositor.resize_window(
                &self.conn,
                window,
                clamp_u16(new.w as i64),
                clamp_u16(new.h as i64),
                new_border,
            );
        }
        if old.x != new.x || old.y != new.y {
            compositor.move_window(window, new.x, new.y);
        }
    }

    pub fn arrange(&mut self, mon_idx: usize) {
        if self.monitors.get(mon_idx).is_none() {
            return;
        }
        let border_px = self.config.border_px;
        let ctx = layout::LayoutContext {
            monitor: &self.monitors[mon_idx],
            clients: &self.clients,
            border_px,
        };
        let rects = layout::arrange(&ctx);
        for (key, rect) in rects {
            let Some(client) = self.clients.get(key) else {
                continue;
            };
            let (window, old_geom, old_border) = (client.window, client.geom, client.border_width);
            if old_geom == rect && old_border == border_px {
                continue;
            }
            let size_or_border_changed =
                client_geometry_requires_forget(old_geom, old_border, rect, border_px);
            if size_or_border_changed {
                self.prepare_client_resize(window);
            }
            self.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(rect.x)
                        .y(rect.y)
                        .width(rect.w)
                        .height(rect.h)
                        .border_width(border_px as u32),
                )
                .ok();
            self.sync_compositor_geometry(window, old_geom, old_border, rect, border_px);
            if let Some(client) = self.clients.get_mut(key) {
                client.geom = rect;
                client.border_width = border_px;
            }
        }

        // Fullscreen clients override any layout geometry, covering the bar.
        let fullscreens: Vec<usize> = self.monitors[mon_idx]
            .stack
            .iter()
            .copied()
            .filter(|&k| {
                self.clients
                    .get(k)
                    .is_some_and(|c| c.is_fullscreen && c.monitor == mon_idx)
            })
            .collect();
        let area = self.monitors[mon_idx].full_geometry;
        for key in fullscreens {
            let Some(client) = self.clients.get(key) else {
                continue;
            };
            let (window, old_geom, old_border) = (client.window, client.geom, client.border_width);
            if old_geom == area && old_border == 0 {
                continue;
            }
            if client_geometry_requires_forget(old_geom, old_border, area, 0) {
                self.prepare_client_resize(window);
            }
            self.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(area.x)
                        .y(area.y)
                        .width(area.w)
                        .height(area.h)
                        .border_width(0),
                )
                .ok();
            self.sync_compositor_geometry(window, old_geom, old_border, area, 0);
            if let Some(client) = self.clients.get_mut(key) {
                client.geom = area;
                client.border_width = 0;
            }
        }

        self.show_hide(mon_idx);
        self.restack(mon_idx);
        self.draw_bar(mon_idx);
    }

    /// `restack()`: keep tiled clients below the bar in focus
    /// order, and raise a floating selection above everything else.
    pub(crate) fn restack(&mut self, mon_idx: usize) {
        let Some(mon) = self.monitors.get(mon_idx) else {
            return;
        };
        let layout = mon.layout();
        let selected_tags = mon.selected_tags;
        let bar_window = mon.bar_window;
        let showbar = mon.showbar;
        let has_arrange = layout.has_arrange();
        let focused = self.focused_client().filter(|&key| {
            self.clients
                .get(key)
                .is_some_and(|c| c.monitor == mon_idx && c.is_visible_on(selected_tags))
        });
        let raised = focused
            .filter(|&key| !has_arrange || self.clients.get(key).is_some_and(|c| c.is_floating));
        let tiled: Vec<usize> = if has_arrange {
            mon.stack
                .iter()
                .copied()
                .filter(|&key| {
                    self.clients.get(key).is_some_and(|c| {
                        !c.is_floating && c.is_visible_on(selected_tags) && !c.is_fullscreen
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        let signature = (has_arrange, raised, tiled.clone(), bar_window, showbar);
        if self.monitors[mon_idx].restack_applied.as_ref() == Some(&signature) {
            return;
        }
        if let Some(key) = raised {
            self.conn
                .configure_window(
                    self.clients[key].window,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                )
                .ok();
        }
        if !has_arrange {
            self.monitors[mon_idx].restack_applied = Some(signature);
            return;
        }
        let mut sibling = bar_window;
        for &key in &tiled {
            self.conn
                .configure_window(
                    self.clients[key].window,
                    &ConfigureWindowAux::new()
                        .sibling(sibling)
                        .stack_mode(StackMode::BELOW),
                )
                .ok();
            sibling = self.clients[key].window;
        }
        self.monitors[mon_idx].restack_applied = Some(signature);
    }

    /// Send the synthetic `ConfigureNotify` used to tell a tiled or
    /// border-changed client about the geometry dwm assigned it.
    pub(crate) fn send_configure_notify(&self, key: usize) {
        let Some(client) = self.clients.get(key) else {
            return;
        };
        let event = ConfigureNotifyEvent {
            response_type: 22,
            sequence: 0,
            event: client.window,
            window: client.window,
            above_sibling: 0,
            x: clamp_i16(client.geom.x as i64),
            y: clamp_i16(client.geom.y as i64),
            width: clamp_u16(client.geom.w as i64),
            height: clamp_u16(client.geom.h as i64),
            border_width: client.border_width,
            override_redirect: false,
        };
        self.conn
            .send_event(false, client.window, EventMask::STRUCTURE_NOTIFY, event)
            .ok();
    }

    /// The `showhide()` moves hidden clients off-screen instead of
    /// unmapping them, so tag switches do not generate UnmapNotify events.
    pub(crate) fn show_hide(&mut self, mon_idx: usize) {
        let Some(mon) = self.monitors.get(mon_idx) else {
            return;
        };
        let selected = mon.selected_tags;
        let keys: Vec<usize> = mon.stack.to_vec();
        for &key in &keys {
            let Some(client) = self.clients.get(key) else {
                continue;
            };
            if client.is_visible_on(selected) {
                let (window, was_offscreen, was_mapped) =
                    (client.window, client.offscreen, client.is_mapped);
                if !was_mapped {
                    self.conn.map_window(window).ok();
                    self.clients[key].is_mapped = true;
                }
                if was_offscreen {
                    let geom = self.clients[key].geom;
                    self.conn
                        .configure_window(window, &ConfigureWindowAux::new().x(geom.x).y(geom.y))
                        .ok();
                    // The window is physically moved back from its parked
                    // off-screen position. Keep the compositor's cached
                    // geometry in lockstep so the next frame stops painting
                    // its old position (the classic window-trail artifact).
                    if let Some(compositor) = self.compositor.as_mut() {
                        compositor.move_window(window, geom.x, geom.y);
                    }
                    self.clients[key].offscreen = false;
                }
                if was_offscreen || !was_mapped {
                    self.atoms
                        .delete(&self.conn, window, self.atoms.net_wm_state_hidden)
                        .ok();
                }
            } else if let Some(client) = self.clients.get(key) {
                if !client.offscreen {
                    let (window, geom) = (client.window, client.geom);
                    // Include the border and clamp to >= 1: `-2 * 0 == 0` left
                    // "hidden" zero-width windows visible at the origin.
                    let hide_x = -2 * (geom.w as i32 + 2 * client.border_width as i32).max(1);
                    self.conn
                        .configure_window(window, &ConfigureWindowAux::new().x(hide_x).y(geom.y))
                        .ok();
                    // Parked clients must also be removed from their former
                    // on-screen location in the compositor's scene graph.
                    // Updating only the X window leaves the cached entry at
                    // its old coordinates, so every later composite redraws a
                    // stale copy over the desktop.
                    if let Some(compositor) = self.compositor.as_mut() {
                        compositor.move_window(window, hide_x, geom.y);
                    }
                    self.clients[key].offscreen = true;
                }
            }
        }
        // A popup moved off-screen by a tag change must not keep the root
        // click grab that would otherwise swallow every client ButtonPress.
        self.sync_popup_grab();
    }
}
