//! Compositor damage tracking: damage areas, window moves/resizes
//! and the post-resize surface refresh.

use super::*;

impl Compositor {
    /// Record that `area` (root coordinates) changed.
    pub(super) fn add_damage(&mut self, area: Area) {
        if area.x2 <= area.x1 || area.y2 <= area.y1 {
            // Zero-area damage (empty exposes/damage rects under rapid
            // updates) cannot change any pixel; do not force a frame.
            return;
        }
        self.damage_area = Some(match self.damage_area {
            Some(current) => current.union(area),
            None => area,
        });
        if !self.damage_overflow && !self.damage_rects.iter().any(|rect| rect.contains(area)) {
            // Rapid updates often re-damage the same rect (e.g. a whole
            // window per DamageNotify); a rect already covered by a queued
            // rect adds nothing, and skipping it keeps the list short so
            // small windows stay small instead of overflowing to the
            // bounding box.
            self.damage_rects.push(area);
            if self.damage_rects.len() > MAX_DAMAGE_RECTS {
                // Too fragmented to be worth a large rectangle list; the
                // bounding box still covers everything that changed.
                self.damage_overflow = true;
                self.damage_rects.clear();
            }
        }
        self.dirty = true;
    }

    /// A window moved or changed size. Repaint the whole screen: with partial
    /// repaints, some drivers left the old borders behind while a window
    /// shrank, and one full frame per geometry change costs little.
    pub(super) fn damage_geometry_change(&mut self) {
        self.damage_everything();
    }

    pub(super) fn damage_everything(&mut self) {
        let full = Area::new(0, 0, u32::from(self.width), u32::from(self.height));
        self.damage_area = Some(full);
        self.damage_rects.clear();
        self.damage_rects.push(full);
        self.damage_overflow = false;
        self.dirty = true;
    }

    /// Consume the accumulated damage, clipped to the current screen.
    pub(super) fn take_damage(&mut self) -> FrameDamage {
        let Some(area) = self.damage_area.take() else {
            self.damage_rects.clear();
            self.damage_overflow = false;
            return FrameDamage::Full;
        };
        let raw = std::mem::take(&mut self.damage_rects);
        let overflow = std::mem::replace(&mut self.damage_overflow, false);
        let Some(area) = area.clamp(self.width, self.height) else {
            return FrameDamage::OffScreen;
        };
        let mut rects = Vec::new();
        if !overflow {
            for candidate in raw {
                if let Some(clamped) = candidate.clamp(self.width, self.height) {
                    rects.push(clamped.rectangle());
                }
            }
        }
        if rects.is_empty() {
            rects.push(area.rectangle());
        }
        FrameDamage::Region(rects)
    }

    /// Damage the on-screen rectangle of a top-level window, or everything
    /// when the window is not tracked.
    pub(super) fn damage_window(&mut self, window: Window) {
        match self.windows.get(&window).map(WindowEntry::paint_area) {
            Some(area) => self.add_damage(area),
            None => self.damage_everything(),
        }
    }

    /// Build an XFixes region for a Present copy update, or `NONE` for the
    /// whole pixmap. The region is created only for partial damage.
    pub(super) fn make_update_region(
        &self,
        conn: &RustConnection,
        rects: &[Rectangle],
        covers_full: bool,
    ) -> Region {
        if !self.xfixes || covers_full {
            return x11rb::NONE;
        }
        let Ok(id) = conn.generate_id() else {
            return x11rb::NONE;
        };
        match conn.xfixes_create_region(id, rects) {
            Ok(_) => id,
            Err(_) => x11rb::NONE,
        }
    }

    /// True when another frame can be submitted without waiting for Present.
    /// True while a resized window still shows its old contents. Interactive
    /// resizes wait for this, so they advance at the client's redraw rate.
    pub fn resize_pending(&self) -> bool {
        self.active && self.windows.values().any(|entry| entry.held.is_some())
    }

    /// The client drew in a held window: show it once the drawing pauses.
    pub(super) fn note_redraw(
        &mut self,
        conn: &RustConnection,
        window: Window,
        sequence: u16,
        rects: &[Rectangle],
    ) {
        let Some(entry) = self.windows.get_mut(&window) else {
            return;
        };
        let size = (entry.w, entry.h);
        let Some(hold) = entry.held.as_mut() else {
            return;
        };
        if (sequence.wrapping_sub(hold.after) as i16) < 0
            || only_in_child(conn, window, size, rects)
        {
            return;
        }
        let now = Instant::now();
        if !hold.drawn {
            hold.drawn = true;
            hold.deadline = hold.deadline.min(now + REDRAW_LIMIT);
        }
        hold.until = hold.deadline.min(now + REDRAW_QUIET);
    }

