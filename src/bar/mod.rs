//! Bar drawing with Xft-equivalent TrueType rendering in pure Rust.
//!
//! Text is rasterised with `fontdue` (the pure-Rust equivalent of the
//! Xft/FreeType path): this module loads the configured Fontconfig pattern
//! with `fontdb`, rasterises glyphs with `fontdue`, and uploads the
//! finished bar as a 24-bit `PutImage`. No C code or unsafe FFI is involved.
//!
//! CPU-stability notes:
//! * The pixel scratch buffer and the X upload image are reused across
//!   redraws, so a bar redraw allocates nothing while the size is unchanged.
//! * `write_pixels` writes whole scanlines in the server's native byte order
//!   with the order decision hoisted out of the per-pixel loop.
//! * There is deliberately **no** "skip redraw if unchanged" cache here: the
//!   bar is repainted from `Expose` events, and skipping those would leave a
//!   damaged region blank forever.

#![allow(clippy::cast_possible_truncation)]
use crate::util::{clamp_i16, clamp_u16};
use std::cell::RefCell;

use anyhow::{anyhow, Result};
use x11rb::connection::Connection;
use x11rb::image::{BitsPerPixel, Image, ImageOrder};
use x11rb::protocol::xproto::{
    AtomEnum, BackingStore, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
    PropMode, VisualClass, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::clock::{
    clock_text_parts, split_date_time, CALENDAR_ICON, CAPS_ICON, CAPS_ICON_SIZE, CLOCK_ICON,
    CLOCK_ICON_GAP, CLOCK_ICON_SIZE, LAUNCHER_GAP, LAUNCHER_ICON, LAUNCHER_NETWORK_GAP,
    MENU_BUTTON_GAP,
};
use crate::config::Config;
use crate::font::{dpi_scale, Canvas, FontSet, TextPlacement};
use crate::modules::{
    layout_modules_with_priority_and_centering, Alignment, ModulePlacement, ModuleValue,
};
use crate::monitor::Monitor;
use crate::network::{status_label_foreground, status_label_kind, status_labels, StatusIcon};
use crate::present;
use crate::util::Rect;

/// Split a status item into its optional leading icon glyph (a private-use
/// code point) and any text drawn beside it. Composite items such as
/// `<volume icon> 50%` stay one status label, and therefore one click
/// target, while drawing the icon and value with their own metrics.
fn status_label_parts(label: &str) -> (Option<char>, &str) {
    match label.chars().next() {
        Some(glyph) if glyph >= '\u{e000}' => (Some(glyph), label[glyph.len_utf8()..].trim_start()),
        _ => (None, label),
    }
}

/// `WM_CLASS` advertised by every bar window.
pub const BAR_WM_CLASS: &[u8] = b"rwm\0rwm\0";
/// `STATUSGAP` from `dwm.c`.
pub const STATUS_GAP: u32 = 7;
/// Horizontal gap between independently rendered status modules.
pub const MODULE_GAP: u32 = 5;

/// Horizontal inset inside each textual status control at 96 DPI.
/// Space above and below the selected tag's card.
const TAG_CARD_INSET: u32 = 4;
const STATUS_LABEL_PAD_X: u32 = 5;
/// Minimum space between a status icon and its trailing value (for example
/// `50%`); the rendered gap grows to at least one font space.
const STATUS_ICON_TEXT_GAP: u32 = 2;
/// Spacing between adjacent textual status controls at 96 DPI.
const STATUS_LABEL_GAP: u32 = 15;
/// Small leading inset before the status-label cluster at 96 DPI.
const STATUS_LABEL_LEFT_PAD: u32 = 2;
/// Right inset after the final status label (the bar's right padding), at 96 DPI.
const STATUS_LABEL_RIGHT_PAD: u32 = 9;
/// Space right of a clock placed at the far right, at 96 DPI.
const CLOCK_RIGHT_MARGIN: u32 = 4;

/// Which bar control opened the active popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupAnchor {
    Clock,
    Launcher,
    Status(StatusIcon),
}

