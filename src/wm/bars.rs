//! Bar rendering inputs, status/clock updates and span hit-testing shared with the renderer. Split from `wm.rs`; same `Wm` inherent impl.

#![allow(clippy::cast_possible_truncation)]
use super::*;

/// Narrowest useful slot for truncated status text, at 96 DPI.
const MIN_STATUS_SLOT: u32 = 60;
/// Room kept for the window title before long status text takes the rest.
const MIN_TITLE_SLOT: u32 = 120;

impl Wm {
    /// Tag masks holding at least one client / an urgent client on a monitor.
    pub(crate) fn occupied_and_urgent_tags(&self, mon_idx: usize) -> (u32, u32) {
        let mut occupied = 0u32;
        let mut urgent = 0u32;
        if let Some(mon) = self.monitors.get(mon_idx) {
            for &k in &mon.clients {
                if let Some(c) = self.clients.get(k) {
                    occupied |= c.tags;
                    if c.is_urgent {
                        urgent |= c.tags;
                    }
                }
            }
        }
        (occupied, urgent)
    }

    pub(crate) fn occupied_tags(&self, mon_idx: usize) -> u32 {
        self.occupied_and_urgent_tags(mon_idx).0
    }

    /// Whether tag `mask` gets a box in the bar: always when vacant tags are
    /// shown, otherwise only when occupied or selected. Drawing, click
    /// hit-testing and the centre-group prefix width must all agree on this.
    pub(crate) fn tag_is_drawn(&self, mon_idx: usize, mask: u32, occupied: u32) -> bool {
        !self.hide_vacant_tags
            || occupied & mask != 0
            || self
                .monitors
                .get(mon_idx)
                .is_some_and(|m| m.selected_tags & mask != 0)
    }

    /// Visible width of the left tag/layout prefix on monitor `mon_idx`.
    /// Hidden modules and hidden vacant tags contribute nothing, matching
    /// drawing, click hit-testing and the centre-group boundary.
    pub(crate) fn prefix_width(&self, mon_idx: usize) -> i32 {
        let Some(monitor) = self.monitors.get(mon_idx) else {
            return 0;
        };
        let occupied = self.occupied_tags(mon_idx);
        let tag_widths = self
            .config
            .tags
            .iter()
            .enumerate()
            .filter(|&(i, _)| self.tag_is_drawn(mon_idx, 1u32 << i, occupied))
            .map(|(_, label)| self.bar.tag_width(label));
        let symbol = monitor.layout().symbol();
        let menu = self.bar.menu_button_width(self.config) as i32;
        menu + crate::bar::visible_prefix_width(
            self.config.theme.show_tags,
            tag_widths,
            self.config.theme.show_layout,
            self.bar
                .layout_text_width(symbol)
                .saturating_add(self.bar.layout_lrpad()),
        )
    }

    /// Left edge of the visible right-side control cluster (network
    /// labels and external status/modules). Used by centred tray placement so
    /// the tray does not overlap them.
    pub(crate) fn right_controls_left(&self, mon_idx: usize) -> Option<i32> {
        let mut left = self.status_x(mon_idx)?;
        if let Some((nx, _)) = self.network_span(mon_idx) {
            left = left.min(nx);
        }
        Some(left)
    }

