//! X11 event dispatch. All policy lives on `Wm`; this module only routes.

#![allow(clippy::cast_possible_truncation)]
use crate::util::clamp_u16;
use x11rb::protocol::xproto::{Allow, Atom, ConfigureWindowAux, ConnectionExt, Property, Window};
use x11rb::protocol::Event;

use crate::keys::{Click, CLEANMASK, SHIFT};
use crate::layout::LayoutKind;
use crate::network::StatusIcon;
use crate::util::Rect;
use crate::wm::Wm;

/// Observe an event in the compositor, then run WM policy.
pub fn dispatch(wm: &mut Wm, event: Event) {
    // Damage, Present idle, structure and stacking events drive the built-in
    // compositor. Forward them before normal WM policy runs so a frame can be
    // presented in the same event-loop pass.
    if let Some(compositor) = wm.compositor.as_mut() {
        compositor.observe(&wm.conn, &event);
    }
    dispatch_policy(wm, event);
}

/// Policy-only dispatch, for events the pointer-grab loops already fed to the
/// compositor.
///
/// Observing such an event a second time is not harmless: `DamageSubtract`
/// finds the damage already cleared, returns no parts, and the fallback path
/// re-adds the event's whole bounding rectangle. That inflates the copy region
/// back toward full-screen precisely while a window is being dragged, which is
/// when a large copy cannot finish inside the vertical blank.
pub fn dispatch_policy(wm: &mut Wm, event: Event) {
    match event {
        Event::MapRequest(e) => {
            if let Err(error) = wm.manage(e.window) {
                tracing::debug!(window = e.window, %error, "could not manage mapped window");
            }
        }
        Event::ResizeRequest(e) => {
            let config = wm.config;
            let resized = wm.systray.as_mut().is_some_and(|tray| {
                tray.handle_resize_request(e.window, e.width, e.height, config)
            });
            if resized {
                crate::util::discard_logged(wm.refresh_systray(), "systray refresh");
                wm.draw_all_bars();
            }
        }
        Event::UnmapNotify(e) => {
            if wm
                .systray
                .as_ref()
                .is_some_and(|tray| tray.is_icon(e.window))
            {
                if let Some(tray) = wm.systray.as_mut() {
                    tray.on_icon_unmap(e.window);
                }
                wm.relayout_tray_and_bar();
                return;
            }
            if let Some(key) = wm.client_key(e.window) {
                if wm.clients[key].is_mapped {
                    wm.unmanage(e.window);
                }
            }
        }
        Event::DestroyNotify(e) => {
            let was_icon = wm
                .systray
                .as_ref()
                .is_some_and(|tray| tray.is_icon(e.window));
            if let Some(tray) = wm.systray.as_mut() {
                tray.undock(e.window);
            }
            wm.unmanage(e.window);
            if was_icon {
                // Give the icon's slot back to the bar.
                crate::util::discard_logged(wm.refresh_systray(), "systray refresh");
                wm.draw_all_bars();
            }
        }
        Event::ConfigureRequest(e) => {
            if let Some(key) = wm.client_key(e.window) {
                const CW_X: u16 = 1 << 0;
                const CW_Y: u16 = 1 << 1;
                const CW_WIDTH: u16 = 1 << 2;
                const CW_HEIGHT: u16 = 1 << 3;
                const CW_BORDER: u16 = 1 << 4;
                let mask = u16::from(e.value_mask);
                let mon_idx = wm.clients[key].monitor;
                let Some(mon) = wm.monitors.get(mon_idx) else {
                    return;
                };
                let layout = mon.layout();
                let floating = wm.clients[key].is_floating || layout == LayoutKind::Floating;
                if mask & CW_BORDER != 0 {
                    wm.clients[key].border_width = e.border_width;
                    wm.send_configure_notify(key);
                } else if floating {
                    let area = mon.geometry;
                    let selected = mon.selected_tags;
                    let visible = wm.clients[key].is_visible_on(selected);
                    let previous = wm.clients[key].geom;
                    let client = &mut wm.clients[key];
                    if mask & CW_X != 0 {
                        client.geom.x = area.x + e.x as i32;
                    }
                    if mask & CW_Y != 0 {
                        client.geom.y = area.y + e.y as i32;
                    }
                    if mask & CW_WIDTH != 0 {
                        client.geom.w = (e.width as u32).max(1);
                    }
                    if mask & CW_HEIGHT != 0 {
                        client.geom.h = (e.height as u32).max(1);
                    }
                    let bw = client.border_width as i32 * 2;
                    let max_x = area.x + area.w as i32;
                    let max_y = area.y + area.h as i32;
                    if client.is_floating && client.geom.x + client.geom.w as i32 + bw > max_x {
                        client.geom.x = area.x + (area.w as i32 - (client.geom.w as i32 + bw)) / 2;
                    }
                    if client.is_floating && client.geom.y + client.geom.h as i32 + bw > max_y {
                        client.geom.y = area.y + (area.h as i32 - (client.geom.h as i32 + bw)) / 2;
                    }
                    client.remember_floating_geom();
                    if mask & (CW_X | CW_Y) != 0 && mask & (CW_WIDTH | CW_HEIGHT) == 0 {
                        wm.send_configure_notify(key);
                    }
                    if visible && wm.clients[key].geom != previous {
                        let rect = wm.clients[key].geom;
                        let window = wm.clients[key].window;
                        let border = wm.clients[key].border_width;
                        wm.conn
                            .configure_window(
                                window,
                                &ConfigureWindowAux::new()
                                    .x(rect.x)
                                    .y(rect.y)
                                    .width(rect.w)
                                    .height(rect.h)
                                    .border_width(u32::from(border)),
                            )
                            .ok();
                        // A floating client may change its own geometry (for
                        // example after a toolkit layout change). Do not wait
                        // for a later ConfigureNotify: synchronize the cached
                        // scene position/size now, otherwise an old copy can
                        // remain at the previous coordinates for one or more
                        // presented frames.
                        wm.sync_compositor_geometry(window, previous, border, rect, border);
                    }
                } else {
                    wm.send_configure_notify(key);
                }
                return;
            }
            let mask = u16::from(e.value_mask);
            let mut aux = ConfigureWindowAux::new();
            if mask & (1 << 0) != 0 {
                aux = aux.x(e.x as i32);
            }
            if mask & (1 << 1) != 0 {
                aux = aux.y(e.y as i32);
            }
            if mask & (1 << 2) != 0 {
                aux = aux.width(e.width as u32);
            }
            if mask & (1 << 3) != 0 {
                aux = aux.height(e.height as u32);
            }
            if mask & (1 << 4) != 0 {
                aux = aux.border_width(e.border_width as u32);
            }
            if mask & (1 << 5) != 0 {
                aux = aux.sibling(e.sibling);
            }
            if mask & (1 << 6) != 0 {
                aux = aux.stack_mode(e.stack_mode);
            }
            wm.conn.configure_window(e.window, &aux).ok();
        }
        Event::EnterNotify(e) => {
            if !wm.config.focus_follows_mouse {
                return;
            }
            if let Some(key) = wm.client_key(e.event) {
                if wm.focused_client() != Some(key) {
                    wm.focus(key);
                }
            } else if let Some(idx) = wm.monitors.iter().position(|m| {
                m.bar_window == e.event || m.geometry.contains(e.root_x as i32, e.root_y as i32)
            }) {
                if idx != wm.focused_monitor {
                    wm.focused_monitor = idx;
                    wm.focus_visible();
                    wm.draw_all_bars();
                }
            }
        }
        Event::XkbStateNotify(e) => wm.set_caps_lock_from_mods(u16::from(e.locked_mods)),
        Event::KeyPress(e) => {
            let state = u16::from(e.state);
            wm.update_caps_lock_from_event(state);
            let mods = state & CLEANMASK;
            let base = wm.keysym_for(e.detail, state);
            // A shift-modified binding is written with the unshifted keysym in
            // config.def.h, so try both the shifted and unshifted symbols.
            let alternate = if state & SHIFT != 0 {
                wm.keymap.lookup(e.detail, 0).unwrap_or(0)
            } else {
                0
            };
            let action =
                wm.config
                    .keys
                    .iter()
                    .find(|b| {
                        b.mods == mods && (b.key == base || (alternate != 0 && b.key == alternate))
                    })
                    // With a non-Latin layout active the event's keysym matches
                    // no binding, but the key itself is still the one grabbed.
                    .or_else(|| {
                        wm.config.keys.iter().find(|b| {
                            b.mods == mods && wm.keymap.codes_for(b.key).contains(&e.detail)
                        })
                    })
                    .map(|b| b.action);
            tracing::debug!(
                keycode = e.detail,
                state = format_args!("{state:#x}"),
                keysym = format_args!("{base:#x}"),
                matched = action.is_some(),
                "key press"
            );
            // Auto-repeat shows up as a release and a press with one time
            // stamp. Holding the key must not close window after window, or
            // open and shut the menu.
            let repeat = wm.last_key_release == Some((e.detail, e.time));
            if let Some(action) = action {
                use crate::keys::Action;
                let once = matches!(
                    action,
                    Action::KillClient | Action::ForceKillClient | Action::Menu(_)
                );
                if !(once && repeat) {
                    if matches!(action, Action::Menu(_)) {
                        // The key grab is ours until the key is let go; the
                        // menu needs the keyboard now.
                        wm.conn.ungrab_keyboard(e.time).ok();
                    }
                    wm.execute(action);
                }
            }
        }
        Event::KeyRelease(e) => {
            wm.last_key_release = Some((e.detail, e.time));
            wm.update_caps_lock_from_event(u16::from(e.state));
        }
        Event::ButtonPress(e) => {
            if wm.popup_grab_active() && e.event == wm.root {
                // The popup click grab froze this press. Replay it so the
                // application underneath still gets the click, and close the
                // popups when it landed outside them. Scroll buttons never close.
                wm.conn.allow_events(Allow::REPLAY_POINTER, e.time).ok();
                if e.detail <= 3 && !wm.is_popup_window(e.child) {
                    wm.dismiss_popups();
                }
                return;
            }
            handle_button(
                wm,
                e.event,
                e.detail,
                u16::from(e.state),
                e.event_x as i32,
                e.time,
            );
            // Unfocused clients carry a SYNC click-to-focus grab, which freezes
            // the pointer for the whole display until the WM releases it.
            // `handle_button` only replays on the happy path (the window is
            // still a managed client). If the client vanished, or the press
            // took any other branch, the pointer would stay frozen and the
            // desktop would look hung. Replaying is a no-op when nothing is
            // frozen, so always release here.
            wm.conn.allow_events(Allow::REPLAY_POINTER, e.time).ok();
        }
        Event::ClientMessage(e) => {
            let data = e.data.as_data32();
            if e.type_ == wm.atoms.popup_click {
                // A built-in popup relays the outside click that is closing
                // it (root x/y, button, state, time) and is exiting on its
                // own. Route a click that landed on a bar through the
                // normal handler: its spawn logic stops the old popup and
                // toggles or replaces it, so the clicked item's popup (and
                // overline) switches in the same click. Clicks elsewhere
                // just close the popup via the usual child-exit poll.
                let (x, y) = (data[0] as i32, data[1] as i32);
                if let Some(idx) = wm.monitors.iter().position(|m| {
                    Rect::new(m.full_geometry.x, m.bar_y, m.bar_width, wm.bar.height).contains(x, y)
                }) {
                    let bar_window = wm.monitors[idx].bar_window;
                    let local_x = x - wm.monitors[idx].full_geometry.x;
                    handle_button(
                        wm,
                        bar_window,
                        data[2] as u8,
                        clamp_u16(data[3] as i64),
                        local_x,
                        data[4],
                    );
                }
                return;
            }
            if e.type_ == wm.atoms.net_system_tray_opcode {
                crate::util::discard_logged(
                    wm.handle_tray_message(e.window, data),
                    "tray dock message",
                );
                return;
            }
            let Some(key) = wm.client_key(e.window) else {
                return;
            };
            if e.type_ == wm.atoms.net_wm_state {
                let fullscreen = wm.atoms.net_wm_state_fullscreen;
                if data[1] == fullscreen || data[2] == fullscreen {
                    let enabled = data[0] == 1 || (data[0] == 2 && !wm.clients[key].is_fullscreen);
                    wm.set_fullscreen(key, enabled);
                }
            } else if e.type_ == wm.atoms.net_active_window {
                // Does not steal focus: an activation request for a
                // non-selected client only marks it urgent.
                if wm.focused_client() != Some(key) && !wm.clients[key].is_urgent {
                    wm.set_urgent(key, true);
                }
            } else if e.type_ == wm.atoms.wm_change_state && data[0] == 1 {
                // IconicState: hide the client on its current monitor.
                let mon = wm.clients[key].monitor;
                wm.clients[key].tags = 0;
                wm.update_client_desktop(key);
                wm.arrange(mon);
            }
        }
        Event::PropertyNotify(e) => {
            handle_property(wm, e.window, e.atom, e.state);
        }
        Event::Expose(e) => {
            // Expose arrives in bursts: the server sends one event per damaged
            // rectangle and marks every one but the last with `count > 0`.
            // Redrawing on each would repaint the bar N times for a single
            // damaged region, so wait for the final event of the series.
            if e.count > 0 {
                return;
            }
            if let Some(idx) = wm.monitors.iter().position(|m| m.bar_window == e.window) {
                wm.draw_bar(idx);
            }
            if let Some(tray) = wm.systray.as_ref() {
                if tray.window == e.window {
                    crate::util::discard_logged(wm.refresh_systray(), "systray refresh");
                }
            }
        }
        Event::MapNotify(e) => {
            if wm
                .systray
                .as_ref()
                .is_some_and(|tray| tray.is_icon(e.window))
            {
                wm.on_systray_icon_map(e.window);
                crate::util::discard_logged(wm.refresh_systray(), "systray refresh");
            }
        }
        Event::ConfigureNotify(e) => {
            if e.window == wm.root {
                wm.refresh();
            }
        }
        Event::MappingNotify(_) => {
            if let Err(err) = wm.reload_keymap() {
                tracing::warn!("failed to reload keymap: {err}");
            }
        }
        // x11rb exposes CRTC changes as fields of `ScreenChangeNotify`; there
        // is no separate `RandrCrtcChangeNotify` event variant.
        Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
            if let Err(err) = wm.update_geometry() {
                tracing::warn!("failed to update monitor geometry: {err}");
            }
            wm.draw_all_bars();
        }
        Event::SelectionClear(e) => {
            // Our tray window lost _NET_SYSTEM_TRAY_S0: mark the tray
            // failed so the next refresh re-acquires the selection and
            // re-adopts the icons instead of leaving a dead tray forever.
            if e.selection == wm.atoms.net_system_tray_s0
                && wm
                    .systray
                    .as_ref()
                    .is_some_and(|tray| tray.window == e.owner)
            {
                if let Some(tray) = wm.systray.as_mut() {
                    tray.failed = true;
                }
                wm.relayout_tray_and_bar();
            }
        }
        Event::MotionNotify(e) => {
            if let Some(idx) = wm.monitors.iter().position(|m| m.bar_window == e.event) {
                wm.set_hover(Some((idx, i32::from(e.event_x))));
            }
        }
        Event::LeaveNotify(e) => {
            if wm.monitors.iter().any(|m| m.bar_window == e.event) {
                wm.set_hover(None);
            }
        }
        // Errors of unchecked requests. The compositor matches its own frames
        // in `observe`; this covers bars drawn through Present without one.
        Event::Error(error) => {
            if wm.compositor.is_none() && crate::present::note_error(&error) {
                wm.draw_all_bars();
            } else {
                tracing::debug!(?error, "X11 request failed");
            }
        }
        Event::ButtonRelease(_) | Event::FocusIn(_) | Event::FocusOut(_) => {}
        _ => {}
    }
}