/// Shared geometry for the dynamic center group. `clock_span` is the clock's
/// clickable/rendered box; `tray_clock_right` is the visible clock edge used
/// to place the tray. It is `None` when the tray cannot fit without overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CenterModuleLayout {
    /// Optional Caps Lock icon cell, placed before the clock as part of the
    /// same dynamically centred group.
    pub caps_span: Option<(i32, u32)>,
    /// Clickable/rendered clock box.
    pub clock_span: (i32, u32),
    /// Visible right edge of the clock content, used to anchor the tray.
    pub tray_clock_right: Option<i32>,
}

pub(crate) mod draw;
mod layout;

pub use self::draw::BarDraw;
pub(crate) use self::layout::CenterCapsInput;
pub(crate) use self::layout::{status_area_width_for, visible_prefix_width};

use self::layout::*;

/// Everything needed to create one bar window.
pub struct BarWindowSpec<'a> {
    pub conn: &'a RustConnection,
    pub window: Window,
    pub root: Window,
    pub width: u32,
    pub x: i32,
    pub y: i32,
    pub bg: u32,
    /// Bar opacity 0..=255; below 255 the window is created depth-32 ARGB.
    pub opacity: u8,
}

pub struct Bar {
    pub gc: Gcontext,
    /// Main font, used for the clock/status text and the bar height.
    pub font: FontSet,
    /// Optional separate font for workspace/tag numbers. `None` means the
    /// labels share `font`.
    workspace_font: Option<FontSet>,
    /// Optional separate font for the layout icons. `None` inherits `font`.
    layout_font: Option<FontSet>,
    /// Optional per-module fonts (clock/title/status); `None` inherits `font`.
    clock_font: Option<FontSet>,
    title_font: Option<FontSet>,
    status_font: Option<FontSet>,
    /// Effective display DPI (96.0 = 1.0x).
    pub dpi: f32,
    /// Combined DPI and configured-bar-height scale for bar dimensions.
    scale: f32,
    pub height: u32,
    /// Advance width of `M`, kept for callers that need a single-cell width.
    pub char_width: u32,
    depth: u8,
    /// Whether the bar surface is depth-32 ARGB and must receive a global
    /// opacity pass before upload. Fallback opaque bars stay untouched.
    translucent: bool,
    /// Scratch frame reused across redraws so drawing a bar does not allocate
    /// a fresh multi-kilobyte buffer every time.
    pixel_buf: RefCell<Vec<u32>>,
    /// Upload buffer, reused while the bar keeps the same dimensions.
    image: RefCell<Option<Image<'static>>>,
}