    pub fn draw_bar(&mut self, mon_idx: usize) {
        let Some(mon) = self.monitors.get(mon_idx) else {
            return;
        };
        if !mon.showbar {
            return;
        }
        let (occupied, urgent) = self.occupied_and_urgent_tags(mon_idx);
        let systray_width = self.systray_width_for(mon_idx);
        let is_selected = mon_idx == self.focused_monitor;
        let (title, title_class) = self
            .focused_client()
            .and_then(|k| self.clients.get(k))
            .filter(|c| c.monitor == mon_idx && c.is_visible_on(mon.selected_tags))
            .map(|c| (c.title.as_str(), c.class.as_str()))
            .unwrap_or(("", ""));
        let focused_tags = self
            .focused_client()
            .and_then(|k| self.clients.get(k))
            .filter(|c| c.monitor == mon_idx)
            .map_or(0, |c| c.tags);
        let network_span = self.network_span(mon_idx);
        let active_popup = self
            .active_popup
            .filter(|(idx, _)| *idx == mon_idx)
            .map(|(_, anchor)| anchor);
        let hover = self
            .hover
            .filter(|(idx, _)| *idx == mon_idx)
            .and_then(|(_, x)| self.hover_span(mon_idx, x));
        let status_x = self.status_x(mon_idx).unwrap_or(0);
        let mut title_right = status_x;
        if let Some((x, _)) = network_span {
            title_right = title_right.min(x);
        }
        // Room for the tray and Caps Lock, which sit left of the status icons.
        let caps = if self.caps_lock {
            self.bar.caps_icon_size()
        } else {
            0
        };
        let controls = systray_width.saturating_add(caps);
        if controls > 1 {
            let gaps = self.bar.scaled_px(self.config.systray_network_gap) * 3;
            title_right = title_right.saturating_sub((controls + gaps) as i32);
        }
        let clock_layout = self.center_module_layout_for_monitor(mon_idx);
        let conn = &self.conn;
        let bar = &self.bar;
        let config = self.config;
        let mon = &self.monitors[mon_idx];
        let _ = bar.draw(crate::bar::BarDraw {
            conn,
            monitor: mon,
            config,
            occupied,
            urgent,
            focused_tags,
            hide_vacant: self.hide_vacant_tags,
            urgent_visible: self.urgent_blink,
            systray_width,
            modules: &self.system_modules,
            title,
            title_class,
            is_selected,
            clock_text: &self.clock_text,
            status_x,
            status_slot: self.status_width(mon_idx),
            title_right,
            clock_layout,
            network_text: self.cluster_text(),
            network_span,
            power_span: self.power_span(mon_idx),
            active_popup,
            hover,
        });
        // Do not raise the bar here: restacking it on every redraw generates
        // events that trigger another redraw. The bar is stacked once when it
        // is created and kept below floating windows by `restack()`.
        //
        // The upload was queued on this connection, so rendering now is
        // ordered after it and shows the new bar without waiting for Damage.
        if let Some(bar_window) = self.monitors.get(mon_idx).map(|mon| mon.bar_window) {
            if let Some(compositor) = self.compositor.as_mut() {
                compositor.mark_window_dirty(bar_window);
            }
        }
    }

    /// Add the last clock tick to the screen-on total.
    fn track_screen_time(&mut self) {
        let on = crate::screen_time::screen_on(&self.conn);
        let seconds = self.screen_time.advance(std::time::Instant::now(), on);
        crate::screen_time::publish(&self.conn, self.root, self.atoms.screen_on_secs, seconds);
    }

