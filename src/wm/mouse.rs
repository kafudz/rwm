//! Interactive move/resize drag loops. Split from `wm.rs`; same `Wm` inherent impl.

use super::*;
use crate::util::clamp_u16;
use x11rb::errors::ConnectionError;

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
        // Keep the real X border for the whole drag. BitForget gravity is
        // re-armed before every size change, so the server never retains
        // the old backing pixmap (border included) in the resized one.
        let border = self.clients[session.key].border_width;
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
            |wm, s, desired| {
                wm.prepare_client_resize(s.win);
                wm.conn
                    .configure_window(
                        s.win,
                        &ConfigureWindowAux::new()
                            .width(desired.0.max(0) as u32)
                            .height(desired.1.max(0) as u32),
                    )
                    .ok();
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