impl Bar {
    pub fn create(conn: &RustConnection, screen_num: usize, config: &Config) -> Result<Self> {
        let dpi = if config.dpi.is_finite() && config.dpi > 0.0 {
            config.dpi
        } else {
            crate::config::DEFAULT_DPI
        };
        let bar_scale = config.bar_scale();
        let text = crate::dpi::text_factor();
        // Every bar font follows the same ratio as the configured bar height.
        let scale = dpi_scale(dpi) * bar_scale;

        let font = FontSet::load_with_dpi(
            config.font,
            Some(text * scaled_font_size(config.font, None, bar_scale)),
            dpi,
            false,
        )?;

        // Workspace numbers can use a different face and/or size. An empty
        // pattern inherits the main face.
        let workspace_pattern = if config.workspace_font.is_empty() {
            config.font
        } else {
            config.workspace_font
        };
        let workspace_font =
            if workspace_pattern == config.font && config.workspace_font_size.is_none() {
                None
            } else {
                Some(FontSet::load_with_dpi(
                    workspace_pattern,
                    Some(
                        text * scaled_font_size(
                            workspace_pattern,
                            config.workspace_font_size,
                            bar_scale,
                        ),
                    ),
                    dpi,
                    false,
                )?)
            };
        let layout_font = if config.layout_font.is_empty() || config.layout_font == config.font {
            None
        } else {
            Some(FontSet::load_with_dpi(
                config.layout_font,
                Some(text * scaled_font_size(config.layout_font, None, bar_scale)),
                dpi,
                false,
            )?)
        };
        // Per-module theme fonts: empty pattern inherits the main face.
        let theme_font = |pattern: &str| -> Result<Option<FontSet>> {
            if pattern.is_empty() || pattern == config.font {
                Ok(None)
            } else {
                Ok(Some(FontSet::load_with_dpi(
                    pattern,
                    Some(text * scaled_font_size(pattern, None, bar_scale)),
                    dpi,
                    false,
                )?))
            }
        };
        let clock_font = theme_font(config.theme.clock_font)?;
        let title_font = theme_font(config.theme.title_font)?;
        let status_font = theme_font(config.theme.status_font)?;

        // Uses the configured height verbatim (scaled by DPI); zero
        // requests the font-derived height (`lrpad + 2`).
        let height = if config.bar_height > 0 {
            ((config.bar_height as f32) * dpi_scale(dpi))
                .round()
                .max(1.0) as u32
        } else {
            font.height + 2
        };
        // Larger text must still fit inside the bar.
        let height = if text > 1.0 {
            height.max(font.height + 6)
        } else {
            height
        };
        let char_width = font.text_width("M").max(1);

        // No indexing panic on a bad screen number.
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .ok_or_else(|| anyhow!("X screen {screen_num} missing from connection setup"))?;

        let gc = conn.generate_id()?;
        // One GC for every bar window. It is created against the root so that
        // adding a second monitor does not re-create the same GC id (which the
        // server rejects with BadIDChoice). Opaque bars copy the root depth;
        // translucent bars use a depth-32 ARGB surface for their uploads.
        conn.create_gc(gc, screen.root, &CreateGCAux::new())?;
        let depth = if config.bar_opacity < 255 && find_argb_visual(conn, screen.root).is_some() {
            32
        } else {
            screen.root_depth
        };
        let translucent = depth == 32;

        Ok(Self {
            gc,
            font,
            workspace_font,
            layout_font,
            clock_font,
            title_font,
            status_font,
            dpi,
            scale,
            height,
            char_width,
            depth,
            translucent,
            pixel_buf: RefCell::new(Vec::new()),
            image: RefCell::new(None),
        })
    }

    /// Scale a baseline bar dimension by DPI and configured bar height.
    pub(crate) fn scaled_px(&self, base_px: u32) -> u32 {
        if base_px == 0 {
            return 0;
        }
        ((base_px as f32) * self.scale).round().max(1.0) as u32
    }

    /// Font used for the workspace/tag numbers.
    fn workspace_font(&self) -> &FontSet {
        self.workspace_font.as_ref().unwrap_or(&self.font)
    }

    /// Per-module theme fonts (clock/title/status); inherit `font`.
    fn clock_font(&self) -> &FontSet {
        self.clock_font.as_ref().unwrap_or(&self.font)
    }

    fn title_font(&self) -> &FontSet {
        self.title_font.as_ref().unwrap_or(&self.font)
    }

    fn status_font(&self) -> &FontSet {
        self.status_font.as_ref().unwrap_or(&self.font)
    }

    /// `lrpad`: the font height used for text padding and `TEXTW()`.
    pub fn lrpad(&self) -> u32 {
        self.font.height
    }

    /// Padding for workspace/tag labels, which may use their own size.
    pub fn workspace_lrpad(&self) -> u32 {
        self.workspace_font().height
    }

    pub fn text_width(&self, text: &str) -> u32 {
        self.font.text_width(text)
    }

    /// Compute the exact module rectangles used by both drawing and X11
    /// button dispatch. Widths include the same horizontal padding as the
    /// renderer, preventing visual/hitbox drift.
    pub(crate) fn module_gap(&self) -> u32 {
        self.scaled_px(MODULE_GAP)
    }

    pub fn status_module_placements(
        &self,
        modules: &[ModuleValue],
        left: i32,
        right: i32,
    ) -> Option<Vec<ModulePlacement>> {
        self.status_module_placements_with_centering(modules, left, right, true)
    }