    /// Box `(x, width)` of the clickable bar item under `x`, if any.
    pub(crate) fn hover_span(&self, mon_idx: usize, x: i32) -> Option<(i32, u32)> {
        let monitor = self.monitors.get(mon_idx)?;
        let inside = |(sx, sw): (i32, u32)| x >= sx && i64::from(x) < i64::from(sx) + i64::from(sw);
        let mut cursor = 0i32;
        let menu = (0, self.bar.menu_button_width(self.config));
        if inside(menu) {
            return Some(menu);
        }
        cursor += crate::util::sat_i32(i64::from(menu.1));
        if self.config.theme.show_tags {
            let occupied = self.occupied_tags(mon_idx);
            for (i, label) in self.config.tags.iter().enumerate() {
                if !self.tag_is_drawn(mon_idx, 1u32 << i, occupied) {
                    continue;
                }
                let w = self
                    .bar
                    .workspace_text_width(label)
                    .saturating_add(self.bar.workspace_lrpad());
                if inside((cursor, w)) {
                    return Some((cursor, w));
                }
                cursor += crate::util::sat_i32(i64::from(w));
            }
        }
        if self.config.theme.show_layout {
            let w = self
                .bar
                .layout_text_width(monitor.layout().symbol())
                .saturating_add(self.bar.layout_lrpad());
            if inside((cursor, w)) {
                return Some((cursor, w));
            }
        }
        if let Some(span) = self.power_span(mon_idx).filter(|&s| inside(s)) {
            return self
                .bar
                .status_label_span(span, crate::network::ICON_POWER, 0);
        }
        if let Some(span) = self.network_span(mon_idx).filter(|&s| inside(s)) {
            let text = self.cluster_text();
            let index = self.bar.status_label_index_at(span, text, x)?;
            return self.bar.status_label_span(span, text, index);
        }
        self.center_module_layout_for_monitor(mon_idx)
            .map(|layout| layout.clock_span)
            .filter(|&s| inside(s))
    }

    /// Follow the pointer over a bar, redrawing only when the lit item changes.
    pub(crate) fn set_hover(&mut self, hover: Option<(usize, i32)>) {
        let lit = |wm: &Self, at: Option<(usize, i32)>| {
            at.and_then(|(idx, x)| wm.hover_span(idx, x).map(|span| (idx, span)))
        };
        let before = lit(self, self.hover);
        let after = lit(self, hover);
        self.hover = hover;
        if before != after {
            for (idx, _) in [before, after].into_iter().flatten() {
                self.draw_bar(idx);
            }
        }
    }

    pub fn draw_all_bars(&mut self) {
        let count = self.monitors.len();
        for i in 0..count {
            self.draw_bar(i);
        }
    }

    pub fn toggle_vacant_tags(&mut self) {
        self.hide_vacant_tags = !self.hide_vacant_tags;
        self.draw_all_bars();
    }

    pub fn toggle_bar(&mut self) {
        let idx = self.focused_monitor;
        let bar_height = self.bar.height;
        let Some(mon) = self.monitors.get_mut(idx) else {
            return;
        };
        // Toggles only `selmon`.
        mon.showbar = !mon.showbar;
        mon.sync_geometry(bar_height, self.config.top_bar);
        self.place_bar_windows().ok();
        self.arrange(idx);
        self.refresh_systray().ok();
        self.draw_bar(idx);
    }

    // ------------------------------------------------------------ lifecycle

    /// Ask `window` to close with `WM_DELETE_WINDOW`. Returns `false`, having
    /// sent nothing, when the client does not support the protocol.
    pub(crate) fn request_close(&self, window: Window) -> bool {
        let supports_delete = self
            .atoms
            .get_u32(&self.conn, window, self.atoms.wm_protocols)
            .contains(&self.atoms.wm_delete_window);
        if supports_delete {
            let event = crate::systray::client_message_bytes(
                window,
                self.atoms.wm_protocols,
                [self.atoms.wm_delete_window, x11rb::CURRENT_TIME, 0, 0, 0],
            );
            self.conn
                .send_event(false, window, EventMask::NO_EVENT, event)
                .ok();
            self.conn.flush().ok();
        }
        supports_delete
    }

    /// Width reserved for the tray on one monitor: zero on every monitor
    /// the tray does not currently belong to.
    pub(crate) fn systray_width_for(&self, mon_idx: usize) -> u32 {
        let Some(tray) = self.systray.as_ref() else {
            return 0;
        };
        if tray.target_monitor_index(&self.monitors, self.focused_monitor, self.config)
            == Some(mon_idx)
        {
            tray.width(self.config)
        } else {
            0
        }
    }