fn handle_button(
    wm: &mut Wm,
    window: Window,
    button: u8,
    state: u16,
    x: i32,
    time: x11rb::protocol::xproto::Timestamp,
) {
    let mods = state & CLEANMASK;
    let bar_idx = wm.monitors.iter().position(|m| m.bar_window == window);
    if let Some(idx) = bar_idx {
        let bar_was_selected = wm.focused_monitor == idx;
        wm.focused_monitor = idx;
        // Module segments are displayed only on the selected monitor. Do not
        // treat the previously empty status area of another bar as a module.
        // For visible modules, use the renderer's exact measured rectangles.
        if bar_was_selected {
            if let Some(action) = wm.module_click_action(idx, x, button, mods) {
                wm.execute(action);
                return;
            }
        }
        let lrpad = wm.bar.workspace_lrpad();
        let occupied = wm.occupied_tags(idx);
        let mut cursor = 0i32;
        let mut tag_mask = 0u32;
        // `None` means no visible bar module owns the click. In particular a
        // hidden title must not turn clicks in the free strip into WinTitle.
        let mut region: Option<Click> = None;
        let menu = wm.bar.menu_button_width(wm.config) as i32;
        if x >= 0 && x < menu {
            region = Some(Click::Launcher);
        }
        cursor += menu;
        if region.is_none() && wm.config.theme.show_tags {
            for (i, label) in wm.config.tags.iter().enumerate() {
                // Hidden vacant tags occupy no bar width; the renderer skips
                // them the same way, so hitboxes stay pixel-exact.
                if !wm.tag_is_drawn(idx, 1u32 << i, occupied) {
                    continue;
                }
                // Uses TEXTW(), which is the Xft text extent plus lrpad.
                let w = wm.bar.workspace_text_width(label) + lrpad;
                if x >= cursor && x < cursor + w as i32 {
                    region = Some(Click::TagBar);
                    tag_mask = 1 << i;
                    break;
                }
                cursor += w as i32;
            }
        }
        let layout_x = cursor;
        let left_end = if wm.config.theme.show_layout {
            let symbol = wm.monitors[idx].layout().symbol();
            let sw = wm.bar.layout_text_width(symbol) + wm.bar.layout_lrpad();
            let end = layout_x + sw as i32;
            if region.is_none() && x >= layout_x && x < end {
                region = Some(Click::LayoutSymbol);
            }
            end
        } else {
            layout_x
        };
        let title_visible = wm.config.show_window_title && wm.config.theme.show_title;
        if region.is_none() && x >= left_end {
            // The after-Caps, clock-following, or legacy before-status tray
            // overlays the full bar; only far-right legacy placement shrinks
            // the bar window.
            let tray = if wm.config.systray_after_caps_lock_active()
                || wm.config.systray_centered
                || wm.config.systray_before_network
            {
                0
            } else {
                wm.systray_width_for(idx)
            };
            let barw = wm.monitors[idx].bar_width.saturating_sub(tray) as i32;
            let statusw = wm.status_width(idx) as i32;
            let gap = if statusw > 0 {
                wm.bar
                    .scaled_px(wm.config.status_gap)
                    .min(wm.monitors[idx].bar_width) as i32
            } else {
                0
            };
            let network = wm.network_span(idx).filter(|&(nx, _)| nx >= left_end);
            // Only the visible external status text owns StatusText clicks.
            // Hidden status/modules reserve no width, and native modules are
            // matched by `module_click_action` above, so a click on an absent
            // module must not fall through to the external-status binding.
            // With the clock at the far right the slot starts left of it.
            let status_left = if wm.config.clock_right {
                wm.status_x(idx).unwrap_or(0).max(left_end)
            } else {
                (barw - statusw - gap).max(left_end)
            };
            let external_width = wm.external_status_width(idx) as i32;
            if external_width > 0
                && x >= status_left
                && x < status_left.saturating_add(external_width)
            {
                region = Some(Click::StatusText);
            } else if network.is_some_and(|(nx, nw)| x >= nx && x < nx + nw as i32)
                || wm.power_span(idx).is_some_and(|(px, _)| x >= px)
            {
                // Every textual status control keeps its existing popup;
                // a click in the gap goes to the nearest label.
                region = Some(match wm.status_label_at(idx, x) {
                    Some(StatusIcon::Volume) => Click::Volume,
                    Some(StatusIcon::Battery) => Click::Battery,
                    Some(StatusIcon::Screen) => Click::Screen,
                    Some(StatusIcon::Power) => Click::Power,
                    Some(StatusIcon::Bluetooth) => Click::Bluetooth,
                    _ => Click::Network,
                });
            } else {
                // Use the exact shared centre-group geometry from the
                // renderer. Caps Lock and clock (and the tray when centred)
                // are balanced together, so the clock hitbox follows the
                // group when its widths change between redraws.
                let span = wm
                    .center_module_layout_for_monitor(idx)
                    .map(|layout| layout.clock_span)
                    .filter(|(sx, sw)| *sx >= left_end && sx.saturating_add(*sw as i32) <= barw);
                if let Some((cx, cw)) = span {
                    let cx_end = cx.saturating_add(cw as i32);
                    if x >= cx && x < cx_end {
                        region = Some(Click::Clock);
                    }
                }
                if region.is_none() && title_visible {
                    region = Some(Click::WinTitle);
                }
            }
        }
        let Some(region) = region else {
            return;
        };
        let action = wm
            .config
            .buttons
            .iter()
            .find(|b| b.click == region && b.button == button && b.mods == mods)
            .map(|b| b.action);
        if let Some(action) = action {
            let action = match region {
                Click::TagBar => match action {
                    crate::keys::Action::CycleWorkspace(_) if button == 4 || button == 5 => {
                        // Preserve the existing cycle-workspace semantics
                        // exactly; wheel direction selects its sign.
                        crate::keys::Action::CycleWorkspace(if button == 4 { -1 } else { 1 })
                    }
                    crate::keys::Action::ViewTag(_) => crate::keys::Action::ViewTag(tag_mask),
                    crate::keys::Action::ToggleViewTag(_) => {
                        crate::keys::Action::ToggleViewTag(tag_mask)
                    }
                    crate::keys::Action::Tag(_) => crate::keys::Action::Tag(tag_mask),
                    crate::keys::Action::ToggleTag(_) => crate::keys::Action::ToggleTag(tag_mask),
                    other => other,
                },
                _ => action,
            };
            if region == Click::Launcher {
                if let crate::keys::Action::Menu(mode) = action {
                    wm.spawn_launcher_menu(mode);
                } else {
                    wm.execute(action);
                }
            } else {
                wm.execute(action);
            }
        }
        return;
    }
    if let Some(key) = wm.client_key(window) {
        // `buttonpress()`: focus the clicked client, run any
        // modifier+button action while the passive grab is still active, and
        // only then replay the click that the click-to-focus grab froze.
        // Replaying before `movemouse()`/`resizemouse()` releases the grab too
        // early, so the WM never sees ButtonRelease and hangs in its nested
        // event loop.
        wm.focus(key);
        let action = wm
            .config
            .buttons
            .iter()
            .find(|b| b.click == Click::ClientWin && b.button == button && b.mods == mods)
            .map(|b| b.action);
        if let Some(action) = action {
            wm.execute(action);
        }
        wm.conn.allow_events(Allow::REPLAY_POINTER, time).ok();
    }
}