    /// Calculate status-module rectangles with the configured center policy.
    /// The mouse dispatcher uses the same method and flag as the renderer.
    pub fn status_module_placements_with_centering(
        &self,
        modules: &[ModuleValue],
        left: i32,
        right: i32,
        dynamic_center: bool,
    ) -> Option<Vec<ModulePlacement>> {
        let widths: Vec<u32> = modules
            .iter()
            .map(|module| self.text_width(&module.text).saturating_add(self.lrpad()))
            .collect();
        let alignments: Vec<Alignment> = modules.iter().map(|module| module.alignment).collect();
        let priorities: Vec<u8> = modules.iter().map(|module| module.priority).collect();
        layout_modules_with_priority_and_centering(
            &widths,
            &alignments,
            &priorities,
            left,
            right,
            self.module_gap(),
            dynamic_center,
        )
    }

    /// Side of the square card behind the selected or hovered tag.
    pub(crate) fn tag_card_side(&self) -> u32 {
        self.height
            .saturating_sub(self.scaled_px(TAG_CARD_INSET) * 2)
    }

    /// Centered square card for the tag occupying slot `(x, width)`.
    pub(crate) fn tag_card_rect(&self, x: i32, width: u32) -> Rect {
        self::layout::tag_card_rect(x, width, self.height, self.tag_card_side())
    }

    /// Width of one tag in the bar: room for its label and for the card.
    pub fn tag_width(&self, label: &str) -> u32 {
        let text = self.workspace_text_width(label) + self.workspace_font().height;
        text.max(self.tag_card_side() + self.scaled_px(TAG_CARD_INSET))
    }

    pub fn workspace_text_width(&self, text: &str) -> u32 {
        self.workspace_font().text_width(text)
    }

    /// Font used for the tile/float/monocle layout icons.
    fn layout_font(&self) -> &FontSet {
        self.layout_font.as_ref().unwrap_or(&self.font)
    }

    /// Width of layout icon text, honouring the layout font.
    pub fn layout_text_width(&self, text: &str) -> u32 {
        self.layout_font().text_width(text)
    }

    /// Padding for layout icons, which may use their own size.
    pub fn layout_lrpad(&self) -> u32 {
        self.layout_font().height
    }

    /// Horizontal padding inside each status text label.
    fn status_label_pad_x(&self) -> u32 {
        self.scaled_px(STATUS_LABEL_PAD_X)
            .min(self.height.max(1) / 2)
    }

    /// Gap between adjacent status labels.
    fn status_label_gap(&self) -> u32 {
        self.scaled_px(STATUS_LABEL_GAP).min(self.height.max(1) / 2)
    }

    /// Small leading inset before the status-label cluster.
    fn status_label_left_pad(&self) -> u32 {
        self.scaled_px(STATUS_LABEL_LEFT_PAD)
    }

    /// Trailing inset after the last status label.
    fn status_label_right_pad(&self) -> u32 {
        self.scaled_px(STATUS_LABEL_RIGHT_PAD)
    }

    fn clock_icon_size(&self) -> u32 {
        fit_icon_cell_size(
            self.scaled_px(CLOCK_ICON_SIZE),
            self.height,
            self.scaled_px(6),
        )
    }

    fn clock_icon_gap(&self) -> u32 {
        self.scaled_px(CLOCK_ICON_GAP)
    }

    /// Glyph cell of the menu button: the same size as the clock icons.
    pub(crate) fn menu_icon_span(&self) -> (i32, u32) {
        let gap = self.scaled_px(MENU_BUTTON_GAP);
        (gap.min(i32::MAX as u32) as i32, self.clock_icon_size())
    }

    /// Width the menu button takes at the left edge, gaps included. The
    /// workspaces start here, and the whole strip is clickable.
    pub(crate) fn menu_button_width(&self, config: &Config) -> u32 {
        if !config.theme.show_launcher {
            return 0;
        }
        self.clock_icon_size()
            .saturating_add(self.scaled_px(MENU_BUTTON_GAP).saturating_mul(2))
    }

    pub(crate) fn caps_icon_size(&self) -> u32 {
        fit_icon_cell_size(
            self.scaled_px(CAPS_ICON_SIZE),
            self.height,
            self.scaled_px(6),
        )
    }