    /// Width of the slot for the root-window status text and native modules:
    /// what they need, cut down to what the fixed controls leave free. The
    /// clock, status icons, power button, tray and Caps Lock are never covered.
    pub fn status_width(&self, mon_idx: usize) -> u32 {
        let wanted = self.wanted_status_width(mon_idx);
        if wanted == 0 {
            return 0;
        }
        let free = self.free_status_width(mon_idx);
        // A sliver holding only an ellipsis tells the user nothing.
        if free < wanted && free < self.bar.scaled_px(MIN_STATUS_SLOT) {
            return 0;
        }
        wanted.min(free)
    }

    /// Drawn width of the root-window status text on monitor `mon_idx`.
    pub(crate) fn external_status_width(&self, mon_idx: usize) -> u32 {
        let Some(monitor) = self.monitors.get(mon_idx) else {
            return 0;
        };
        if !self.config.theme.show_status || monitor.status_text.trim().is_empty() {
            return 0;
        }
        effective_status_width(self.bar.text_width(&monitor.status_text), self.bar.lrpad())
            .min(self.status_width(mon_idx))
    }

    /// Room between the left-hand items and the fixed right-hand controls.
    fn free_status_width(&self, mon_idx: usize) -> u32 {
        let Some(monitor) = self.monitors.get(mon_idx) else {
            return 0;
        };
        let full = monitor.bar_width;
        let gap = self.bar.scaled_px(self.config.status_gap);
        let clock = if self.config.clock_right && self.config.theme.show_clock {
            self.bar
                .right_clock_span(full.saturating_sub(self.power_width()), &self.clock_text)
                .map_or(0, |(x, _)| full.saturating_sub(x.max(0) as u32))
        } else {
            self.power_width()
        };
        let icons = if self.config.theme.show_network && !self.cluster_text().is_empty() {
            self.bar.status_labels_width(self.cluster_text())
        } else {
            0
        };
        let caps = if self.caps_lock {
            self.bar.caps_icon_size()
        } else {
            0
        };
        let mut controls = self.systray_width_for(mon_idx).saturating_add(caps);
        if controls > 1 {
            controls =
                controls.saturating_add(self.bar.scaled_px(self.config.systray_network_gap) * 3);
        }
        let title = if self.config.show_window_title && self.config.theme.show_title {
            self.bar.scaled_px(MIN_TITLE_SLOT)
        } else {
            0
        };
        [
            self.prefix_width(mon_idx).max(0) as u32,
            clock,
            icons,
            controls,
            title,
            gap,
        ]
        .iter()
        .fold(full, |free, &used| free.saturating_sub(used))
    }

    fn wanted_status_width(&self, mon_idx: usize) -> u32 {
        let text = self
            .monitors
            .get(mon_idx)
            .map(|m| m.status_text.as_str())
            .unwrap_or("");
        let external = if text.trim().is_empty() {
            0
        } else {
            effective_status_width(self.bar.text_width(text), self.bar.lrpad())
        };
        let modules = if mon_idx == self.focused_monitor {
            &self.system_modules[..]
        } else {
            &[]
        };
        let widths = modules.iter().map(|module| {
            self.bar
                .text_width(&module.text)
                .saturating_add(self.bar.lrpad())
        });
        crate::bar::status_area_width_for(
            self.config.theme.show_status,
            external,
            self.config.theme.show_modules,
            widths,
            self.bar.module_gap(),
        )
    }

