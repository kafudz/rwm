//! Interactive move/resize drag loops. Split from `wm.rs`; same `Wm` inherent impl.

use super::*;
use crate::util::clamp_u16;
use x11rb::protocol::xproto::{CreateGCAux, Gravity, ImageFormat, Rectangle};

/// Smallest width or height a mouse resize produces.
const MIN_RESIZE: u32 = 32;
/// How close an edge must come to the work area to stick to it, at 96 DPI.
const SNAP_DISTANCE: u32 = 12;

/// The corner a resize drags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Corner {
    left: bool,
    top: bool,
}

impl Corner {
    /// Glyph in the X cursor font.
    fn cursor_glyph(self) -> u16 {
        match (self.left, self.top) {
            (true, true) => 134,
            (false, true) => 136,
            (true, false) => 12,
            (false, false) => 14,
        }
    }

    /// `start` resized to `w`×`h` with the opposite corner unmoved.
    fn anchored(self, start: Rect, w: u32, h: u32) -> Rect {
        let x = if self.left {
            start.x + start.w as i32 - w as i32
        } else {
            start.x
        };
        let y = if self.top {
            start.y + start.h as i32 - h as i32
        } else {
            start.y
        };
        Rect::new(x, y, w, h)
    }
}

struct Limits {
    min: (u32, u32),
    /// Zero means unlimited.
    max: (u32, u32),
    area: Rect,
    snap: i32,
    border: u32,
}

/// One dimension of a resize. `start` and `len` describe the window without
/// its border; `lead` is set when the left or top edge is the one moving.
fn resize_axis(
    (start, len): (i32, u32),
    lead: bool,
    delta: i32,
    (min, max): (u32, u32),
    (area_start, area_len): (i32, u32),
    snap: i32,
    border: u32,
) -> u32 {
    let delta = if lead {
        -i64::from(delta)
    } else {
        i64::from(delta)
    };
    let mut size = i64::from(len) + delta;
    let border = i64::from(border) * 2;
    // The size at which the moving edge meets the edge of the work area.
    let fit = if lead {
        i64::from(start) + i64::from(len) - i64::from(area_start)
    } else {
        i64::from(area_start) + i64::from(area_len) - i64::from(start) - border
    };
    if (size - fit).abs() <= i64::from(snap) {
        size = fit;
    }
    if max >= min {
        size = size.min(i64::from(max));
    }
    size.clamp(i64::from(min), i64::from(u16::MAX)) as u32
}

fn resize_rect(start: Rect, corner: Corner, delta: (i32, i32), limits: &Limits) -> Rect {
    let area = limits.area;
    let w = resize_axis(
        (start.x, start.w),
        corner.left,
        delta.0,
        (limits.min.0, limits.max.0),
        (area.x, area.w),
        limits.snap,
        limits.border,
    );
    let h = resize_axis(
        (start.y, start.h),
        corner.top,
        delta.1,
        (limits.min.1, limits.max.1),
        (area.y, area.h),
        limits.snap,
        limits.border,
    );
    corner.anchored(start, w, h)
}

fn intersection(a: Rect, b: Rect) -> Rect {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let right = (a.x + a.w as i32).min(b.x + b.w as i32);
    let bottom = (a.y + a.h as i32).min(b.y + b.h as i32);
    Rect::new(x, y, (right - x).max(0) as u32, (bottom - y).max(0) as u32)
}

