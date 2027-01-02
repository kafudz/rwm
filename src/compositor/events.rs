//! Compositor event observation: damage, present completions, resizes.

use super::*;

/// Resolve the tracked top-level window that owns `window`.
///
/// `window` itself wins when it is a tracked top-level; otherwise the
/// descendant-to-top mapping is consulted, then the event's parent hint
/// (`event` on Map/ConfigureNotify, `parent` on Create/ReparentNotify),
/// which covers children created or reparented before the next tree scan
/// has recorded them. `None` means the owner is genuinely unknown and the
/// caller must fall back to a tree sync plus a full repaint.
pub(crate) fn resolve_owner(
    window: Window,
    parent_hint: Window,
    is_top: impl Fn(Window) -> bool,
    top_level: &HashMap<Window, Window>,
) -> Option<Window> {
    if is_top(window) {
        return Some(window);
    }
    if let Some(&top) = top_level.get(&window) {
        return Some(top);
    }
    if parent_hint != x11rb::NONE {
        if is_top(parent_hint) {
            return Some(parent_hint);
        }
        if let Some(&top) = top_level.get(&parent_hint) {
            return Some(top);
        }
    }
    None
}

impl Compositor {
    /// [`resolve_owner`] against this compositor's tracked tops and map.
    fn owner_of(&self, window: Window, parent_hint: Window) -> Option<Window> {
        resolve_owner(
            window,
            parent_hint,
            |w| self.windows.contains_key(&w),
            &self.top_level,
        )
    }
    /// Feed one X event to the compositor. Call this exactly once per event:
    /// the grab loops observe events themselves and must hand them to the
    /// policy-only dispatcher afterwards, not back through `dispatch`.
    /// True when `error` answers the last frame handed to Present. Errors name
    /// their request by the low 16 bits of its sequence number.
    fn rejects_last_present(&self, error: &x11rb::x11_utils::X11Error) -> bool {
        self.present_sequence
            .is_some_and(|sequence| sequence as u16 == error.sequence)
            && error.extension_name.as_deref() == Some("Present")
    }