    /// Resolve a configured module click using the same rectangles as the
    /// renderer. Coordinates are relative to the bar window.
    pub fn module_click_action(
        &self,
        mon_idx: usize,
        x: i32,
        button: u8,
        modifiers: u16,
    ) -> Option<Action> {
        let monitor = self.monitors.get(mon_idx)?;
        if !self.config.theme.show_modules
            || mon_idx != self.focused_monitor
            || self.system_modules.is_empty()
            || self.status_width(mon_idx) == 0
        {
            return None;
        }
        let tray = if self.config.systray_after_caps_lock_active()
            || self.config.systray_centered
            || self.config.systray_before_network
        {
            0
        } else {
            self.systray_width_for(mon_idx)
        };
        let bar_width = monitor.bar_width.saturating_sub(tray) as i32;
        let status_width = self.status_width(mon_idx).min(bar_width.max(0) as u32) as i32;
        let gap = self
            .bar
            .scaled_px(self.config.status_gap)
            .min(bar_width.max(0) as u32) as i32;
        // Match the renderer's visible tag + layout prefix when the status
        // slot is wider than the remaining free area. This keeps hitboxes
        // pixel-exact even on narrow monitors.
        let content_left = self.prefix_width(mon_idx);
        let status_left = if self.config.clock_right {
            self.status_x(mon_idx)?.max(content_left)
        } else {
            (bar_width - status_width - gap).max(content_left)
        };
        let external_width = self.external_status_width(mon_idx) as i32;
        let module_left = status_left
            + external_width
            + if external_width > 0 {
                self.bar.module_gap() as i32
            } else {
                0
            };
        let module_right = (bar_width - gap)
            .min(status_left.saturating_add(status_width))
            .max(module_left);
        let placements = self.bar.status_module_placements_with_centering(
            &self.system_modules,
            module_left,
            module_right,
            self.config.dynamic_center_module,
        )?;
        crate::modules::module_click_at(&self.system_modules, &placements, x, button, modifiers)
            .map(|click| click.action)
    }

    /// Whether the power button is drawn on its own, right of the clock.
    fn power_follows_clock(&self) -> bool {
        self.config.clock_right
            && self.config.theme.show_clock
            && self.config.theme.show_network
            && crate::network::status_labels(&self.network_text).last()
                == Some(crate::network::ICON_POWER)
    }

    /// Status labels left of the clock.
    pub(crate) fn cluster_text(&self) -> &str {
        if !self.power_follows_clock() {
            return &self.network_text;
        }
        self.network_text
            .strip_suffix(crate::network::ICON_POWER)
            .map_or("", |rest| {
                rest.trim_end_matches(crate::network::STATUS_LABEL_SEP)
            })
    }

    /// Room taken right of the clock by the power button.
    fn power_width(&self) -> u32 {
        if self.power_follows_clock() {
            self.bar.status_labels_width(crate::network::ICON_POWER)
        } else {
            0
        }
    }

    /// Box `(x, width)` of the power button at the far right of the bar.
    pub(crate) fn power_span(&self, mon_idx: usize) -> Option<(i32, u32)> {
        let full = self.monitors.get(mon_idx)?.bar_width;
        let width = self.power_width().min(full);
        (width > 0).then_some(((full - width) as i32, width))
    }

    /// Box `(x, width)` of the right-aligned status-label cluster on monitor
    /// `mon_idx`, immediately left of the external status area.
    pub fn network_span(&self, mon_idx: usize) -> Option<(i32, u32)> {
        let text = self.cluster_text();
        if !self.config.theme.show_network || text.trim().is_empty() {
            return None;
        }
        let status_x = self.status_x(mon_idx)?;
        self.bar.network_span(status_x, text)
    }

    /// Shared Caps Lock anchor used by the renderer, hit-testing and the
    /// after-Caps tray placement. It is independent of `show_caps` so a hidden
    /// Caps indicator still leaves the tray's configured slot between the
    /// right-side controls and status cluster (a zero-width Caps cell reserves
    /// no width). Callers that only care about a visible control use
    /// [`Self::caps_span`].
    pub(crate) fn caps_anchor(&self, mon_idx: usize) -> Option<(i32, u32)> {
        if self.config.caps_lock_centered_with_clock() && self.config.theme.show_clock {
            return self
                .center_module_layout_for_monitor(mon_idx)
                .and_then(|layout| layout.caps_span);
        }
        let status_x = self.status_x(mon_idx)?;
        Some(self.bar.caps_span(
            self.network_span(mon_idx),
            status_x,
            self.systray_width_for(mon_idx),
            self.config,
            self.caps_lock,
        ))
    }