    /// Boxes for legacy Caps Lock and launcher controls before the status-label
    /// cluster. Drawing and click hit-testing share these exact spans.
    fn status_icon_prefix_spans(
        &self,
        network_span: Option<(i32, u32)>,
        status_x: i32,
        systray_width: u32,
        config: &Config,
        caps_active: bool,
    ) -> ((i32, u32), Option<(i32, u32)>) {
        let tray_width = if config.systray_after_caps_lock_active() {
            systray_width
        } else {
            0
        };
        // Hidden while Caps Lock is inactive or the module is toggled off:
        // zero width, so visible controls need not leave a Caps gap. The
        // returned anchor still lets after-Caps tray placement stay put when
        // Caps is merely inactive (not configured hidden).
        let caps_size = if caps_active && config.theme.show_caps {
            self.caps_icon_size()
        } else {
            0
        };
        status_icon_prefix_spans_for(PrefixSpansInput {
            network_x: network_span.map(|(nx, _)| nx),
            status_x,
            left_pad: self.status_label_left_pad(),
            label_pad: self.status_label_pad_x(),
            caps_launcher_gap: self.scaled_px(LAUNCHER_GAP),
            launcher_network_gap: self.scaled_px(LAUNCHER_NETWORK_GAP),
            caps_size,
            launcher_size: 0,
            // The menu button lives at the left edge.
            launcher_visible: false,
            tray_width,
            caps_tray_gap: self.scaled_px(config.systray_network_gap),
            tray_launcher_gap: self.scaled_px(LAUNCHER_GAP),
        })
    }

    /// Box `(x, width)` of the Caps Lock indicator, left of the optional tray.
    pub fn caps_span(
        &self,
        network_span: Option<(i32, u32)>,
        status_x: i32,
        systray_width: u32,
        config: &Config,
        caps_active: bool,
    ) -> (i32, u32) {
        self.status_icon_prefix_spans(network_span, status_x, systray_width, config, caps_active)
            .0
    }

    /// Width of the right-aligned status-label cluster. Measurements use the
    /// main bar font so the visible text and clickable cells stay in lockstep.
    pub fn status_labels_width(&self, text: &str) -> u32 {
        let content = status_labels_width_for(
            text,
            self.status_label_pad_x(),
            self.status_label_gap(),
            |label| self.status_item_width(label),
        );
        if content == 0 {
            0
        } else {
            content
                .saturating_add(self.status_label_left_pad())
                .saturating_add(self.status_label_right_pad())
        }
    }

    /// Right-aligned span `(x, width)` of the status-label cluster.
    pub fn network_span(&self, right: i32, text: &str) -> Option<(i32, u32)> {
        let w = self.status_labels_width(text);
        if w == 0 {
            return None;
        }
        let x = right.saturating_sub(w.min(i32::MAX as u32) as i32);
        (x >= 0).then_some((x, w))
    }

    /// Box `(x, width)` of the `index`-th status label.
    pub fn status_label_span(
        &self,
        span: (i32, u32),
        text: &str,
        index: usize,
    ) -> Option<(i32, u32)> {
        status_label_span_for(
            span,
            text,
            index,
            self.status_label_pad_x(),
            self.status_label_gap(),
            self.status_label_left_pad(),
            |label| self.status_item_width(label),
        )
    }

    /// Index of the status label nearest to `x`.
    pub fn status_label_index_at(&self, span: (i32, u32), text: &str, x: i32) -> Option<usize> {
        status_label_index_at_for(
            span,
            text,
            x,
            self.status_label_pad_x(),
            self.status_label_gap(),
            self.status_label_left_pad(),
            |label| self.status_item_width(label),
        )
    }

    fn status_icon_text_gap(&self) -> u32 {
        self.status_font()
            .text_width(" ")
            .max(self.scaled_px(STATUS_ICON_TEXT_GAP))
    }

    /// Width of one status item: an icon takes the same cell as the other bar
    /// icons, text its measured width, and a composite item adds at least one
    /// font space plus the measured value text.
    pub(crate) fn status_item_width(&self, label: &str) -> u32 {
        match status_label_parts(label) {
            (Some(_), "") => self.clock_icon_size(),
            (Some(_), value) => self
                .clock_icon_size()
                .saturating_add(self.status_icon_text_gap())
                .saturating_add(self.status_font().text_width(value)),
            (None, text) => self.status_font().text_width(text),
        }
    }

