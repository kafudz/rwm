//! Focus, directional focus, workspace cycling and tag operations. Split from `wm.rs`; same `Wm` inherent impl.

#![allow(clippy::cast_possible_truncation)]
use super::*;

impl Wm {
    /// `focus()`. A hidden client falls back to the first
    /// visible one on its monitor; `never_focus` clients are still selected,
    /// raised and recorded in `_NET_ACTIVE_WINDOW`, but never take X input.
    pub fn focus(&mut self, key: usize) {
        let mut key = key;
        let Some(mon_idx) = self.clients.get(key).map(|c| c.monitor) else {
            return;
        };
        let selected = self.monitors.get(mon_idx).map_or(0, |m| m.selected_tags);
        if !self
            .clients
            .get(key)
            .is_some_and(|c| c.is_visible_on(selected))
        {
            let Some(visible) = self.monitors.get(mon_idx).and_then(|m| {
                m.stack.iter().copied().find(|&k| {
                    self.clients
                        .get(k)
                        .is_some_and(|c| c.is_visible_on(selected))
                })
            }) else {
                return;
            };
            key = visible;
        }

        // The previous focus is explicit, not inferred from the stack. During
        // `scan()` and tag switches the stack has already changed before this
        // call; deriving it from the stack left visible clients without their
        // click-to-focus grab.
        let previous_key = self
            .focused
            .filter(|&k| k != key && self.clients.contains(k));
        let previous = previous_key.and_then(|k| self.clients.get(k).map(|c| c.window));
        let (window, never_focus, was_urgent) = match self.clients.get(key) {
            Some(c) => (c.window, c.never_focus, c.is_urgent),
            None => return,
        };

        if let Some(old_win) = previous {
            self.conn
                .change_window_attributes(
                    old_win,
                    &ChangeWindowAttributesAux::new()
                        .border_pixel(opaque_border(self.config.colors.norm_border)),
                )
                .ok();
            // A border colour change sends no Damage event.
            if let Some(compositor) = self.compositor.as_mut() {
                compositor.mark_window_dirty(old_win);
            }
        }
        if let Some(pk) = previous_key {
            // `unfocus()`: the old client goes back to click-to-focus.
            self.grab_buttons(pk, false).ok();
        }

        self.focused_monitor = mon_idx;
        if let Some(mon) = self.monitors.get_mut(mon_idx) {
            mon.raise(key);
        }
        if !never_focus {
            self.conn
                .set_input_focus(InputFocus::POINTER_ROOT, window, x11rb::CURRENT_TIME)
                .ok();
        }
        self.conn
            .change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new()
                    .border_pixel(opaque_border(self.config.colors.sel_border)),
            )
            .ok();
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.mark_window_dirty(window);
        }
        self.conn
            .configure_window(
                window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )
            .ok();
        self.grab_buttons(key, true).ok();
        self.focused = Some(key);

        // Only clients that list WM_TAKE_FOCUS may be sent it (ICCCM, and
        // dwm's `sendevent`). xterm treats any other WM_PROTOCOLS message as a
        // close request and exits as soon as it is focused.
        if self
            .atoms
            .get_u32(&self.conn, window, self.atoms.wm_protocols)
            .contains(&self.atoms.wm_take_focus)
        {
            let event = crate::systray::client_message_bytes(
                window,
                self.atoms.wm_protocols,
                [self.atoms.wm_take_focus, x11rb::CURRENT_TIME, 0, 0, 0],
            );
            self.conn
                .send_event(false, window, EventMask::NO_EVENT, event)
                .ok();
        }

        if was_urgent {
            self.set_urgent(key, false);
        }
        crate::util::discard_logged(self.update_focus(), "_NET_ACTIVE_WINDOW update");
        crate::util::discard_logged(self.update_client_list(), "_NET_CLIENT_LIST update");
        self.draw_all_bars();
    }

    /// `focusstack()`: walk `m->clients` (tiling order), not the
    /// focus stack, and skip hidden clients.
    /// Focus the nearest visible window in a cardinal direction from the
    /// currently focused one, by window centre (`Alt`+arrows). No-op at
    /// the edge or without a focused window.
    pub fn focus_direction(&mut self, dir: Direction) {
        let Some(cur_key) = self.focused_client() else {
            return;
        };
        let Some(cur) = self.clients.get(cur_key) else {
            return;
        };
        let mon_idx = cur.monitor;
        let Some(mon) = self.monitors.get(mon_idx) else {
            return;
        };
        let selected = mon.selected_tags;
        let cur_centre = doubled_centre(cur);
        let mut best: Option<(i64, usize)> = None;
        for &key in &mon.clients {
            if key == cur_key {
                continue;
            }
            let Some(cand) = self.clients.get(key) else {
                continue;
            };
            if !cand.is_visible_on(selected) {
                continue;
            }
            let Some(score) = directional_score(cur_centre, doubled_centre(cand), dir) else {
                continue;
            };
            if best.is_none_or(|(best_score, _)| score < best_score) {
                best = Some((score, key));
            }
        }
        if let Some((_, key)) = best {
            self.focus(key);
        }
    }

    /// View the next/previous workspace cyclically (`Alt+Tab` /
    /// `Alt+Shift+Tab`). Empty workspaces are included, so every press
    /// advances by exactly one tag.
    pub fn cycle_workspace(&mut self, dir: i32) {
        let idx = self.focused_monitor;
        let Some(mon) = self.monitors.get(idx) else {
            return;
        };
        let count = NUM_TAGS as i32;
        if count <= 1 || dir == 0 {
            return;
        }
        if mon.selected_tags == 0 {
            self.view(1);
            return;
        }
        let cur = mon.selected_tags.trailing_zeros() as i32;
        let next = (cur + dir.signum()).rem_euclid(count);
        self.view(1u32 << next as u32);
    }

    pub fn focus_stack(&mut self, dir: i32) {
        let idx = self.focused_monitor;
        let Some(mon) = self.monitors.get(idx) else {
            return;
        };
        let selected = mon.selected_tags;
        if self
            .focused_client()
            .is_some_and(|k| self.clients.get(k).is_some_and(|c| c.is_fullscreen))
            && self.config.lock_fullscreen
        {
            return;
        }
        let order = mon.clients.clone();
        if order.is_empty() {
            return;
        }
        let pos = self
            .focused_client()
            .and_then(|k| order.iter().position(|&s| s == k))
            .unwrap_or(0);
        let visible = |k: usize| {
            self.clients
                .get(k)
                .is_some_and(|c| c.is_visible_on(selected))
        };
        let mut target = None;
        if dir > 0 {
            target = order.iter().skip(pos + 1).copied().find(|&k| visible(k));
            if target.is_none() {
                target = order.iter().copied().find(|&k| visible(k));
            }
        } else {
            // Last visible client before the selection; if none, the last
            // visible client at or after it (wrapping around).
            for &k in order.iter().take(pos) {
                if visible(k) {
                    target = Some(k);
                }
            }
            if target.is_none() {
                for &k in order.iter().skip(pos) {
                    if visible(k) {
                        target = Some(k);
                    }
                }
            }
        }
        if let Some(k) = target {
            self.focus(k);
        }
    }

    pub fn focus_visible(&mut self) {
        let idx = self.focused_monitor;
        let Some(mon) = self.monitors.get(idx) else {
            return;
        };
        let selected = mon.selected_tags;
        let next = mon.stack.iter().copied().find(|&k| {
            self.clients
                .get(k)
                .is_some_and(|c| c.is_visible_on(selected))
        });
        if let Some(k) = next {
            self.focus(k);
        } else {
            // `focus(NULL)` deletes the active-window property and
            // restores the click grab on the client that just lost focus.
            if let Some(k) = self.focused.take().filter(|&k| self.clients.contains(k)) {
                let window = self.clients.get(k).map(|c| c.window);
                if let Some(window) = window {
                    self.conn
                        .change_window_attributes(
                            window,
                            &ChangeWindowAttributesAux::new()
                                .border_pixel(opaque_border(self.config.colors.norm_border)),
                        )
                        .ok();
                    if let Some(compositor) = self.compositor.as_mut() {
                        compositor.mark_window_dirty(window);
                    }
                }
                self.grab_buttons(k, false).ok();
            }
            self.conn
                .set_input_focus(InputFocus::POINTER_ROOT, self.root, x11rb::CURRENT_TIME)
                .ok();
            self.atoms
                .delete(&self.conn, self.root, self.atoms.net_active_window)
                .ok();
            crate::util::discard_logged(self.update_focus(), "_NET_ACTIVE_WINDOW update");
            self.draw_all_bars();
        }
    }

    pub fn focus_mon(&mut self, dir: i32) {
        if self.monitors.len() < 2 {
            return;
        }
        let n = self.monitors.len() as i32;
        self.focused_monitor = (self.focused_monitor as i32 + dir).rem_euclid(n) as usize;
        self.focus_visible();
        self.draw_all_bars();
        crate::util::discard_logged(self.update_focus(), "_NET_ACTIVE_WINDOW update");
    }

    pub fn tag_mon(&mut self, dir: i32) {
        let Some(key) = self.focused_client() else {
            return;
        };
        if self.monitors.len() < 2 {
            return;
        }
        let n = self.monitors.len() as i32;
        let old = self.clients[key].monitor;
        let new = (old as i32 + dir).rem_euclid(n) as usize;
        self.monitors[old].detach(key);
        self.clients[key].monitor = new;
        // `sendmon()` adopts the destination monitor's active tags.
        self.clients[key].tags = self.monitors[new].selected_tags;
        self.attach_client(key, new);
        self.update_client_desktop(key);
        self.focused_monitor = new;
        self.arrange(old);
        self.arrange(new);
        self.focus_visible();
    }

    // ---------------------------------------------------------------- tags

    /// `view()`: switch the active tag slot, writing a new tag set
    /// only when the requested mask is non-zero.
    pub fn view(&mut self, mask: u32) {
        let idx = self.focused_monitor;
        let mask = mask & TAGMASK;
        let old = self.monitors[idx].selected_tags;
        if mask == old {
            return;
        }
        // The calendar/network popups belong to the workspace they were opened
        // on; leaving it must not carry them along.
        self.close_popups();
        let mon = &mut self.monitors[idx];
        mon.selected_tagset ^= 1;
        std::mem::swap(&mut mon.selected_tags, &mut mon.previous_tags);
        if mask != 0 {
            mon.selected_tags = mask;
            mon.previous_tags = old;
        }
        self.apply_tag_settings(idx);
        self.focus_visible();
        self.arrange(idx);
        self.draw_all_bars();
    }

    /// Load the layout, master count/size and bar visibility of the workspace
    /// that just became active, so every workspace behaves individually.
    pub(crate) fn apply_tag_settings(&mut self, idx: usize) {
        let bar_changed = self.monitors[idx].switch_tag_settings();
        // Work area depends on the restored bar state even when visibility did
        // not change, but bar/tray X work only matters when it actually did.
        let bar_height = self.bar.height;
        self.monitors[idx].sync_geometry(bar_height, self.config.top_bar);
        if !bar_changed {
            return;
        }
        self.place_bar_windows().ok();
        self.refresh_systray().ok();
    }

    /// `toggleview()`: mutate only the active slot; a zero result is
    /// ignored so the user can never land on an empty tag set.
    pub fn toggle_view(&mut self, mask: u32) {
        let idx = self.focused_monitor;
        let mask = mask & TAGMASK;
        if mask == 0 {
            return;
        }
        let mon = &mut self.monitors[idx];
        let new = mon.selected_tags ^ mask;
        if new == 0 {
            return;
        }
        mon.selected_tags = new;
        self.close_popups();
        self.apply_tag_settings(idx);
        self.focus_visible();
        self.arrange(idx);
        self.draw_all_bars();
    }

    pub fn tag(&mut self, mask: u32) {
        let Some(key) = self.focused_client() else {
            return;
        };
        // Ignores an empty tag mask; applying it would hide the
        // client on every tag with no way to bring it back.
        if mask & TAGMASK == 0 {
            return;
        }
        self.clients[key].tags = mask & TAGMASK;
        self.close_popups();
        let mon = self.clients[key].monitor;
        self.update_client_desktop(key);
        self.focus_visible();
        self.arrange(mon);
    }

    pub fn toggle_tag(&mut self, mask: u32) {
        let Some(key) = self.focused_client() else {
            return;
        };
        // `toggletag()` ignores a result of 0: an untagged client is
        // invisible on every tag with no way to bring it back.
        let new = self.clients[key].tags ^ (mask & TAGMASK);
        if new == 0 {
            return;
        }
        self.clients[key].tags = new;
        self.close_popups();
        let mon = self.clients[key].monitor;
        self.update_client_desktop(key);
        self.focus_visible();
        self.arrange(mon);
    }

    // ------------------------------------------------------------- layouts
}