    /// Box `(x, width)` of the Caps Lock indicator on monitor `mon_idx`. In the
    /// default dynamic layout it is part of the centred Caps/clock group (with
    /// the tray too when `systray_centered` is active); legacy configurations
    /// keep it in the right-side control cluster (`None` when the Caps module
    /// is hidden).
    pub fn caps_span(&self, mon_idx: usize) -> Option<(i32, u32)> {
        if !self.config.theme.show_caps {
            return None;
        }
        self.caps_anchor(mon_idx)
    }

    /// Shared centre-group geometry for rendering, tray placement and clock
    /// hit-testing. In the default layout Caps Lock and clock are measured
    /// together (plus the tray when `systray_centered` is active); the group
    /// shifts left when right-side controls encroach, while the workspace/layout
    /// prefix remains a hard left boundary.
    pub(crate) fn center_module_layout_for_monitor(
        &self,
        mon_idx: usize,
    ) -> Option<CenterModuleLayout> {
        let monitor = self.monitors.get(mon_idx)?;
        if !self.config.theme.show_clock {
            return None;
        }
        let left = self.prefix_width(mon_idx);
        if self.config.clock_right {
            let span = self
                .bar
                .right_clock_span(
                    monitor.bar_width.saturating_sub(self.power_width()),
                    &self.clock_text,
                )
                .filter(|&(x, _)| x >= left)?;
            return Some(CenterModuleLayout {
                caps_span: None,
                clock_span: span,
                tray_clock_right: Some(self.bar.clock_text_right_for_span(span)),
            });
        }

        let network = self.network_span(mon_idx);
        let mut right = self.status_x(mon_idx)?;
        if let Some((network_x, _)) = network {
            right = right.min(network_x);
        }

        // With the clock hidden the paired Caps Lock cell falls back to the
        // right-side control cluster instead of disappearing with the group.
        let center_caps =
            self.config.caps_lock_centered_with_clock() && self.config.theme.show_clock;
        let legacy_caps = if center_caps || !self.config.theme.show_caps {
            None
        } else {
            Some(self.bar.caps_span(
                network,
                self.status_x(mon_idx)?,
                self.systray_width_for(mon_idx),
                self.config,
                self.caps_lock,
            ))
        };
        if let Some((caps_x, _)) = legacy_caps {
            right = right.min(caps_x);
        }

        // Reserve the before-status tray slot only when it is actually using
        // that placement. A centred Caps/clock/tray group is accounted for by
        // the shared geometry below.
        let tray_width = self.systray_width_for(mon_idx);
        if tray_width > 1
            && !self.config.systray_after_caps_lock_active()
            && !self.config.systray_centered
            && self.config.systray_before_network
        {
            let tray_gap = self
                .bar
                .scaled_px(self.config.systray_network_gap)
                .min(i32::MAX as u32) as i32;
            let anchor = legacy_caps.map(|(caps_x, _)| caps_x).unwrap_or(right);
            let tray_left = anchor
                .saturating_sub(tray_width.min(i32::MAX as u32) as i32)
                .saturating_sub(tray_gap);
            right = right.min(tray_left.saturating_sub(tray_gap).max(0));
        }

        if self.config.dynamic_center_module {
            let active_tray = if self.config.show_systray
                && self.config.systray_centered
                && !self.config.systray_after_caps_lock_active()
            {
                tray_width
            } else {
                0
            };
            let tray_gap = if active_tray > 1 {
                self.bar.scaled_px(self.config.systray_network_gap)
            } else {
                0
            };
            if center_caps {
                self.bar.center_module_layout_with_caps(
                    crate::bar::CenterCapsInput {
                        left,
                        right,
                        full_width: monitor.bar_width,
                        tray_width: active_tray,
                        tray_gap,
                        caps_width: if self.config.theme.show_caps {
                            self.bar.caps_icon_size()
                        } else {
                            0
                        },
                        caps_gap: self.bar.scaled_px(self.config.systray_network_gap),
                    },
                    &self.clock_text,
                )
            } else {
                self.bar.center_module_layout(
                    left,
                    right,
                    monitor.bar_width,
                    &self.clock_text,
                    active_tray,
                    tray_gap,
                )
            }
        } else {
            let span = self.bar.clock_span(monitor.bar_width, &self.clock_text)?;
            let span_right = span.0.saturating_add(span.1.min(i32::MAX as u32) as i32);
            if span.0 < left || span_right > right {
                return None;
            }
            Some(CenterModuleLayout {
                caps_span: None,
                clock_span: span,
                tray_clock_right: Some(self.bar.clock_text_right_for_span(span)),
            })
        }
    }