/// The parts of a `new`-sized window that `old` (x, y, width, height, in the
/// new window's coordinates) does not cover, as up to four strips.
fn grown_area(old: (i32, i32, u32, u32), new: (u32, u32)) -> Vec<Rectangle> {
    let (nw, nh) = (i64::from(new.0), i64::from(new.1));
    let (ox, oy) = (i64::from(old.0), i64::from(old.1));
    let x0 = ox.clamp(0, nw);
    let x1 = (ox + i64::from(old.2)).clamp(0, nw);
    let y0 = oy.clamp(0, nh);
    let y1 = (oy + i64::from(old.3)).clamp(0, nh);
    [
        (0, 0, nw, y0),
        (0, y1, nw, nh - y1),
        (0, y0, x0, y1 - y0),
        (x1, y0, nw - x1, y1 - y0),
    ]
    .into_iter()
    .filter(|&(_, _, w, h)| w > 0 && h > 0)
    .map(|(x, y, w, h)| Rectangle {
        x: crate::util::clamp_i16(x),
        y: crate::util::clamp_i16(y),
        width: clamp_u16(w),
        height: clamp_u16(h),
    })
    .collect()
}

/// Paint the newly added parts of a resized window with `fill`.
///
/// A client without a window background (mpv and most toolkits) leaves those
/// parts as they were on screen: the old border and the wallpaper, which pile
/// up into a trail until the client redraws. Setting a background on the
/// client would instead make it flash on every resize.
fn clear_grown_area(
    conn: &impl Connection,
    win: Window,
    old: (i32, i32, u32, u32),
    new: (u32, u32),
    fill: u32,
) {
    let strips = grown_area(old, new);
    if strips.is_empty() {
        return;
    }
    let Ok(gc) = conn.generate_id() else {
        return;
    };
    let values = CreateGCAux::new().foreground(fill).graphics_exposures(0);
    if conn.create_gc(gc, win, &values).is_ok() {
        conn.poly_fill_rectangle(win, gc, &strips).ok();
        conn.free_gc(gc).ok();
    }
}

/// State shared by the move and resize drags, captured before the grab.
struct DragSession {
    key: usize,
    win: Window,
    start: Rect,
    px: i32,
    py: i32,
    floating: bool,
}

impl Wm {
    pub(crate) fn move_mouse(&mut self) {
        let Some(session) = self.begin_drag() else {
            return;
        };
        self.drag_loop(
            &session,
            (session.start.x, session.start.y),
            |wm, s, e| {
                let Some(c) = wm.clients.get_mut(s.key) else {
                    return false;
                };
                let x = crate::util::sat_i32(s.start.x as i64 + (e.root_x as i64 - s.px as i64));
                let y = crate::util::sat_i32(s.start.y as i64 + (e.root_y as i64 - s.py as i64));
                if x != c.geom.x || y != c.geom.y {
                    c.geom.x = x;
                    c.geom.y = y;
                    if s.floating {
                        c.remember_floating_geom();
                    }
                }
                true
            },
            |wm, s| wm.clients.get(s.key).map(|c| (c.geom.x, c.geom.y)),
            |wm, s, desired| {
                wm.conn
                    .configure_window(s.win, &ConfigureWindowAux::new().x(desired.0).y(desired.1))
                    .ok();
                if let Some(compositor) = wm.compositor.as_mut() {
                    compositor.move_window(s.win, desired.0, desired.1);
                }
            },
        );
        self.finish_drag(&session);
    }

