//! Per-window opacity (`_NET_WM_WINDOW_OPACITY`), drop shadows and a short
//! fade-in for newly mapped windows, all drawn with XRender.

use super::*;

/// Width of the soft edge of a shadow, and how far it is shifted down.
const SHADOW_RADIUS: u16 = 12;
const SHADOW_OFFSET: u16 = 4;
/// Alpha of the innermost shadow ring.
const SHADOW_ALPHA: u32 = 0x5000;
const FADE_IN: Duration = Duration::from_millis(120);
const FADE_STEP: Duration = Duration::from_millis(10);

/// `area` grown to include a window's shadow.
pub(super) fn with_shadow(area: Area) -> Area {
    let r = i32::from(SHADOW_RADIUS);
    Area {
        x1: area.x1 - r,
        y1: area.y1 - r,
        x2: area.x2 + r,
        y2: area.y2 + r + i32::from(SHADOW_OFFSET),
    }
}

impl WindowEntry {
    /// Every pixel painting this window can touch.
    pub(super) fn paint_area(&self) -> Area {
        if self.shadow {
            with_shadow(self.outer_area())
        } else {
            self.outer_area()
        }
    }
}

/// Read a window's requested opacity as a Render alpha.
pub(super) fn read_opacity(conn: &RustConnection, window: Window, atom: Atom) -> u16 {
    conn.get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(|reply| reply.value32().and_then(|mut values| values.next()))
        .map_or(u16::MAX, |value| (value >> 16) as u16)
}

fn rect(x1: i32, y1: i32, x2: i32, y2: i32) -> Option<Rectangle> {
    (x2 > x1 && y2 > y1).then(|| Rectangle {
        x: clamp_i16(i64::from(x1)),
        y: clamp_i16(i64::from(y1)),
        width: (x2 - x1).min(i32::from(u16::MAX)) as u16,
        height: (y2 - y1).min(i32::from(u16::MAX)) as u16,
    })
}

/// The parts of `a` outside `hole`, as non-overlapping rectangles.
fn subtract(a: Area, hole: Area) -> impl Iterator<Item = Rectangle> {
    let top = hole.y1.clamp(a.y1, a.y2);
    let bottom = hole.y2.clamp(a.y1, a.y2);
    [
        rect(a.x1, a.y1, a.x2, top),
        rect(a.x1, bottom, a.x2, a.y2),
        rect(a.x1, top, hole.x1.min(a.x2), bottom),
        rect(hole.x2.max(a.x1), top, a.x2, bottom),
    ]
    .into_iter()
    .flatten()
}

impl Compositor {
    /// Turn shadows and the open animation on or off.
    pub fn set_effects(&mut self, shadows: bool, animations: bool) {
        self.shadows = shadows;
        self.animations = animations;
    }

    /// Current alpha of a window, fade-in included.
    pub(super) fn window_alpha(&self, window: Window, opacity: u16) -> u16 {
        let Some(start) = self.fading.get(&window) else {
            return opacity;
        };
        let done = start.elapsed().as_secs_f32() / FADE_IN.as_secs_f32();
        (f32::from(opacity) * done.min(1.0)) as u16
    }

    /// Queue a repaint for each running fade, and retire finished ones.
    pub(super) fn step_fades(&mut self) {
        if self.fading.is_empty() || self.pending_serial.is_some() {
            return;
        }
        let windows: Vec<Window> = self.fading.keys().copied().collect();
        self.fading.retain(|_, start| start.elapsed() < FADE_IN);
        for window in windows {
            // A window mapped since the last tree scan has no entry yet.
            self.damage_window(window);
        }
        self.dirty = true;
    }

    pub(super) fn fade_timeout(&self) -> Option<Duration> {
        (!self.fading.is_empty() && self.pending_serial.is_none()).then_some(FADE_STEP)
    }

    /// Draw the shadow around `body`: concentric one-pixel rings that fade
    /// out, never under the window itself so translucent windows stay clear.
    pub(super) fn paint_shadow(
        &self,
        conn: &RustConnection,
        target: Picture,
        body: Area,
        alpha: u16,
    ) -> Result<()> {
        let offset = i32::from(SHADOW_OFFSET);
        let base = Area {
            y1: body.y1 + offset,
            y2: body.y2 + offset,
            ..body
        };
        let radius = i32::from(SHADOW_RADIUS);
        let strength = SHADOW_ALPHA * u32::from(alpha) / u32::from(u16::MAX);
        let black = |alpha: u32| Color {
            red: 0,
            green: 0,
            blue: 0,
            alpha: alpha as u16,
        };
        let grow = |by: i32| Area {
            x1: base.x1 - by,
            y1: base.y1 - by,
            x2: base.x2 + by,
            y2: base.y2 + by,
        };
        // The strip the offset exposes below the window.
        let inner: Vec<Rectangle> = subtract(base, body).collect();
        if !inner.is_empty() {
            conn.render_fill_rectangles(PictOp::OVER, target, black(strength), &inner)?;
        }
        for ring in 1..=radius {
            let left = (radius + 1 - ring) as u32;
            let level = strength * left * left / ((radius + 1) * (radius + 1)) as u32;
            let pieces: Vec<Rectangle> = subtract(grow(ring), grow(ring - 1))
                .flat_map(|r| {
                    let piece = Area::new(
                        i32::from(r.x),
                        i32::from(r.y),
                        u32::from(r.width),
                        u32::from(r.height),
                    );
                    subtract(piece, body)
                })
                .collect();
            if !pieces.is_empty() {
                conn.render_fill_rectangles(PictOp::OVER, target, black(level), &pieces)?;
            }
        }
        Ok(())
    }
}