    /// Left edge of the status text area: where right-aligned bar content ends.
    pub(crate) fn status_x(&self, mon_idx: usize) -> Option<i32> {
        let full = self.monitors.get(mon_idx)?.bar_width;
        let tray = self.systray_width_for(mon_idx).min(full);
        let is_selected = mon_idx == self.focused_monitor;
        let reserved = if is_selected {
            self.status_width(mon_idx).min(full)
        } else {
            0
        };
        let gap = if reserved > 0 {
            self.bar.scaled_px(self.config.status_gap).min(full) as i32
        } else {
            0
        };
        // After-Caps, clock-following, and legacy before-status tray layouts
        // overlay the full-width bar. Only the legacy far-right mode shortens it.
        let width = if self.config.systray_after_caps_lock_active()
            || self.config.systray_centered
            || self.config.systray_before_network
        {
            full
        } else {
            full.saturating_sub(tray)
        };
        let clock = if self.config.clock_right && self.config.theme.show_clock {
            self.bar
                .right_clock_span(width.saturating_sub(self.power_width()), &self.clock_text)
                .map_or(0, |(x, _)| width as i32 - x)
        } else {
            0
        };
        Some(width as i32 - clock - reserved as i32 - gap)
    }

    /// Box `(x, width)` of the first status label for `kind` on monitor
    /// `mon_idx`. `None` when the cluster has no such label (for example no
    /// battery on a desktop).
    pub fn status_label_span(&self, mon_idx: usize, kind: StatusIcon) -> Option<(i32, u32)> {
        if kind == StatusIcon::Power {
            if let Some(span) = self.power_span(mon_idx) {
                return self
                    .bar
                    .status_label_span(span, crate::network::ICON_POWER, 0);
            }
        }
        let span = self.network_span(mon_idx)?;
        let text = self.cluster_text();
        let index = crate::network::status_labels(text)
            .position(|label| status_label_kind(label) == Some(kind))?;
        self.bar.status_label_span(span, text, index)
    }

    /// The status label under bar x coordinate `x` on monitor `mon_idx`.
    pub fn status_label_at(&self, mon_idx: usize, x: i32) -> Option<StatusIcon> {
        if self.power_span(mon_idx).is_some_and(|(px, _)| x >= px) {
            return Some(StatusIcon::Power);
        }
        let span = self.network_span(mon_idx)?;
        let text = self.cluster_text();
        let index = self.bar.status_label_index_at(span, text, x)?;
        crate::network::status_labels(text)
            .nth(index)
            .and_then(status_label_kind)
    }

    /// Read the root window name, falling back to a fixed label.
    pub(crate) fn read_status_text(&self) -> String {
        let wm_name = self
            .atoms
            .get_text_opt(&self.conn, self.root, self.atoms.wm_name);
        let net_wm_name = self
            .atoms
            .get_text_opt(&self.conn, self.root, self.atoms.net_wm_name);
        // No built-in "rwm <version>" label: with nothing set on the root
        // window the right-hand status area stays empty.
        let external = resolve_status_text(wm_name.as_deref(), net_wm_name.as_deref());
        let legacy_modules = if self.system_text.starts_with("@dwm-modules-v1\n") {
            ""
        } else {
            self.system_text.as_str()
        };
        match (external.is_empty(), legacy_modules.is_empty()) {
            (true, true) => String::new(),
            (false, true) => external,
            (true, false) => legacy_modules.to_owned(),
            (false, false) => format!("{external}  |  {legacy_modules}"),
        }
    }