    /// Draw status labels using the same font metrics as the bar's other text.
    /// Each label is padded, baseline-aligned, and measured by `text_width`.
    fn draw_status_labels(&self, canvas: Canvas, x: i32, text: &str, fg: u32, icon_fg: u32) {
        let Canvas {
            buf: pixels,
            w: width,
            h: height,
        } = canvas;
        let pad_x = self.status_label_pad_x();
        let gap = self.status_label_gap();
        let font = self.status_font();
        let mut cx = x.saturating_add(self.status_label_left_pad() as i32);
        for label in status_labels(text) {
            let label_width = self.status_item_width(label);
            let cell_width = label_width.saturating_add(pad_x.saturating_mul(2));
            match status_label_parts(label) {
                (Some(glyph), value) => {
                    let left = cx.saturating_add(pad_x.min(i32::MAX as u32) as i32);
                    let icon_size = self.clock_icon_size();
                    self.workspace_font().draw_icon_centered_on_cap(
                        Canvas::new(pixels, width, height),
                        Rect::new(left, 0, icon_size, icon_size),
                        glyph,
                        status_label_foreground(label, icon_fg),
                    );
                    if !value.is_empty() {
                        let text_x =
                            left.saturating_add(icon_size.min(i32::MAX as u32) as i32)
                                .saturating_add(
                                    self.status_icon_text_gap().min(i32::MAX as u32) as i32
                                );
                        let value_width = font.text_width(value).saturating_add(2);
                        font.draw_text(
                            Canvas::new(pixels, width, height),
                            TextPlacement {
                                x: text_x,
                                y: 0,
                                width: value_width,
                                lpad: 0,
                            },
                            value,
                            status_label_foreground(label, fg),
                        );
                    }
                }
                (None, _) => {
                    let _ = font.draw_text(
                        Canvas::new(pixels, width, height),
                        TextPlacement {
                            x: cx,
                            y: 0,
                            width: cell_width,
                            lpad: pad_x,
                        },
                        label,
                        status_label_foreground(label, fg),
                    );
                }
            }
            cx = cx
                .saturating_add(cell_width.min(i32::MAX as u32) as i32)
                .saturating_add(gap.min(i32::MAX as u32) as i32);
        }
    }

    /// Horizontal span `(x, width)` of the clock box, centred on a bar of
    /// `full_width` pixels. `None` when there is no clock text. The box is the
    /// rendered clock content plus `lrpad`, like every other bar label.
    pub(crate) fn clock_span_width(&self, text: &str) -> Option<u32> {
        if text.is_empty() {
            return None;
        }
        let content_width = match clock_text_parts(text) {
            Some((tail, _)) => {
                let width = clock_overline_width_scaled(
                    self.workspace_text_width(tail),
                    self.clock_icon_size(),
                    self.clock_icon_gap(),
                );
                match split_date_time(tail).0 {
                    // Room for the calendar icon before the date.
                    Some(_) => clock_overline_width_scaled(
                        width,
                        self.clock_icon_size(),
                        self.clock_icon_gap(),
                    ),
                    None => width,
                }
            }
            None => self.workspace_text_width(text),
        };
        Some(content_width.saturating_add(self.workspace_lrpad()))
    }

    /// The clock box at the far right of a bar, as macOS places it.
    pub(crate) fn right_clock_span(&self, bar_width: u32, text: &str) -> Option<(i32, u32)> {
        let width = self.clock_span_width(text)?;
        let right = bar_width.checked_sub(self.scaled_px(CLOCK_RIGHT_MARGIN))?;
        Some((i32::try_from(right.checked_sub(width)?).ok()?, width))
    }

    /// Horizontal clock span centered inside an available bar interval. The
    /// renderer and click handler use this same geometry so the clock remains
    /// clickable after the centered system tray takes the monitor midpoint.
    pub fn clock_span_in_region(&self, left: i32, right: i32, text: &str) -> Option<(i32, u32)> {
        centered_span(self.clock_span_width(text)?, left, right)
    }

