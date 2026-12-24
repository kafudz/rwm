//! Compositor damage tracking: damage areas, window moves/resizes
//! and the post-resize settle repaint.

use super::*;

impl Compositor {
    /// Record that `area` (root coordinates) changed.
    pub(super) fn add_damage(&mut self, area: Area) {
        self.damage_area = Some(match self.damage_area {
            Some(current) => current.union(area),
            None => area,
        });
        if !self.damage_overflow {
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
        FrameDamage::Region(area, rects)
    }

    /// Damage the on-screen rectangle of a top-level window, or everything
    /// when the window is not tracked.
    pub(super) fn damage_window(&mut self, window: Window) {
        match self.windows.get(&window).map(WindowEntry::outer_area) {
            Some(area) => self.add_damage(area),
            None => self.damage_everything(),
        }
    }

    /// The WM redrew `window` (a bar): repaint just that window.
    pub fn mark_window_dirty(&mut self, window: Window) {
        if self.active {
            self.damage_window(window);
        }
    }

    /// Build an XFixes region for a Present update, or `NONE` for the whole
    /// pixmap.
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

    /// Update the cached position of a window that the WM just moved.
    pub fn move_window(&mut self, window: Window, x: i32, y: i32) {
        if !self.active {
            return;
        }
        if let Some(entry) = self.windows.get_mut(&window) {
            let old = entry.outer_area();
            entry.x = clamp_i16(i64::from(x));
            entry.y = clamp_i16(i64::from(y));
            let new = entry.outer_area();
            self.add_damage(old.union(new));
        }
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
        if let Some(entry) = self.windows.get_mut(&window) {
            if entry.w != w || entry.h != h || entry.bw != bw {
                let old = entry.outer_area();
                entry.w = w;
                entry.h = h;
                entry.bw = bw;
                release_surface(conn, entry);
                let new = entry.outer_area();
                self.add_damage(old.union(new));
                self.begin_settle(window);
            }
        }
        self.dirty = true;
    }

    /// In copy mode only the damaged rectangles reach the screen. Some
    /// drivers leave stale pixels (old borders, strips of the old
    /// window) behind such partial updates while a window changes size,
    /// so copy the whole frame then, including the settle repaints after
    /// the resize ends.
    fn repaint_all_if_copying(&mut self) {
        if self.copy_mode {
            self.damage_everything();
        }
    }

    /// Schedule the follow-up repaints for a window whose size just changed.
    pub(super) fn begin_settle(&mut self, window: Window) {
        self.repaint_all_if_copying();
        let now = Instant::now();
        let first = now + RESIZE_SETTLE_STEPS[0];
        match self.settling.get_mut(&window) {
            Some((due, _step)) => {
                // Keep the existing repair sequence progressing during a
                // continuous drag; resetting to step 0 on every motion would
                // prevent the later Expose step from ever firing. Just make
                // sure a repair is due soon.
                if *due > first {
                    *due = first;
                }
            }
            None => {
                self.settling.insert(window, (first, 0));
            }
        }
    }

    /// How long the event loop may sleep before a settle repaint is due.
    pub fn settle_timeout(&self) -> Option<Duration> {
        if !self.active {
            return None;
        }
        let now = Instant::now();
        self.settling
            .values()
            .map(|(due, _)| due.saturating_duration_since(now))
            .min()
    }

    /// Re-name and repaint every window whose settle step is due.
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
                // Drop the named pixmap too: a surface taken mid-resize may be
                // an intermediate size the server has since replaced.
                release_surface(conn, entry);
                if let Err(error) = forget_contents_on_resize(conn, window) {
                    tracing::debug!(
                        window = window,
                        error = %error,
                        "could not restore Forget bit gravity during resize settle"
                    );
                }
                // Repainting what the client left in its pixmap cannot fix a
                // strip the client never drew (the padding beside a terminal's
                // cell grid, say): the stale pixels live in the window itself.
                // Ask the client to redraw everything with a synthetic Expose,
                // the same request a non-composited server makes for newly
                // exposed area. It changes no pixels by itself.
                if step >= 1 {
                    let event = ExposeEvent {
                        response_type: EXPOSE_EVENT,
                        sequence: 0,
                        window,
                        x: 0,
                        y: 0,
                        width: entry.w,
                        height: entry.h,
                        count: 0,
                    };
                    let _ = conn.send_event(false, window, EventMask::EXPOSURE, event);
                }
            }
            self.damage_window(window);
            self.repaint_all_if_copying();
            self.dirty = true;
            // Schedule the next repair, or — after the last timed step —
            // one final full-window pass once the Expose-driven repaint
            // has had time to land, so a late-repainting client cannot
            // leave stale texels behind in copy mode.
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