    /// Root-name change (`xsetroot -name`): redraw only when the text really
    /// differs, since status scripts often rewrite it on a timer.
    pub fn update_status_if_changed(&mut self) {
        let text = self.read_status_text();
        if self.monitors.iter().all(|m| m.status_text == text) {
            return;
        }
        self.apply_status_text(text);
    }

    /// Minute tick: re-read the local time and redraw only when it changed.
    pub fn update_clock(&mut self) {
        // The ticker property arrives once a second; urgent tags blink on
        // that cadence, so redraw while any client is urgent even when the
        // clock text itself has not changed.
        self.urgent_blink = !self.urgent_blink;
        self.track_screen_time();
        let text = crate::clock::bar_clock_text(self.caps_lock);
        let changed = text != self.clock_text;
        if changed {
            self.clock_text = text;
            self.refresh_systray().ok();
        }
        if changed || self.clients.iter().any(|(_, c)| c.is_urgent) {
            self.draw_all_bars();
        }
    }

    /// XKB state notification: refresh the clock label only when Caps Lock flips.
    pub fn set_caps_lock_from_mods(&mut self, locked_mods: u16) {
        self.set_caps_lock(locked_mods & LOCK != 0);
    }

    /// Fallback for servers without XKB state notifications: use the modifier
    /// bits carried by a keyboard event.
    ///
    /// This must not query the server. `XkbStateNotify` is subscribed at startup
    /// and is authoritative for the Caps key itself, so the event's own bit is
    /// enough here; asking XKB cost a synchronous round trip on every key press
    /// and every key release.
    pub fn update_caps_lock_from_event(&mut self, event_state: u16) {
        self.set_caps_lock(event_state & LOCK != 0);
    }

    pub(crate) fn set_caps_lock(&mut self, caps: bool) {
        if caps == self.caps_lock {
            return;
        }
        self.caps_lock = caps;
        self.clock_text = crate::clock::bar_clock_text(caps);
        self.refresh_systray().ok();
        self.draw_all_bars();
    }

    /// Refresh built-in system modules after the ticker publishes a snapshot.
    pub fn update_system_status(&mut self) {
        let text = self
            .atoms
            .get_text_opt(&self.conn, self.root, self.atoms.system_status)
            .unwrap_or_default();
        if text == self.system_text {
            return;
        }
        self.system_modules = decode_modules(&text).unwrap_or_default();
        self.system_text = text;
        self.update_status();
    }

    /// The ticker thread published a new network label on the root window.
    pub fn update_network(&mut self) {
        let text = self
            .atoms
            .get_text_opt(&self.conn, self.root, self.atoms.network_status)
            .unwrap_or_default();
        if text == self.network_text {
            // A previous tray manager may still own the selection for a short
            // time while the old WM connection is being torn down by exec.
            // The ticker heartbeat gives us another chance to acquire it.
            if self.systray.as_ref().is_some_and(|tray| tray.failed) {
                self.refresh_systray().ok();
            }
            return;
        }
        self.network_text = text;
        self.refresh_systray().ok();
        self.draw_all_bars();
    }

    pub fn update_status(&mut self) {
        let text = self.read_status_text();
        self.apply_status_text(text);
    }

    pub(crate) fn apply_status_text(&mut self, text: String) {
        for mon in &mut self.monitors {
            mon.status_text = text.clone();
        }
        self.refresh_systray().ok();
        self.draw_all_bars();
    }
}