    /// Switch to the new surface of every held window matching `done`.
    pub(super) fn end_holds(&mut self, conn: &RustConnection, done: impl Fn(Window, Hold) -> bool) {
        let ended: Vec<Window> = self
            .windows
            .iter()
            .filter(|(&window, entry)| entry.held.is_some_and(|hold| done(window, hold)))
            .map(|(&window, _)| window)
            .collect();
        for window in ended {
            if let Some(entry) = self.windows.get_mut(&window) {
                release_surface(conn, entry);
                self.damage_geometry_change();
            }
            self.damage_window(window);
            self.dirty = true;
        }
    }

    pub fn ready(&self) -> bool {
        self.active
            && self.msc_ready
            && self.pending_serial.is_none()
            && if let Some(index) = self.copy_buffer.filter(|_| self.copy_mode) {
                !self.buffers[index].in_use
            } else {
                self.buffers.iter().any(|buffer| !buffer.in_use)
            }
    }

    /// Ask for a frame after something changed. Safe to call at any time.
    pub fn mark_dirty(&mut self) {
        if self.active {
            self.damage_everything();
        }
    }

    /// Mark one managed window as changed. Descendant windows are mapped to
    /// their top-level Composite owner; unknown windows fall back to a full
    /// repaint because their cached bounds are not reliable yet.
    pub fn mark_window_dirty(&mut self, window: Window) {
        if !self.active {
            return;
        }
        let owner = self.top_level.get(&window).copied().unwrap_or(window);
        self.damage_window(owner);
    }

    /// Update the cached position of a window that the WM just moved.
    pub fn move_window(&mut self, window: Window, x: i32, y: i32) {
        if !self.active {
            return;
        }
        if let Some(entry) = self.windows.get_mut(&window) {
            entry.x = clamp_i16(i64::from(x));
            entry.y = clamp_i16(i64::from(y));
            self.damage_geometry_change();
        }
        self.geometry_check_needed = true;
        self.dirty = true;
    }

    /// Update the cached size of a window that the WM just resized and drop
    /// the now-stale named pixmap.
    pub fn resize_window(
        &mut self,
        conn: &RustConnection,
        window: Window,
        w: u16,
        h: u16,
        bw: u16,
    ) {
        if !self.active {
            return;
        }
        let damage = self
            .damage_index
            .iter()
            .find_map(|(&damage, &owner)| (owner == window).then_some(damage));
        if let Some(entry) = self.windows.get_mut(&window) {
            if entry.w != w || entry.h != h || entry.bw != bw {
                entry.w = w;
                entry.h = h;
                entry.bw = bw;
                // The new backing pixmap is blank until the client redraws,
                // so keep showing the old one. Resetting the damage object
                // makes that redraw announce itself.
                let reset = damage
                    .filter(|_| entry.picture.is_some())
                    .and_then(|damage| conn.damage_subtract(damage, x11rb::NONE, x11rb::NONE).ok());
                match reset {
                    Some(cookie) => {
                        let deadline = Instant::now() + RESIZE_HOLD;
                        let (x, y) = entry.shown_origin();
                        entry.held = Some(Hold {
                            x,
                            y,
                            until: deadline,
                            deadline,
                            drawn: false,
                            after: cookie.sequence_number() as u16,
                        });
                    }
                    None => release_surface(conn, entry),
                }
                self.damage_geometry_change();
                self.begin_settle(window);
            }
        }
        self.geometry_check_needed = true;
        self.dirty = true;
    }

    /// Schedule a small number of follow-up surface refreshes after a resize.
    /// This only re-names the Composite pixmap; it does not clear the client
    /// window (which would flash its background colour until the client
    /// repaints) or force full-screen copies — the resize already damaged
    /// the old∪new extent, and each settle step re-damages just this window
    /// so a late client repaint replaces any stale texels.
    pub(super) fn begin_settle(&mut self, window: Window) {
        let now = Instant::now();
        let first = now + RESIZE_SETTLE_STEPS[0];
        match self.settling.get_mut(&window) {
            Some((due, _step)) => {
                if *due > first {
                    *due = first;
                }
            }
            None => {
                self.settling.insert(window, (first, 0));
            }
        }
    }