    /// Horizontal span of the clock centered on the full bar. Kept for callers
    /// that do not need to reserve another centered element.
    pub fn clock_span(&self, full_width: u32, text: &str) -> Option<(i32, u32)> {
        self.clock_span_in_region(0, full_width.min(i32::MAX as u32) as i32, text)
    }

    /// Position the clock and (when active) its tray as one dynamically sized
    /// center module. It is anchored to the full bar midpoint and shifts left
    /// only when right-side controls encroach. All callers (drawing, tray
    /// placement, and mouse hit-testing) use this same geometry.
    pub fn center_module_layout(
        &self,
        left: i32,
        right: i32,
        full_width: u32,
        text: &str,
        tray_width: u32,
        tray_gap: u32,
    ) -> Option<CenterModuleLayout> {
        center_module_layout_for(
            self.clock_span_width(text)?,
            self.workspace_lrpad(),
            left,
            right,
            full_width,
            tray_width,
            tray_gap,
        )
    }

    /// Position Caps Lock, clock and systray as one dynamic centred group.
    /// `caps_gap` is the visible gap from the Caps cell to the clock content.
    pub(crate) fn center_module_layout_with_caps(
        &self,
        input: CenterCapsInput,
        text: &str,
    ) -> Option<CenterModuleLayout> {
        let CenterCapsInput {
            left,
            right,
            full_width,
            tray_width,
            tray_gap,
            caps_width,
            caps_gap,
        } = input;
        // The Caps Lock cell only exists while Caps Lock is active; with
        // width zero the group layout drops it (and its gap) entirely, so
        // the clock centres in the space the indicator would have taken.
        let caps_width = if clock_text_parts(text).is_some_and(|(_, caps)| caps) {
            caps_width
        } else {
            0
        };
        center_module_layout_for_group(CenterGroupInput {
            clock_width: self.clock_span_width(text)?,
            lrpad: self.workspace_lrpad(),
            left,
            right,
            full_width,
            tray_width,
            tray_gap,
            caps_width,
            caps_gap,
        })
    }

    /// Right edge of visible clock text for an already-resolved clickable span.
    pub fn clock_text_right_for_span(&self, span: (i32, u32)) -> i32 {
        let box_right = span.0.saturating_add(span.1.min(i32::MAX as u32) as i32);
        clock_visible_right(box_right, self.workspace_lrpad())
    }

    /// Right edge of the visible clock content, excluding the trailing half of
    /// the workspace-font padding. The systray uses this anchor so its configured
    /// gap is measured from the clock text rather than the wider click box.
    pub fn clock_text_right(&self, full_width: u32, text: &str) -> Option<i32> {
        Some(self.clock_text_right_for_span(self.clock_span(full_width, text)?))
    }

    pub fn create_window(&self, spec: BarWindowSpec) -> Result<()> {
        let BarWindowSpec {
            conn,
            window,
            root,
            width,
            x,
            y,
            bg,
            opacity,
        } = spec;
        let w_u16 = clamp_u16(width as i64);
        let h_u16 = clamp_u16(self.height as i64);
        // Translucent bars need a 32-bit ARGB visual; fall back to the
        // root visual (opaque) when the screen advertises none.
        let (depth, visual) = if opacity < 255 {
            find_argb_visual(conn, root)
                .map(|v| (32, v))
                .unwrap_or((x11rb::COPY_DEPTH_FROM_PARENT, x11rb::COPY_FROM_PARENT))
        } else {
            (x11rb::COPY_DEPTH_FROM_PARENT, x11rb::COPY_FROM_PARENT)
        };
        conn.create_window(
            depth,
            window,
            root,
            clamp_i16(x as i64),
            clamp_i16(y as i64),
            w_u16,
            h_u16,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            // The bar is override-redirect: it must never be
            // picked up by `scan()` and managed (tiled) as a normal client.
            &CreateWindowAux::new()
                .background_pixel(bg)
                // Keep the finished frame in the server when the bar is
                // briefly covered, so an Expose restores it instead of
                // flashing the background before the next Present.
                .backing_store(BackingStore::ALWAYS)
                .override_redirect(1)
                .event_mask(
                    EventMask::EXPOSURE
                        | EventMask::BUTTON_PRESS
                        | EventMask::POINTER_MOTION
                        | EventMask::LEAVE_WINDOW,
                ),
        )?;
        // The class hint identifies the bar for rules and external tools.
        conn.change_property(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            8,
            u32::try_from(BAR_WM_CLASS.len()).unwrap_or(0),
            BAR_WM_CLASS,
        )?;
        Ok(())
    }
}

