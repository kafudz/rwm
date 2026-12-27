//! Interactive move/resize drag loops. Split from `wm.rs`; same `Wm` inherent impl.

use super::*;
use crate::util::clamp_u16;
use x11rb::errors::ConnectionError;
use x11rb::protocol::xproto::{CreateGCAux, Gravity, Rectangle};

/// The parts of a window that growing from `old` to `new` adds: the strip to
/// the right and the strip below, without overlap.
fn grown_area(old: (u32, u32), new: (u32, u32)) -> Vec<Rectangle> {
    let mut strips = Vec::with_capacity(2);
    let mut push = |x: u32, y: u32, width: u32, height: u32| {
        if width > 0 && height > 0 {
            strips.push(Rectangle {
                x: x.min(i16::MAX as u32) as i16,
                y: y.min(i16::MAX as u32) as i16,
                width: clamp_u16(width as i64),
                height: clamp_u16(height as i64),
            });
        }
    };
    push(old.0, 0, new.0.saturating_sub(old.0), new.1);
    push(0, old.1, old.0.min(new.0), new.1.saturating_sub(old.1));
    strips
}

/// Paint the newly added parts of a resized window black.
///
/// A client without a window background (mpv and most toolkits) leaves those
/// parts as they were on screen: the old border and the wallpaper, which pile
/// up into a trail until the client redraws. Setting a background on the
/// client would instead make it flash on every resize.
fn clear_grown_area(conn: &impl Connection, win: Window, old: (u32, u32), new: (u32, u32)) {
    let strips = grown_area(old, new);
    if strips.is_empty() {
        return;
    }
    let Ok(gc) = conn.generate_id() else {
        return;
    };
    let values = CreateGCAux::new().foreground(0).graphics_exposures(0);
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

    pub(crate) fn resize_mouse(&mut self) {
        let Some(session) = self.begin_drag() else {
            return;
        };
        let hints = self.clients[session.key].hints;
        // Keep the real X border for the whole drag.
        let border = self.clients[session.key].border_width;
        let mut shown = (session.start.w, session.start.h);
        // A client with ForgetGravity loses all its contents on every resize
        // and is asked to redraw everything.
        let forgets = self
            .conn
            .get_window_attributes(session.win)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|a| a.bit_gravity == Gravity::BIT_FORGET);
        // The smallest width and height seen during this drag.
        let mut floor = shown;
        self.drag_loop(
            &session,
            (session.start.w as i32, session.start.h as i32),
            |wm, s, e| {
                let Some(c) = wm.clients.get_mut(s.key) else {
                    return false;
                };
                let w = crate::util::sat_i32(s.start.w as i64 + (e.root_x as i64 - s.px as i64))
                    .max(1) as u32;
                let h = crate::util::sat_i32(s.start.h as i64 + (e.root_y as i64 - s.py as i64))
                    .max(1) as u32;
                let proposed = Rect::new(s.start.x, s.start.y, w, h);
                let rect = if wm.config.resize_hints {
                    hints.apply(proposed, true, wm.bar.height)
                } else {
                    proposed
                };
                if rect.w != c.geom.w || rect.h != c.geom.h {
                    c.geom.w = rect.w;
                    c.geom.h = rect.h;
                    if s.floating {
                        c.remember_floating_geom();
                    }
                }
                true
            },
            |wm, s| {
                wm.clients
                    .get(s.key)
                    .map(|c| (c.geom.w as i32, c.geom.h as i32))
            },
            move |wm, s, desired| {
                let size = (desired.0.max(0) as u32, desired.1.max(0) as u32);
                wm.conn
                    .configure_window(
                        s.win,
                        &ConfigureWindowAux::new().width(size.0).height(size.1),
                    )
                    .ok();
                // A redirected client that forgets may still be several steps
                // behind, with stale pixels everywhere beyond the smallest
                // size. The compositor holds the old image meanwhile.
                let redirected = wm.compositor.as_ref().is_some_and(|c| c.is_compositing());
                let drawn = if forgets && redirected { floor } else { shown };
                // Before the compositor's damage reset below, so that this is
                // not taken for the client's own redraw.
                clear_grown_area(&wm.conn, s.win, drawn, size);
                floor = (floor.0.min(size.0), floor.1.min(size.1));
                shown = size;
                if let Some(compositor) = wm.compositor.as_mut() {
                    compositor.resize_window(
                        &wm.conn,
                        s.win,
                        clamp_u16(desired.0.max(0) as i64),
                        clamp_u16(desired.1.max(0) as i64),
                        border,
                    );
                }
            },
        );
        self.finish_drag(&session);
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
    fn drag_loop<U, D, A>(
        &mut self,
        session: &DragSession,
        initial_applied: (i32, i32),
        mut update: U,
        desired_of: D,
        mut apply: A,
    ) where
        U: FnMut(&mut Wm, &DragSession, &x11rb::protocol::xproto::MotionNotifyEvent) -> bool,
        D: Fn(&Wm, &DragSession) -> Option<(i32, i32)>,
        A: FnMut(&mut Wm, &DragSession, (i32, i32)),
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
    /// pointer has stopped.
    fn next_drag_event(&mut self) -> Result<x11rb::protocol::Event, ConnectionError> {
        while self
            .compositor
            .as_ref()
            .is_some_and(Compositor::resize_pending)
        {
            if let Some(event) = self.conn.poll_for_event()? {
                return Ok(event);
            }
            self.present_compositor();
            self.conn.flush()?;
            std::thread::sleep(Duration::from_millis(2));
        }
        self.conn.wait_for_event()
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
mod grown_area_tests {
    use super::grown_area;

    fn rects(old: (u32, u32), new: (u32, u32)) -> Vec<(i16, i16, u16, u16)> {
        grown_area(old, new)
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect()
    }

    #[test]
    fn growing_covers_only_the_added_strips() {
        assert_eq!(
            rects((100, 80), (130, 90)),
            [(100, 0, 30, 90), (0, 80, 100, 10)]
        );
        assert_eq!(rects((100, 80), (130, 60)), [(100, 0, 30, 60)]);
        assert_eq!(rects((100, 80), (60, 90)), [(0, 80, 60, 10)]);
    }

    #[test]
    fn shrinking_or_unchanged_paints_nothing() {
        assert!(rects((100, 80), (100, 80)).is_empty());
        assert!(rects((100, 80), (60, 40)).is_empty());
    }
}