    /// How long the event loop may sleep before the compositor needs to run:
    /// a settle refresh, a Present watchdog, or a pending rebuild. Without
    /// this an idle desktop never wakes to notice a stuck frame.
    pub fn wake_timeout(&self) -> Option<Duration> {
        if self.failed {
            return Some(Duration::ZERO);
        }
        if !self.active {
            return None;
        }
        // The watchdogs compare with `>`, so wake just past the limit.
        let limit = PENDING_FRAME_TIMEOUT + Duration::from_millis(1);
        let watchdog = self
            .pending_since
            .or(self.starved_since)
            .or_else(|| (!self.msc_ready).then_some(self.started))
            .map(|since| limit.saturating_sub(since.elapsed()));
        let hold = self
            .windows
            .values()
            .filter_map(|entry| entry.held)
            .map(|hold| hold.until.saturating_duration_since(Instant::now()))
            .min();
        let unredirect = self
            .covered_since
            .filter(|_| !self.unredirected && self.pending_serial.is_none())
            .map(|since| UNREDIRECT_DELAY.saturating_sub(since.elapsed()));
        let fade = self.fade_timeout();
        [self.settle_timeout(), watchdog, hold, unredirect, fade]
            .into_iter()
            .flatten()
            .min()
    }

    /// How long until the next settle refresh is due.
    fn settle_timeout(&self) -> Option<Duration> {
        if !self.active {
            return None;
        }
        let now = Instant::now();
        self.settling
            .values()
            .map(|(due, _)| due.saturating_duration_since(now))
            .min()
    }

    /// Re-name a resized top-level surface a few times while client rendering
    /// settles. Geometry itself is always reconciled from the X server before
    /// a frame is composed.
    pub(super) fn run_settle(&mut self, conn: &RustConnection) {
        if self.settling.is_empty() {
            return;
        }
        let now = Instant::now();
        let due: Vec<Window> = self
            .settling
            .iter()
            .filter(|(_, (when, _))| *when <= now)
            .map(|(&window, _)| window)
            .collect();
        for window in due {
            let Some((_, step)) = self.settling.remove(&window) else {
                continue;
            };
            if !self.windows.contains_key(&window) {
                continue;
            }
            if let Some(entry) = self.windows.get_mut(&window) {
                if entry.held.is_none() {
                    release_surface(conn, entry);
                }
            }
            self.damage_window(window);
            self.dirty = true;

            let next = match RESIZE_SETTLE_STEPS.get(step + 1) {
                Some(gap) => Some((now + *gap, step + 1)),
                None if step + 1 == RESIZE_SETTLE_STEPS.len() => {
                    Some((now + SETTLE_FINAL_DELAY, step + 1))
                }
                None => None,
            };
            if let Some(next) = next {
                self.settling.insert(window, next);
            }
        }
    }
}

/// True when everything drawn lies inside one embedded child, such as a video
/// surface. That says nothing about the window around it, which may still be
/// blank. A child covering nearly the whole window is the content itself
/// (terminals and several toolkits draw that way) and does not count.
fn only_in_child(
    conn: &RustConnection,
    window: Window,
    (width, height): (u16, u16),
    rects: &[Rectangle],
) -> bool {
    let Some(tree) = conn.query_tree(window).ok().and_then(|c| c.reply().ok()) else {
        return false;
    };
    let whole = u64::from(width) * u64::from(height);
    tree.children.iter().any(|&child| {
        let viewable = conn
            .get_window_attributes(child)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|a| {
                a.map_state == MapState::VIEWABLE && a.class == WindowClass::INPUT_OUTPUT
            });
        if !viewable {
            return false;
        }
        let Some(g) = conn.get_geometry(child).ok().and_then(|c| c.reply().ok()) else {
            return false;
        };
        let outer = |v: u16| i32::from(v) + 2 * i32::from(g.border_width);
        let (left, top) = (i32::from(g.x), i32::from(g.y));
        let (right, bottom) = (left + outer(g.width), top + outer(g.height));
        u64::from(g.width) * u64::from(g.height) * 10 < whole * 9
            && rects.iter().all(|r| {
                let (x, y) = (i32::from(r.x), i32::from(r.y));
                x >= left
                    && y >= top
                    && x + i32::from(r.width) <= right
                    && y + i32::from(r.height) <= bottom
            })
    })
}