fn handle_property(wm: &mut Wm, window: Window, atom: Atom, state: Property) {
    if window == wm.root {
        if atom == wm.atoms.wm_name || atom == wm.atoms.net_wm_name {
            wm.update_status_if_changed();
        } else if atom == wm.atoms.clock_tick {
            wm.update_clock();
        } else if atom == wm.atoms.network_status {
            wm.update_network();
        } else if atom == wm.atoms.system_status {
            wm.update_system_status();
        } else if atom == wm.atoms.restart && state == Property::NEW_VALUE {
            if let Err(err) = wm.restart() {
                tracing::error!("restart failed: {err:#}");
            }
        }
        return;
    }
    if wm
        .systray
        .as_ref()
        .is_some_and(|tray| tray.is_icon(window) && atom == wm.atoms.xembed_info)
    {
        wm.update_systray_icon_state(window);
        crate::util::discard_logged(wm.refresh_systray(), "systray refresh");
        return;
    }
    // Ignores property deletions for managed clients.
    if state == Property::DELETE {
        return;
    }
    let Some(key) = wm.client_key(window) else {
        return;
    };
    if atom == wm.atoms.wm_name || atom == wm.atoms.net_wm_name {
        let title = wm.atoms.get_text(&wm.conn, window, wm.atoms.net_wm_name);
        let title = if title.is_empty() {
            wm.atoms.get_text(&wm.conn, window, wm.atoms.wm_name)
        } else {
            title
        };
        if wm.clients[key].title != title {
            wm.clients[key].title = title;
            wm.draw_all_bars();
        }
    } else if atom == wm.atoms.wm_hints {
        wm.update_wm_hints(key);
        wm.draw_all_bars();
    } else if atom == wm.atoms.wm_normal_hints {
        wm.clients[key].hints = crate::wm::read_size_hints(&wm.atoms, &wm.conn, window);
        wm.clients[key].is_fixed = wm.clients[key].hints.is_fixed();
    } else if atom == wm.atoms.wm_transient_for {
        let trans = wm
            .atoms
            .get_first_u32(&wm.conn, window, wm.atoms.wm_transient_for);
        let is_transient = trans.is_some_and(|w| wm.client_key(w).is_some());
        if !wm.clients[key].is_floating && is_transient {
            wm.clients[key].is_floating = true;
            let mon = wm.clients[key].monitor;
            wm.arrange(mon);
        }
    } else if atom == wm.atoms.net_wm_window_type {
        wm.update_window_type(key);
    }
}
