//! Managed-client state. No X11 calls live here; this is policy data.

#![allow(clippy::cast_possible_truncation)]
use x11rb::protocol::xproto::Window;

use crate::util::Rect;

/// The `WM_NORMAL_HINTS` fields dwm honours when sizing clients.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SizeHints {
    pub min_w: u32,
    pub min_h: u32,
    /// Zero means unbounded, matching Xlib's `XSizeHints`.
    pub max_w: u32,
    pub max_h: u32,
    pub base_w: u32,
    pub base_h: u32,
    pub width_inc: u32,
    pub height_inc: u32,
    /// Aspect ratios as `(x, y)` pairs; zero disables the constraint.
    pub min_aspect: (u32, u32),
    pub max_aspect: (u32, u32),
}

impl SizeHints {
    /// True when the client's advertised min and max sizes are the same.
    pub fn is_fixed(&self) -> bool {
        self.max_w != 0 && self.max_h != 0 && self.max_w == self.min_w && self.max_h == self.min_h
    }

    /// Clamp a proposed size to the client's size hints, as dwm's
    /// `applysizehints()` does. `interact` selects the interactive path for
    /// position clamping; increments and aspect ratios are applied in both
    /// cases. `min_dimension` is the bar height,
    /// which dwm uses as a floor for every client size.
    pub fn apply(&self, r: Rect, _interact: bool, min_dimension: u32) -> Rect {
        let mut w = r.w.max(1).max(min_dimension) as i64;
        let mut h = r.h.max(1).max(min_dimension) as i64;

        let base_is_min = self.base_w == self.min_w && self.base_h == self.min_h;
        if !base_is_min {
            w = (w - self.base_w as i64).max(1);
            h = (h - self.base_h as i64).max(1);
        }

        let (min_x, min_y) = self.min_aspect;
        let (max_x, max_y) = self.max_aspect;
        if min_x > 0 && min_y > 0 && max_x > 0 && max_y > 0 && h > 0 && w > 0 {
            let min_ratio = min_x as f64 / min_y as f64;
            let max_ratio = max_x as f64 / max_y as f64;
            let cur_ratio = w as f64 / h as f64;
            if max_ratio.is_finite()
                && min_ratio.is_finite()
                && cur_ratio.is_finite()
                && max_ratio > 0.0
                && min_ratio > 0.0
            {
                if cur_ratio > max_ratio {
                    w = ((h as f64 * max_ratio) + 0.5).round() as i64;
                } else if cur_ratio < min_ratio {
                    h = ((w as f64 / min_ratio) + 0.5).round() as i64;
                }
                w = w.clamp(1, i32::MAX as i64 / 2);
                h = h.clamp(1, i32::MAX as i64 / 2);
            }
        }

        if base_is_min {
            w = (w - self.base_w as i64).max(1);
            h = (h - self.base_h as i64).max(1);
        }
        if self.width_inc > 0 {
            w -= w % self.width_inc as i64;
        }
        if self.height_inc > 0 {
            h -= h % self.height_inc as i64;
        }
        w = w.saturating_add(self.base_w as i64);
        h = h.saturating_add(self.base_h as i64);
        w = w.max(1).max(self.min_w as i64);
        h = h.max(1).max(self.min_h as i64);
        if self.max_w > 0 {
            w = w.min(self.max_w as i64);
        }
        if self.max_h > 0 {
            h = h.min(self.max_h as i64);
        }

        Rect::new(
            r.x,
            r.y,
            w.clamp(1, u16::MAX as i64) as u32,
            h.clamp(1, u16::MAX as i64) as u32,
        )
    }
}

#[derive(Debug, Clone)]
pub struct Client {
    pub window: Window,
    /// Current X geometry, border included.
    pub geom: Rect,
    /// Geometry remembered for floating mode. Tiling overwrites `geom`, so this
    /// keeps the size the window originally had when it was mapped.
    pub floating_geom: Rect,
    /// Geometry to restore after leaving fullscreen.
    pub restore_geom: Option<Rect>,
    /// Current X border width.
    pub border_width: u16,
    /// Floating state and border width before entering fullscreen.
    pub restore_floating: bool,
    pub restore_border: u16,
    pub tags: u32,
    pub monitor: usize,
    pub hints: SizeHints,
    pub is_floating: bool,
    pub is_fixed: bool,
    pub is_fullscreen: bool,
    /// The one scratchpad window (see `config::SCRATCHPAD_TITLE`): toggled
    /// between hidden (`tags == 0`) and the current tagset by
    /// `Wm::toggle_scratchpad`.
    pub is_scratchpad: bool,
    pub is_urgent: bool,
    pub is_mapped: bool,
    /// Hidden clients stay mapped but are parked off-screen. Tracking this
    /// avoids reconfiguring them on every layout pass.
    pub offscreen: bool,
    /// Popup-style client (matched by `Config::dismiss_classes`) that closes
    /// when the user clicks anywhere outside it.
    pub dismiss_on_outside_click: bool,
    pub never_focus: bool,
    pub title: String,
    /// `WM_CLASS` class (second of the pair), for the bar title format.
    pub class: String,
}

impl Client {
    pub fn new(window: Window, monitor: usize, tags: u32, geom: Rect) -> Self {
        Self {
            window,
            geom,
            floating_geom: geom,
            restore_geom: None,
            border_width: 1,
            restore_floating: false,
            restore_border: 1,
            tags,
            monitor,
            hints: SizeHints::default(),
            is_floating: false,
            is_fixed: false,
            is_fullscreen: false,
            is_scratchpad: false,
            is_urgent: false,
            is_mapped: false,
            offscreen: false,
            dismiss_on_outside_click: false,
            never_focus: false,
            title: String::new(),
            class: String::new(),
        }
    }

    pub fn is_visible_on(&self, selected_tags: u32) -> bool {
        self.tags & selected_tags != 0
    }

    /// Remember the current geometry as the one floating mode restores.
    pub fn remember_floating_geom(&mut self) {
        self.floating_geom = self.geom;
    }

    #[cfg(test)]
    pub(crate) fn test(window: Window, geom: Rect) -> Self {
        Self::new(window, 0, 1, geom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_max_and_increment_hints() {
        let h = SizeHints {
            min_w: 100,
            min_h: 50,
            max_w: 400,
            max_h: 300,
            base_w: 10,
            base_h: 10,
            width_inc: 20,
            height_inc: 15,
            ..SizeHints::default()
        };
        // Base is subtracted, the remainder rounded down to the increment,
        // then the base added back and the result clamped to min/max.
        assert_eq!(
            h.apply(Rect::new(0, 0, 20, 20), false, 0),
            Rect::new(0, 0, 100, 50)
        );
        assert_eq!(
            h.apply(Rect::new(0, 0, 500, 500), false, 0),
            Rect::new(0, 0, 400, 300)
        );
        // `interact` only changes position clamping; size hints still apply.
        assert_eq!(
            h.apply(Rect::new(0, 0, 123, 123), true, 0),
            Rect::new(0, 0, 110, 115)
        );
    }

    #[test]
    fn fixed_size_detection() {
        assert!(SizeHints {
            min_w: 200,
            min_h: 100,
            max_w: 200,
            max_h: 100,
            ..SizeHints::default()
        }
        .is_fixed());
        assert!(!SizeHints::default().is_fixed());
    }

    #[test]
    fn aspect_ratio_is_applied() {
        let h = SizeHints {
            min_aspect: (1, 1),
            max_aspect: (1, 1),
            ..SizeHints::default()
        };
        let r = h.apply(Rect::new(0, 0, 200, 100), false, 0);
        assert!(r.w <= r.h + 1);
    }
}