    pub fn observe(&mut self, conn: &RustConnection, event: &Event) {
        if !self.active {
            return;
        }
        match event {
            Event::Error(e) if self.rejects_last_present(e) => {
                self.present_sequence = None;
                self.pending_serial = None;
                self.pending_since = None;
                self.fail(
                    conn,
                    &format!("Present rejected a frame: {:?}", e.error_kind),
                );
            }
            Event::DamageNotify(e) => {
                if self.damage_index.contains_key(&e.damage) {
                    // Windows parked off-screen must not force a full render
                    // every refresh. Their damage still has to be subtracted
                    // so the watch re-arms when they return.
                    let visible = self
                        .damage_index
                        .get(&e.damage)
                        .and_then(|window| self.windows.get(window))
                        .is_none_or(|entry| !entry.off_screen(self.width, self.height));

                    // In copy mode the exact damaged parts are fetched first:
                    // the event's `area` covers only what was damaged when the
                    // event was generated, and everything a client paints
                    // before this subtract would otherwise never be repainted.
                    let parts = self.subtract_damage(conn, e.damage);
                    // The client has drawn since its window was resized.
                    if let Some(&drawn) = self.damage_index.get(&e.damage) {
                        let fallback = [e.area];
                        let rects = parts.as_deref().filter(|r| !r.is_empty());
                        self.note_redraw(conn, drawn, e.sequence, rects.unwrap_or(&fallback));
                    }
                    if visible {
                        match parts {
                            Some(rects) if !rects.is_empty() => {
                                for rect in rects {
                                    self.record_damage(e.damage, rect);
                                }
                            }
                            _ => self.record_damage(e.damage, e.area),
                        }
                    }
                }
            }
            Event::PresentCompleteNotify(e) => {
                if e.serial == 0 {
                    // Initial NotifyMSC response: the presentation clock is
                    // known and the first frame may be scheduled.
                    self.msc_ready = true;
                } else {
                    if e.kind == present_proto::CompleteKind::PIXMAP {
                        if self.probe_serial == Some(e.serial) {
                            self.probe_serial = None;
                            if e.mode == present_proto::CompleteMode::FLIP {
                                self.exit_copy_mode();
                            } else {
                                // The probe painted a full frame (clearing
                                // all accumulated damage) into whichever buffer
                                // was free — not necessarily the persistent
                                // copy buffer. Completing as a copy leaves that
                                // buffer stale for everything the probe frame
                                // consumed, so resync it with a full repaint
                                // instead of letting those areas trail forever.
                                self.damage_everything();
                            }
                        }
                        let downgraded = matches!(
                            e.mode,
                            present_proto::CompleteMode::COPY
                                | present_proto::CompleteMode::SUBOPTIMAL_COPY
                        ) && !self.force_copy
                            && !self.copy_mode;
                        if downgraded && self.policy == PresentPolicy::Auto {
                            self.enter_copy_mode("the driver downgraded a page flip to a copy");
                        } else if downgraded && !self.copy_fallback_warned {
                            self.copy_fallback_warned = true;
                            tracing::warn!(
                                mode = ?e.mode,
                                "Present could not flip; frames are being copied"
                            );
                        }
                        tracing::debug!(
                            serial = e.serial,
                            msc = e.msc,
                            mode = ?e.mode,
                            "Present frame completed"
                        );
                        if e.mode == present_proto::CompleteMode::SKIP {
                            // The copy never happened and the frame's damage
                            // is already consumed.
                            self.damage_everything();
                        }
                    }
                    if self.pending_serial == Some(e.serial) {
                        self.health.note_frame_completed();
                        self.pending_serial = None;
                        self.pending_since = None;
                    }
                }
                // NOTE: never clear `buffer.in_use` here. CompleteNotify does
                // not mean the server stopped reading the source pixmap; only
                // IdleNotify guarantees that. Releasing early let the next
                // frame's background pass overwrite pixels a copy was still
                // reading, which showed the wallpaper through opaque windows.
            }
            Event::PresentIdleNotify(e) => {
                // The protocol's explicit guarantee that the pixmap is free.
                // The serial must match too: copy mode presents one pixmap
                // over and over, and a late notification for an earlier
                // presentation says nothing about the current one.
                for buffer in &mut self.buffers {
                    if buffer.pixmap == e.pixmap && buffer.serial == e.serial {
                        buffer.in_use = false;
                    }
                }
            }
            Event::ConfigureNotify(e) => {
                // ICCCM synthetic ConfigureNotify events are sent by the WM to
                // its clients and always carry `above_sibling = None`. They do
                // not describe a real restack.
                if event.sent_event() {
                    return;
                }
                if e.window == self.root {
                    self.geometry_check_needed = true;
                    self.pending_size = Some((e.width, e.height));
                    self.damage_everything();
                    self.choose_present_mode(conn);
                    return;
                }
                if e.window == self.overlay {
                    return;
                }
                self.geometry_check_needed = true;
                let tracked = self.windows.contains_key(&e.window);
                // Child geometry is part of the owning top-level Composite
                // pixmap: damage that surface (scoped, never the whole
                // screen) and let the client's real ConfigureNotify/Expose
                // handling repaint it. The parent hint covers children the
                // next tree scan has not recorded yet.
                let owner = self.owner_of(e.window, e.event);
                match owner {
                    Some(top) => self.damage_window(top),
                    None => {
                        self.sync_needed = true;
                        self.damage_everything();
                    }
                }
                let mut settle = false;
                if let Some(entry) = self.windows.get_mut(&e.window) {
                    let resized =
                        entry.w != e.width || entry.h != e.height || entry.bw != e.border_width;
                    entry.x = e.x;
                    entry.y = e.y;
                    entry.w = e.width;
                    entry.h = e.height;
                    entry.bw = e.border_width;
                    if resized {
                        // A held image stays until the client has redrawn.
                        if entry.held.is_none() {
                            release_surface(conn, entry);
                        }
                        settle = true;
                    }
                }
                if settle {
                    self.begin_settle(e.window);
                }
                if tracked {
                    self.restack_child(e.window, e.above_sibling);
                    // Damage again with the updated geometry so the union
                    // covers both the old and the new extent (the first
                    // damage above used the pre-update cached area).
                    self.damage_window(e.window);
                }
                self.dirty = true;
            }
            Event::MapNotify(e) => {
                if e.window != self.overlay {
                    if self.animations && e.event == self.root {
                        self.fading.insert(e.window, Instant::now());
                    }
                    // A mapped descendant is part of its owning top-level
                    // surface: repaint just that surface. A mapped tracked
                    // top-level likewise only needs its own repaint.
                    if let Some(top) = self.owner_of(e.window, e.event) {
                        self.damage_window(top);
                    } else {
                        // Root children are stored in `windows`, and an
                        // UnmapNotify retires their named pixmap. A later map
                        // must rebuild the root-child scene entry before the
                        // next frame, not merely repaint a buffer containing
                        // the now-missing entry.
                        self.sync_needed = true;
                        self.geometry_check_needed = true;
                        self.damage_everything();
                    }
                }
            }
            Event::UnmapNotify(e) => {
                if e.window != self.overlay {
                    // When a child widget is unmapped, repaint its owning
                    // top-level surface even though that surface's geometry
                    // did not change.
                    if let Some(top) = self.top_level.get(&e.window).copied() {
                        self.damage_window(top);
                    } else {
                        self.damage_window(e.window);
                    }
                    self.remove_window(conn, e.window);
                    self.fading.remove(&e.window);
                    self.children.retain(|&window| window != e.window);
                    self.dirty = true;
                }
            }
            Event::DestroyNotify(e) => {
                if e.window != self.overlay {
                    // Capture the ancestor before removing the child's watch;
                    // its old area is part of the parent surface's damage.
                    if let Some(top) = self.top_level.get(&e.window).copied() {
                        self.damage_window(top);
                    } else {
                        self.damage_window(e.window);
                    }
                    self.remove_window(conn, e.window);
                    self.remove_watched(conn, e.window);
                    self.fading.remove(&e.window);
                    self.children.retain(|&window| window != e.window);
                    self.dirty = true;
                }
            }
            Event::CreateNotify(e) => {
                // A new descendant (tab, side pane, ...) belongs to an
                // existing top-level surface: damage only that surface and
                // let the tree scan register its watch. Only a genuinely
                // new/unknown parent falls back to a full repaint.
                self.sync_needed = true;
                match self.owner_of(e.window, e.parent) {
                    Some(top) => self.damage_window(top),
                    None => self.damage_everything(),
                }
            }
            Event::ReparentNotify(e) => {
                // The window leaves its old parent and joins a new one;
                // both owning top-level surfaces can change pixels.
                self.sync_needed = true;
                let old_top = self.top_level.get(&e.window).copied();
                let new_top = self.owner_of(e.window, e.parent);
                match (old_top, new_top) {
                    (Some(old), Some(new)) if old == new => self.damage_window(old),
                    (Some(old), Some(new)) => {
                        self.damage_window(old);
                        self.damage_window(new);
                    }
                    (Some(old), None) | (None, Some(old)) => self.damage_window(old),
                    (None, None) => self.damage_everything(),
                }
            }
            Event::Expose(e) => {
                if e.window == self.overlay {
                    self.damage_everything();
                } else if let Some(entry) = self.windows.get(&e.window) {
                    // A tracked top-level was exposed (uncovered, mapped,
                    // client repaint pending): damage exactly the exposed
                    // rectangle, translated to root coordinates.
                    let area = Area::new(
                        i32::from(entry.x) + i32::from(entry.bw) + i32::from(e.x),
                        i32::from(entry.y) + i32::from(entry.bw) + i32::from(e.y),
                        u32::from(e.width),
                        u32::from(e.height),
                    );
                    self.add_damage(area);
                } else if let Some(top) = self.owner_of(e.window, e.window) {
                    // Descendant exposure is part of the owning surface;
                    // descendant-relative coordinates are not tracked, so
                    // damage the whole owning top-level (still scoped).
                    self.damage_window(top);
                }
                // Exposes for untracked windows are ignored: they cannot
                // change any tracked surface, and forcing a full repaint
                // for them caused needless full-screen copies.
            }
            Event::PropertyNotify(e) => {
                if e.window == self.root && self.root_pixmap_atoms.contains(&e.atom) {
                    self.load_root_background(conn);
                    self.damage_everything();
                }
                if e.atom == self.opacity_atom {
                    let opacity = read_opacity(conn, e.window, e.atom);
                    if let Some(entry) = self.windows.get_mut(&e.window) {
                        entry.opacity = opacity;
                        self.damage_window(e.window);
                        self.dirty = true;
                    }
                }
            }
            // A CRTC change can alter whether a page flip is possible even
            // when the root size does not change (mirroring, cloning).
            Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                self.choose_present_mode(conn);
                self.sync_needed = true;
                self.damage_everything();
            }
            // SelectionClear can be queued while rebuilding the compositor
            // after resume. Only the selection window owned by this instance
            // may disable it; an event for the previous, destroyed owner must
            // not tear down the freshly created compositor.
            Event::SelectionClear(e)
                if e.selection == self.cm_atom && e.owner == self.selection_window =>
            {
                tracing::warn!("another compositor took over; disabling the built-in one");
                self.shutdown(conn);
                present::set_compositor_active(false);
            }
            _ => {}
        }
    }

    /// Subtract the whole accumulated damage of `damage`. In copy mode, and
    /// while a resized window is held, the subtracted rectangles are returned
    /// so none of them is lost.
    pub(crate) fn subtract_damage(
        &self,
        conn: &RustConnection,
        damage: damage::Damage,
    ) -> Option<Vec<Rectangle>> {
        let held = self
            .damage_index
            .get(&damage)
            .and_then(|window| self.windows.get(window))
            .is_some_and(|entry| entry.held.is_some());
        if (self.copy_mode || held) && self.damage_parts != x11rb::NONE {
            if conn
                .damage_subtract(damage, x11rb::NONE, self.damage_parts)
                .is_ok()
            {
                return conn
                    .xfixes_fetch_region(self.damage_parts)
                    .ok()
                    .and_then(|cookie| cookie.reply().ok())
                    .map(|reply| reply.rectangles);
            }
            return None;
        }
        let _ = conn.damage_subtract(damage, x11rb::NONE, x11rb::NONE);
        None
    }

    /// Translate a Damage report into root coordinates and accumulate it.
    pub(crate) fn record_damage(&mut self, damage: damage::Damage, area: Rectangle) {
        let Some(&window) = self.damage_index.get(&damage) else {
            self.damage_everything();
            return;
        };
        if let Some(entry) = self.windows.get(&window) {
            // Damage areas are relative to the window interior.
            let origin_x = i32::from(entry.x) + i32::from(entry.bw);
            let origin_y = i32::from(entry.y) + i32::from(entry.bw);
            let area = Area::new(
                origin_x + i32::from(area.x),
                origin_y + i32::from(area.y),
                u32::from(area.width),
                u32::from(area.height),
            );
            self.add_damage(area);
        } else if let Some(top) = self.top_level.get(&window).copied() {
            self.damage_window(top);
        } else {
            self.damage_everything();
        }
    }

    /// Apply a stacking change reported by `ConfigureNotify` without asking
    /// the server for the child list again.
    pub(crate) fn restack_child(&mut self, window: Window, above: Window) {
        let Some(position) = self.children.iter().position(|&child| child == window) else {
            self.sync_needed = true;
            return;
        };
        let target = if above == x11rb::NONE {
            0
        } else {
            let Some(above_position) = self.children.iter().position(|&child| child == above)
            else {
                self.sync_needed = true;
                return;
            };
            above_position + 1
        };
        let window = self.children.remove(position);
        let target = if position < target {
            target - 1
        } else {
            target
        };
        self.children
            .insert(target.min(self.children.len()), window);
    }
}