    /// Resize the focused window from whichever corner is nearest the
    /// pointer; the opposite corner stays put. Edges snap to the work area.
    pub(crate) fn resize_mouse(&mut self) {
        let Some(session) = self.begin_drag() else {
            return;
        };
        let start = session.start;
        let corner = Corner {
            left: i64::from(session.px) < i64::from(start.x) + i64::from(start.w / 2),
            top: i64::from(session.py) < i64::from(start.y) + i64::from(start.h / 2),
        };
        self.set_resize_cursor(corner);
        let hints = self.clients[session.key].hints;
        // Keep the real X border for the whole drag.
        let border = self.clients[session.key].border_width;
        let limits = Limits {
            min: (hints.min_w.max(MIN_RESIZE), hints.min_h.max(MIN_RESIZE)),
            max: (hints.max_w, hints.max_h),
            area: self
                .monitors
                .get(self.clients[session.key].monitor)
                .map_or(self.screen_rect, |m| m.geometry),
            snap: self.bar.scaled_px(SNAP_DISTANCE) as i32,
            border: u32::from(border),
        };
        let mut shown = start;
        // A client with ForgetGravity loses all its contents on every resize
        // and is asked to redraw everything.
        let forgets = self
            .conn
            .get_window_attributes(session.win)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|a| a.bit_gravity == Gravity::BIT_FORGET);
        // Newly added parts take the colour found near the window's corner, so a
        // terminal or light application does not show black while redrawing.
        let fill = self.corner_pixel(session.win, start);
        // The area every size of this drag has covered.
        let mut floor = start;
        self.drag_loop(
            &session,
            start,
            |wm, s, e| {
                let Some(c) = wm.clients.get_mut(s.key) else {
                    return false;
                };
                let delta = (i32::from(e.root_x) - s.px, i32::from(e.root_y) - s.py);
                let mut rect = resize_rect(s.start, corner, delta, &limits);
                if wm.config.resize_hints {
                    let hinted = hints.apply(rect, true, wm.bar.height);
                    rect = corner.anchored(s.start, hinted.w, hinted.h);
                }
                if rect != c.geom {
                    c.geom = rect;
                    if s.floating {
                        c.remember_floating_geom();
                    }
                }
                true
            },
            |wm, s| wm.clients.get(s.key).map(|c| c.geom),
            move |wm, s, rect: Rect| {
                wm.conn
                    .configure_window(
                        s.win,
                        &ConfigureWindowAux::new()
                            .x(rect.x)
                            .y(rect.y)
                            .width(rect.w)
                            .height(rect.h),
                    )
                    .ok();
                // A client that forgets leaves the pixels where they are on
                // screen; one that does not moves them with the window. A
                // redirected forgetful one may also be several steps behind,
                // while the compositor holds the old image.
                let redirected = wm.compositor.as_ref().is_some_and(|c| c.is_compositing());
                let drawn = if forgets {
                    let kept = if redirected { floor } else { shown };
                    (kept.x - rect.x, kept.y - rect.y, kept.w, kept.h)
                } else {
                    (0, 0, shown.w, shown.h)
                };
                // Before the compositor's damage reset below, so that this is
                // not taken for the client's own redraw.
                clear_grown_area(&wm.conn, s.win, drawn, (rect.w, rect.h), fill);
                floor = intersection(floor, rect);
                shown = rect;
                if let Some(compositor) = wm.compositor.as_mut() {
                    // Size first: it remembers where the old image was.
                    compositor.resize_window(
                        &wm.conn,
                        s.win,
                        clamp_u16(i64::from(rect.w)),
                        clamp_u16(i64::from(rect.h)),
                        border,
                    );
                    compositor.move_window(s.win, rect.x, rect.y);
                }
            },
        );
        self.finish_drag(&session);
    }

    /// A pixel just inside the bottom-right corner of `win`, or black.
    fn corner_pixel(&self, win: Window, size: Rect) -> u32 {
        let x = i16::try_from(size.w.saturating_sub(3)).unwrap_or(0);
        let y = i16::try_from(size.h.saturating_sub(3)).unwrap_or(0);
        self.conn
            .get_image(ImageFormat::Z_PIXMAP, win, x, y, 1, 1, u32::MAX)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|image| image.data.get(..4)?.try_into().ok())
            .map_or(0, u32::from_le_bytes)
    }

    /// Show which corner is being dragged. Failure keeps the old cursor.
    fn set_resize_cursor(&self, corner: Corner) {
        let (Ok(font), Ok(cursor)) = (self.conn.generate_id(), self.conn.generate_id()) else {
            return;
        };
        if self.conn.open_font(font, b"cursor").is_err() {
            return;
        }
        let glyph = corner.cursor_glyph();
        let created = self.conn.create_glyph_cursor(
            cursor,
            font,
            font,
            glyph,
            glyph + 1,
            0,
            0,
            0,
            0xffff,
            0xffff,
            0xffff,
        );
        if created.is_ok() {
            self.conn
                .change_active_pointer_grab(
                    cursor,
                    x11rb::CURRENT_TIME,
                    EventMask::BUTTON_MOTION | EventMask::BUTTON_RELEASE,
                )
                .ok();
            // The grab keeps its own reference.
            self.conn.free_cursor(cursor).ok();
        }
        self.conn.close_font(font).ok();
    }

    /// Common drag prologue: focused client, pointer position, fullscreen
    /// exit, floating determination, and the pointer grab. `None` (no
    /// client, no pointer reply, failed grab) must not enter the loop: a
    /// failed grab means no ButtonRelease would ever arrive and the WM
    /// would hang.
    fn begin_drag(&mut self) -> Option<DragSession> {
        let key = self.focused_client()?;
        let (win, mut start, mon_idx) = {
            let c = &self.clients[key];
            (c.window, c.geom, c.monitor)
        };
        let ptr = self
            .conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())?;
        if self.clients[key].is_fullscreen {
            self.set_fullscreen(key, false);
            if let Some(c) = self.clients.get(key) {
                start = c.geom;
            }
        }
        let floating = self.clients[key].is_floating
            || self.monitors[mon_idx].layout() == LayoutKind::Floating;
        let grabbed = self
            .conn
            .grab_pointer(
                false,
                win,
                EventMask::BUTTON_MOTION | EventMask::BUTTON_RELEASE,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                self.root,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        if !grabbed {
            return None;
        }
        Some(DragSession {
            key,
            win,
            start,
            px: ptr.root_x as i32,
            py: ptr.root_y as i32,
            floating,
        })
    }

    /// Shared drag loop: coalesce queued motion events, let `update`
    /// rewrite the client geometry, then pace real X window changes
    /// (compositor Present completions, or the refresh-rate cap without
    /// one). `desired_of` reads the current target geometry and `apply`
    /// pushes it to the server; the final position is applied on release
    /// even if a frame was still in flight.
    fn drag_loop<T, U, D, A>(
        &mut self,
        session: &DragSession,
        initial_applied: T,
        mut update: U,
        desired_of: D,
        mut apply: A,
    ) where
        U: FnMut(&mut Wm, &DragSession, &x11rb::protocol::xproto::MotionNotifyEvent) -> bool,
        T: Copy + PartialEq,
        D: Fn(&Wm, &DragSession) -> Option<T>,
        A: FnMut(&mut Wm, &DragSession, T),
    {
        let frame_interval = Some(mouse_frame_interval(self.config.refresh_rate));
        let mut last_frame = Instant::now();
        let mut applied = initial_applied;
        let mut released = false;
        while !released {
            let Ok(first) = self.next_drag_event() else {
                break;
            };
            let mut motion = None;
            let mut next = Some(first);
            while let Some(evt) = next.take() {
                self.check_for_resume();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.observe(&self.conn, &evt);
                }
                match evt {
                    x11rb::protocol::Event::MotionNotify(e) => motion = Some(e),
                    x11rb::protocol::Event::ButtonRelease(_) => released = true,
                    other => self.deferred_events.push_back(other),
                }
                if released {
                    break;
                }
                next = self.conn.poll_for_event().ok().flatten();
            }
            if let Some(e) = motion {
                if !update(self, session, &e) {
                    break;
                }
            }
            let Some(desired) = desired_of(self, session) else {
                break;
            };
            // Wait for the compositor to accept another frame before moving
            // the real window. With a compositor, Present completion is the
            // pacing clock and no wall-clock sleep is needed. Without one, the
            // refresh-rate cap still protects direct rendering.
            let compositor_active = self
                .compositor
                .as_ref()
                .is_some_and(Compositor::is_compositing);
            let ready = !compositor_active
                || self
                    .compositor
                    .as_ref()
                    .is_some_and(|c| c.ready() && !c.resize_pending());
            if ready && desired != applied {
                apply(self, session, desired);
                applied = desired;
            }
            self.present_compositor();
            let _ = self.conn.flush();
            if !released && !compositor_active {
                pace_mouse_frame(frame_interval, &mut last_frame);
            }
        }

        // Apply the final geometry even if a frame was still in flight when
        // the button was released.
        if let Some(desired) = desired_of(self, session) {
            if desired != applied {
                apply(self, session, desired);
            }
        }
    }

    /// Wait for the next event of a drag. While a resized window is held,
    /// keep the compositor running so the hold can expire even if the
    /// pointer has stopped. Otherwise still wake periodically: a drag can
    /// stay idle across suspend/resume, and recovery must not wait for an
    /// unrelated pointer event that never comes.
    fn next_drag_event(&mut self) -> Result<x11rb::protocol::Event> {
        loop {
            if let Some(event) = self.conn.poll_for_event()? {
                return Ok(event);
            }
            let wake = if self
                .compositor
                .as_ref()
                .is_some_and(Compositor::resize_pending)
            {
                Duration::from_millis(2)
            } else {
                RESUME_CHECK_INTERVAL
            };
            let wake = timespec_from_duration(wake);
            let mut fds = [PollFd::new(self.conn.stream(), PollFlags::IN)];
            loop {
                match poll(&mut fds, Some(&wake)) {
                    Ok(_) => break,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            self.check_for_resume();
            self.present_compositor();
            let _ = self.conn.flush();
        }
    }

    fn finish_drag(&mut self, session: &DragSession) {
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
        // ICCCM: tell the client its final geometry.
        self.send_configure_notify(session.key);
        self.present_compositor();
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod resize_tests {
    use super::*;

    fn rects(old: (i32, i32, u32, u32), new: (u32, u32)) -> Vec<(i16, i16, u16, u16)> {
        grown_area(old, new)
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect()
    }

    #[test]
    fn growing_covers_only_the_added_strips() {
        assert_eq!(
            rects((0, 0, 100, 80), (130, 90)),
            [(0, 80, 130, 10), (100, 0, 30, 80)]
        );
        // Grown to the left and upward.
        assert_eq!(
            rects((30, 10, 100, 80), (130, 90)),
            [(0, 0, 130, 10), (0, 10, 30, 80)]
        );
        assert!(rects((0, 0, 100, 80), (60, 40)).is_empty());
        assert!(rects((-20, -10, 100, 80), (60, 40)).is_empty());
    }

    const LIMITS: Limits = Limits {
        min: (50, 40),
        max: (0, 0),
        area: Rect {
            x: 0,
            y: 20,
            w: 1000,
            h: 780,
        },
        snap: 12,
        border: 1,
    };

    fn drag(left: bool, top: bool, dx: i32, dy: i32) -> (i32, i32, u32, u32) {
        let start = Rect::new(100, 100, 400, 300);
        let r = resize_rect(start, Corner { left, top }, (dx, dy), &LIMITS);
        (r.x, r.y, r.w, r.h)
    }

    #[test]
    fn the_opposite_corner_stays_put() {
        assert_eq!(drag(false, false, 50, 20), (100, 100, 450, 320));
        assert_eq!(drag(true, true, -50, -20), (50, 80, 450, 320));
        assert_eq!(drag(true, false, 30, 10), (130, 100, 370, 310));
    }

    #[test]
    fn sizes_are_limited_and_edges_snap() {
        assert_eq!(drag(true, true, 900, 900), (450, 360, 50, 40));
        // Right edge 8 px short of the screen edge sticks to it.
        assert_eq!(drag(false, false, 490, 0), (100, 100, 898, 300));
        // Left and top edges stick to the work area.
        assert_eq!(drag(true, true, -93, -72), (0, 20, 500, 380));
    }
}