/// Find a truecolor depth-32 visual with alpha bits for a translucent
/// bar window. `None` when the screen offers none (caller falls back to
/// the opaque root visual).
fn find_argb_visual(conn: &RustConnection, root: Window) -> Option<u32> {
    let screen = conn.setup().roots.iter().find(|s| s.root == root)?;
    let depth = screen.allowed_depths.iter().find(|d| d.depth == 32)?;
    depth
        .visuals
        .iter()
        .find(|v| v.class == VisualClass::TRUE_COLOR && v.blue_mask & 0xff00_0000 != 0)
        .map(|v| v.visual_id)
}

/// Copy a 24-bit frame into an X11 `Image` in the server's native layout.
///
/// `Image::put_pixel` recomputes the stride and re-checks the `Cow` on every
/// call; writing whole rows in bulk is measurably cheaper for a full-width
/// bar. The common 32/24-bpp layouts are written per row with the byte order
/// decided once per row (not per pixel); anything else falls back to the
/// correctness-first path. Rows are bounds-checked individually so a
/// malformed image skips instead of panicking the WM.
pub(crate) fn write_pixels(image: &mut Image<'_>, pixels: &[u32]) {
    let width = image.width() as usize;
    let height = image.height() as usize;
    if width == 0 || height == 0 || pixels.len() < width * height {
        return;
    }
    let row_bytes = image.data().len() / height;
    let lsb = matches!(image.byte_order(), ImageOrder::LsbFirst);
    match image.bits_per_pixel() {
        BitsPerPixel::B32 => {
            let data = image.data_mut();
            for y in 0..height {
                let src = &pixels[y * width..(y + 1) * width];
                let start = y * row_bytes;
                let Some(row) = data.get_mut(start..start + width * 4) else {
                    continue;
                };
                if lsb {
                    for (dst, &pixel) in row.chunks_exact_mut(4).zip(src) {
                        dst.copy_from_slice(&pixel.to_le_bytes());
                    }
                } else {
                    for (dst, &pixel) in row.chunks_exact_mut(4).zip(src) {
                        dst.copy_from_slice(&pixel.to_be_bytes());
                    }
                }
            }
        }
        BitsPerPixel::B24 => {
            let data = image.data_mut();
            for y in 0..height {
                let src = &pixels[y * width..(y + 1) * width];
                let start = y * row_bytes;
                let Some(row) = data.get_mut(start..start + width * 3) else {
                    continue;
                };
                if lsb {
                    for (dst, &pixel) in row.chunks_exact_mut(3).zip(src) {
                        dst.copy_from_slice(&[
                            pixel as u8,
                            (pixel >> 8) as u8,
                            (pixel >> 16) as u8,
                        ]);
                    }
                } else {
                    for (dst, &pixel) in row.chunks_exact_mut(3).zip(src) {
                        dst.copy_from_slice(&[
                            (pixel >> 16) as u8,
                            (pixel >> 8) as u8,
                            pixel as u8,
                        ]);
                    }
                }
            }
        }
        _ => {
            for y in 0..height {
                let src = &pixels[y * width..(y + 1) * width];
                for (x, &pixel) in src.iter().enumerate() {
                    image.put_pixel(clamp_u16(x as i64), clamp_u16(y as i64), pixel);
                }
            }
        }
    }
}

/// Truncate to at most `max_chars` characters (ASCII status text by contract).
#[cfg(test)]
#[path = "tests.rs"]
mod tests;
