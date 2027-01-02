//! Bar rendering: `Bar::draw` and its pixel helpers.

use super::*;
use crate::config::Colors;
use crate::util::{clamp_u16, Rect};

const PILL_INSET_X: u32 = 2;
const PILL_INSET_Y: u32 = 4;
/// Hover/open highlight corners are a slightly rounded rectangle, not a pill.
pub(super) const HIGHLIGHT_RADIUS: u32 = 3;
const OPEN_ALPHA: u8 = 52;
const HOVER_ALPHA: u8 = 30;
const URGENT: u32 = 0x00d9_4a46;

/// Everything `Bar::draw` needs besides the bar itself. The bar issues no
/// property requests while drawing (the old per-draw `_NET_WM_NAME` delete
/// was a redundant round-trip), so no `Atoms` are passed.
pub struct BarDraw<'a> {
    pub conn: &'a RustConnection,
    pub monitor: &'a Monitor,
    pub config: &'a Config,
    pub occupied: u32,
    /// Tags of the focused window, whose occupancy square is filled.
    pub focused_tags: u32,
    pub urgent: u32,
    pub hide_vacant: bool,
    pub urgent_visible: bool,
    pub systray_width: u32,
    pub modules: &'a [ModuleValue],
    /// Focused client title for the window-title module (empty = none).
    pub title: &'a str,
    /// Focused client WM_CLASS for `{class}` in the title format.
    pub title_class: &'a str,
    pub is_selected: bool,
    pub clock_text: &'a str,
    /// Where right-aligned content ends.
    pub status_x: i32,
    /// Width the status text and modules may use, starting at `status_x`.
    pub status_slot: u32,
    /// Where the window title must stop.
    pub title_right: i32,
    /// Clock (and centred Caps Lock) boxes, the same ones clicks are tested against.
    pub clock_layout: Option<CenterModuleLayout>,
    pub network_text: &'a str,
    pub network_span: Option<(i32, u32)>,
    /// The power button, when it sits right of the clock.
    pub power_span: Option<(i32, u32)>,
    pub active_popup: Option<PopupAnchor>,
    /// Box `(x, width)` of the item under the pointer, drawn lit.
    pub hover: Option<(i32, u32)>,
}

/// Foreground/background/inversion for one `text_box` cell.
struct TextColors {
    fg: u32,
    bg: u32,
    invert: bool,
}

/// Per-frame scratch state for `Bar::draw`: the pixel buffer plus every
/// layout input the section helpers need, so each helper reads like the
/// code it replaced inside the old monolithic `draw`.
struct DrawState<'a> {
    bar: &'a Bar,
    pixels: &'a mut Vec<u32>,
    width: u32,
    height: u32,
    c: Colors,
    wfont: &'a FontSet,
    lfont: &'a FontSet,
    wlrpad: u32,
    llrpad: u32,
    monitor: &'a Monitor,
    config: &'a Config,
    occupied: u32,
    focused_tags: u32,
    urgent: u32,
    hide_vacant: bool,
    urgent_visible: bool,
    modules: &'a [ModuleValue],
    title: &'a str,
    title_class: &'a str,
    is_selected: bool,
    clock_text: &'a str,
    network_text: &'a str,
    network_span: Option<(i32, u32)>,
    power_span: Option<(i32, u32)>,
    active_popup: Option<PopupAnchor>,
    status_slot: u32,
    title_right: i32,
    hover: Option<(i32, u32)>,
}

impl Bar {
    /// Draw a complete bar frame. `focused_tags` is the selected client's tag
    /// mask, used for the filled occupancy squares.
    pub fn draw(&self, ctx: BarDraw) -> Result<()> {
        let BarDraw {
            conn,
            monitor,
            config,
            occupied,
            focused_tags,
            urgent,
            hide_vacant,
            urgent_visible,
            systray_width,
            modules,
            title,
            title_class,
            is_selected,
            clock_text,
            status_x,
            status_slot,
            title_right,
            clock_layout,
            network_text,
            network_span,
            power_span,
            active_popup,
            hover,
        } = ctx;
        if !monitor.showbar {
            return Ok(());
        }
        let c = config.colors;
        let full_width = monitor.bar_width;
        let tray = systray_width.min(full_width);
        // Legacy far-right placement excludes the tray from the bar window;
        // after-Caps, clock-following, and before-status layouts overlay a
        // full-width bar window beneath the separately managed XEmbed tray.
        let width = if config.systray_after_caps_lock_active()
            || config.systray_centered
            || config.systray_before_network
        {
            full_width
        } else {
            full_width.saturating_sub(tray)
        }
        .min(u16::MAX as u32);
        let height = self.height.min(u16::MAX as u32);
        if width == 0 || height == 0 {
            return Ok(());
        }

        let mut pixels = self.pixel_buf.borrow_mut();
        // `resize` alone only fills *new* elements. Without clearing first,
        // text and boxes from the previous frame stay on screen.
        pixels.clear();
        // Always compose the frame as opaque RGB. Every primitive (boxes,
        // glyphs, icons, gradients) ignores the alpha byte, so applying the
        // configured opacity once after drawing is the only way to keep all
        // of them visible and correctly premultiplied on a depth-32 bar.
        pixels.resize(width as usize * height as usize, c.norm_bg & 0x00ff_ffff);
        if let Some((from, to)) = config.theme.gradient {
            fill_horizontal_gradient(
                &mut pixels,
                width,
                height,
                from & 0x00ff_ffff,
                to & 0x00ff_ffff,
            );
        }

        // Workspace numbers and layout icons may use their own face/size; the
        // status text keeps the main font. The bar height follows the main font.
        let wfont = self.workspace_font();
        let lfont = self.layout_font();

        let mut state = DrawState {
            bar: self,
            pixels: &mut pixels,
            width,
            height,
            c,
            wfont,
            lfont,
            wlrpad: wfont.height,
            llrpad: lfont.height,
            monitor,
            config,
            occupied,
            focused_tags,
            urgent,
            hide_vacant,
            urgent_visible,
            modules,
            title,
            title_class,
            is_selected,
            clock_text,
            network_text,
            network_span,
            power_span,
            active_popup,
            status_slot,
            title_right,
            hover,
        };

        let mut x = 0i32;
        if config.theme.show_launcher {
            state.draw_menu_button(&mut x);
        }
        let hover_over_tag = if config.theme.show_tags {
            state.draw_tags(&mut x)
        } else {
            false
        };
        if config.theme.show_layout {
            state.draw_layout_symbol(&mut x);
        }
        let status_x = status_x.max(x);
        state.draw_status_area(x, status_x);
        let status_span = state.draw_network_labels(x);
        // With the clock centred, Caps Lock belongs to the clock group.
        let center_caps = config.caps_lock_centered_with_clock() && config.theme.show_clock;
        if !center_caps {
            state.draw_caps_launcher(x, status_x, systray_width);
        }
        let clock_span = state.draw_clock(x, clock_layout);
        let launcher_span = config
            .theme
            .show_launcher
            .then(|| (0, self.menu_button_width(config)));
        // The open item and non-tag hovered items get a slightly rounded
        // rectangular highlight behind them. Workspace hover uses its square
        // card directly inside `draw_tags`.
        let hover = if hover_over_tag { None } else { hover };
        let open = popup_overline_span(active_popup, clock_span, launcher_span, status_span);
        for (span, alpha) in [(open, OPEN_ALPHA), (hover, HOVER_ALPHA)] {
            if let Some((hx, hw)) = span {
                self.highlight(state.pixels.as_mut_slice(), width, height, hx, hw, alpha);
            }
        }
        if let Some(color) = config.theme.overline_color {
            FontSet::fill_rect(
                Canvas::new(&mut *state.pixels, width, height),
                0,
                0,
                width,
                config.theme.overline_height,
                color,
            );
        }

        if self.translucent {
            premultiply_frame(state.pixels.as_mut_slice(), config.bar_opacity);
        }
        let pixels: &[u32] = state.pixels.as_slice();
        self.upload_frame(conn, monitor.bar_window, pixels, width, height)
    }

    fn upload_frame(
        &self,
        conn: &RustConnection,
        bar_window: Window,
        pixels: &[u32],
        width: u32,
        height: u32,
    ) -> Result<()> {
        let mut image = self.image.borrow_mut();
        let needs_buffer = image.as_ref().is_none_or(|img| {
            img.width() != clamp_u16(width as i64) || img.height() != clamp_u16(height as i64)
        });
        if needs_buffer {
            *image = Some(Image::allocate_native(
                clamp_u16(width as i64),
                clamp_u16(height as i64),
                self.depth,
                conn.setup(),
            )?);
        }
        let Some(image) = image.as_mut() else {
            return Err(anyhow!("bar image buffer is unavailable"));
        };
        write_pixels(image, pixels);
        present::put_image(conn, bar_window, self.gc, self.depth, image)?;
        Ok(())
    }
}

impl DrawState<'_> {
    fn text_box(
        &mut self,
        x: i32,
        w: u32,
        text: &str,
        colors: TextColors,
        font: &FontSet,
        pad: u32,
    ) {
        let width = self.width;
        let height = self.height;
        let (box_bg, box_fg) = if colors.invert {
            (colors.fg, colors.bg)
        } else {
            (colors.bg, colors.fg)
        };
        FontSet::fill_rect(
            Canvas::new(&mut *self.pixels, width, height),
            x,
            0,
            w,
            height,
            box_bg,
        );
        font.draw_text(
            Canvas::new(&mut *self.pixels, width, height),
            TextPlacement {
                x,
                y: 0,
                width: w,
                lpad: pad / 2,
            },
            text,
            box_fg,
        );
    }

    /// Polybar-style underline under a drawn box when themed on.
    fn underline_box(&mut self, x: i32, w: u32) {
        let Some(color) = self.config.theme.underline_color else {
            return;
        };
        let h = self.config.theme.underline_height.max(1);
        let y = (self.height as i32 - h as i32).max(0);
        FontSet::fill_rect(
            Canvas::new(&mut *self.pixels, self.width, self.height),
            x,
            y,
            w,
            h,
            color,
        );
    }

    fn draw_menu_button(&mut self, x_out: &mut i32) {
        let (icon_x, icon_w) = self.bar.menu_icon_span();
        if let Some(glyph) = LAUNCHER_ICON.chars().next() {
            self.wfont.draw_icon_centered_on_cap(
                Canvas::new(&mut *self.pixels, self.width, self.height),
                Rect::new(icon_x, 0, icon_w, icon_w),
                glyph,
                self.c.sel_fg,
            );
        }
        *x_out += self.bar.menu_button_width(self.config) as i32;
    }

    /// Returns whether the pointer is hovering a tag (whose card is drawn
    /// here instead of the generic rectangular bar highlight).
    fn draw_tags(&mut self, x_out: &mut i32) -> bool {
        let c = self.c;
        let mut x = *x_out;
        let mut hovered_any = false;
        for (i, &label) in self.config.tags.iter().enumerate() {
            let w = self.bar.tag_width(label);
            let mask = 1u32 << i;
            let selected = self.monitor.selected_tags & mask != 0;
            let occupied = self.occupied & mask != 0;
            if self.hide_vacant && !occupied && !selected {
                continue;
            }
            // Urgent tags blink: the caller flips `urgent_visible` once a
            // second.
            let urgent = self.urgent_visible && self.urgent & mask != 0;
            let hovered = self.hover == Some((x, w));
            hovered_any |= hovered;
            // The card behind the selected, urgent or hovered tag is a square
            // with small corners, centered in the tag's slot.
            let card = self.bar.tag_card_rect(x, w);
            let face = if urgent {
                Some(URGENT)
            } else if selected {
                Some(c.sel_bg & 0x00ff_ffff)
            } else {
                None
            };
            if let Some(face) = face {
                blend_round_rect(
                    self.pixels,
                    (self.width, self.height),
                    card,
                    self.bar.scaled_px(HIGHLIGHT_RADIUS),
                    face,
                    255,
                );
            }
            if hovered {
                blend_round_rect(
                    self.pixels,
                    (self.width, self.height),
                    card,
                    self.bar.scaled_px(HIGHLIGHT_RADIUS),
                    0x00ff_ffff,
                    HOVER_ALPHA,
                );
            }
            let fg = if selected || urgent {
                c.sel_fg
            } else {
                self.config.theme.tags_fg.unwrap_or(c.norm_fg)
            };
            let label_w = self.bar.workspace_text_width(label);
            self.wfont.draw_text(
                Canvas::new(&mut *self.pixels, self.width, self.height),
                TextPlacement {
                    x,
                    y: 0,
                    width: w,
                    lpad: w.saturating_sub(label_w) / 2,
                },
                label,
                fg,
            );
            // A small square marks a tag with windows: filled when it holds
            // the focused one, outlined otherwise.
            if occupied {
                let inset = (self.wlrpad / 9).max(1) as i32 + 1;
                let size = (self.wlrpad / 6 + 2).max(2);
                let filled = self.is_selected && self.focused_tags & mask != 0;
                let (left, top) = (card.x + inset, card.y + inset);
                let far = size as i32 - 1;
                let edges = if filled {
                    vec![(left, top, size, size)]
                } else {
                    vec![
                        (left, top, size, 1),
                        (left, top + far, size, 1),
                        (left, top, 1, size),
                        (left + far, top, 1, size),
                    ]
                };
                for (ex, ey, ew, eh) in edges {
                    FontSet::fill_rect(
                        Canvas::new(&mut *self.pixels, self.width, self.height),
                        ex,
                        ey,
                        ew,
                        eh,
                        fg,
                    );
                }
            }
            if selected {
                self.underline_box(x, w);
            }
            x += w as i32;
        }
        *x_out = x;
        hovered_any
    }

    fn draw_layout_symbol(&mut self, x_out: &mut i32) {
        let c = self.c;
        let lfont = self.lfont;
        let llrpad = self.llrpad;
        let monitor = self.monitor;
        let mut x = *x_out;
        let symbol = monitor.layout().symbol();
        let sw = self.bar.layout_text_width(symbol) + llrpad;
        self.text_box(
            x,
            sw,
            symbol,
            TextColors {
                fg: c.norm_fg,
                bg: c.norm_bg,
                invert: false,
            },
            lfont,
            llrpad,
        );
        x += sw as i32;

        *x_out = x;
    }

    fn draw_status_area(&mut self, x: i32, status_x: i32) {
        let width = self.width;
        let height = self.height;
        let c = self.c;
        let lrpad = self.bar.lrpad();
        let config = self.config;
        let is_selected = self.is_selected;
        let modules = self.modules;
        let monitor = self.monitor;
        let gap = self.bar.scaled_px(config.status_gap).min(width) as i32;
        // The focused window's title (when enabled), then the status slot.
        if status_x > x && config.show_window_title && config.theme.show_title {
            FontSet::fill_rect(
                Canvas::new(&mut *self.pixels, width, height),
                x,
                0,
                (status_x - x) as u32,
                height,
                self.config.theme.title_bg.unwrap_or(c.norm_bg),
            );
            self.draw_window_title(x, self.title_right.min(status_x));
        }
        if is_selected {
            let slot = self.status_slot;
            let external_width =
                if !config.theme.show_status || monitor.status_text.trim().is_empty() {
                    0
                } else {
                    crate::util::effective_status_width(
                        self.bar.text_width(&monitor.status_text),
                        lrpad,
                    )
                    .min(slot)
                };
            if external_width > 0 {
                if let Some(bg) = config.theme.status_bg {
                    FontSet::fill_rect(
                        Canvas::new(&mut *self.pixels, width, height),
                        status_x,
                        0,
                        external_width,
                        height,
                        bg,
                    );
                }
                let lpad = (lrpad / 2).saturating_sub(2);
                self.bar.font.draw_text(
                    Canvas::new(&mut *self.pixels, width, height),
                    TextPlacement {
                        x: status_x,
                        y: 0,
                        width: external_width,
                        lpad,
                    },
                    &truncate_to_width(
                        &self.bar.font,
                        &monitor.status_text,
                        external_width.saturating_sub(lpad),
                    ),
                    self.config.theme.status_fg.unwrap_or(c.norm_fg),
                );
            }
            let module_left = status_x
                .saturating_add(external_width as i32)
                .saturating_add(if external_width > 0 && !modules.is_empty() {
                    self.bar.module_gap() as i32
                } else {
                    0
                });
            let module_right = (width as i32 - gap)
                .min(status_x.saturating_add(slot as i32))
                .max(module_left);
            if config.theme.show_modules {
                if let Some(placements) = self.bar.status_module_placements_with_centering(
                    modules,
                    module_left,
                    module_right,
                    config.dynamic_center_module,
                ) {
                    for placement in placements {
                        if let Some(module) = modules.get(placement.index) {
                            self.text_box(
                                placement.x,
                                placement.width,
                                &module.text,
                                TextColors {
                                    fg: module.foreground,
                                    bg: module.background,
                                    invert: false,
                                },
                                &self.bar.font,
                                lrpad,
                            );
                            self.underline_box(placement.x, placement.width);
                        }
                    }
                }
            }
        }
    }

    /// Draw the focused window's title in the free strip (Polybar-style
    /// window-title module): format substitution, max-width/space
    /// ellipsizing, and main-font rendering when enabled.
    fn draw_window_title(&mut self, x: i32, status_x: i32) {
        if !self.config.show_window_title || !self.config.theme.show_title || self.title.is_empty()
        {
            return;
        }
        let free = (status_x - x).max(0) as u32;
        if free == 0 {
            return;
        }
        let formatted = format_window_title(self.config.title_format, self.title, self.title_class);
        let max_w = if self.config.title_max_width == 0 {
            free
        } else {
            free.min(self.config.title_max_width)
        };
        let font = self.bar.title_font();
        let shown = truncate_to_width(font, &formatted, max_w);
        if shown.is_empty() {
            return;
        }
        let lrpad = if self.config.theme.title_padding > 0 {
            self.bar.scaled_px(self.config.theme.title_padding)
        } else {
            self.bar.lrpad()
        };
        let lpad = (lrpad / 2).saturating_sub(2);
        let tw = font.text_width(&shown);
        font.draw_text(
            Canvas::new(&mut *self.pixels, self.width, self.height),
            TextPlacement {
                x,
                y: 0,
                width: tw.saturating_add(lrpad),
                lpad,
            },
            &shown,
            self.config.theme.title_fg.unwrap_or(self.c.sel_fg),
        );
    }

    /// Draw the status icons; returns the box of the one whose popup is open.
    /// Draw the status icons and the power button; returns the box of the
    /// icon whose popup is open.
    fn draw_network_labels(&mut self, x: i32) -> Option<(i32, u32)> {
        if !self.config.theme.show_network {
            return None;
        }
        let cluster = self.network_span.filter(|&(nx, _)| nx >= x);
        let power = self.power_span.filter(|&(px, _)| px >= x);
        let items = [
            cluster.map(|span| (span, self.network_text)),
            power.map(|span| (span, crate::network::ICON_POWER)),
        ];
        let mut open = None;
        for (span, text) in items.into_iter().flatten() {
            self.bar.draw_status_labels(
                Canvas::new(&mut *self.pixels, self.width, self.height),
                span.0,
                text,
                self.c.norm_fg,
                self.c.sel_fg,
            );
            if let Some(PopupAnchor::Status(icon)) = self.active_popup {
                open = open.or_else(|| {
                    status_label_index_for(text, icon)
                        .and_then(|index| self.bar.status_label_span(span, text, index))
                });
            }
        }
        open
    }

    /// Caps Lock in the right-hand control cluster.
    fn draw_caps_launcher(&mut self, x: i32, status_x: i32, tray: u32) {
        let caps_lock = clock_text_parts(self.clock_text).is_some_and(|(_, caps)| caps);
        let ((caps_x, caps_sz), _) = self.bar.status_icon_prefix_spans(
            self.network_span.filter(|_| self.config.theme.show_network),
            status_x,
            tray.min(self.monitor.bar_width),
            self.config,
            caps_lock,
        );
        if caps_lock && caps_x >= x && self.config.theme.show_caps {
            self.draw_caps(caps_x, caps_sz);
        }
    }

    fn draw_caps(&mut self, x: i32, size: u32) {
        if let Some(glyph) = CAPS_ICON.chars().next() {
            self.bar.font.draw_icon_centered_on_cap(
                Canvas::new(&mut *self.pixels, self.width, self.height),
                Rect::new(x, 0, size, size),
                glyph,
                self.c.sel_fg,
            );
        }
    }

    fn draw_clock(&mut self, x: i32, layout: Option<CenterModuleLayout>) -> Option<(i32, u32)> {
        let clock_span = layout.map(|l| l.clock_span);
        let width = self.width;
        let height = self.height;
        let c = self.c;
        let wlrpad = self.wlrpad;
        let clock_text = self.clock_text;
        // The centred layout only reports a Caps span while Caps Lock is on.
        if let Some((caps_x, caps_sz)) = layout.and_then(|l| l.caps_span) {
            if caps_x >= x && self.config.theme.show_caps {
                self.draw_caps(caps_x, caps_sz);
            }
        }

        if let Some((cx, cw)) = clock_span.filter(|_| self.config.theme.show_clock) {
            let left_pad = if self.config.theme.clock_padding > 0 {
                self.bar.scaled_px(self.config.theme.clock_padding) / 2
            } else {
                wlrpad / 2
            };
            let clock_sz = self.bar.clock_icon_size();
            let clock_gap = self.bar.clock_icon_gap();
            if let Some(bg) = self.config.theme.clock_bg {
                FontSet::fill_rect(
                    Canvas::new(&mut *self.pixels, width, height),
                    cx,
                    0,
                    cw,
                    height,
                    bg,
                );
            }
            if let Some((tail, _)) = clock_text_parts(clock_text) {
                let start = cx.saturating_add(left_pad as i32);
                let fg = self.config.theme.clock_fg.unwrap_or(c.sel_fg);
                let (date, time) = split_date_time(tail);
                // Each part gets its own icon, in the window border colour:
                // a calendar before the date and a clock before the time.
                let parts = date
                    .map(|date| (CALENDAR_ICON, date))
                    .into_iter()
                    .chain([(CLOCK_ICON, time)]);
                let separator = self.bar.clock_font().text_width("  ");
                let mut pen = start;
                for (icon, label) in parts {
                    if let Some(glyph) = icon.chars().next() {
                        // Centre the icon's visible pixels on the text's
                        // cap-height centre. Matching only the baseline made
                        // the glyph look low beside the text on some fonts.
                        self.wfont.draw_icon_centered_on_cap(
                            Canvas::new(&mut *self.pixels, width, height),
                            Rect::new(pen, 0, clock_sz, clock_sz),
                            glyph,
                            c.sel_fg,
                        );
                    }
                    pen = pen
                        .saturating_add(clock_sz as i32)
                        .saturating_add(clock_gap as i32);
                    let label_width = self.bar.clock_font().text_width(label);
                    self.bar.clock_font().draw_text(
                        Canvas::new(&mut *self.pixels, width, height),
                        TextPlacement {
                            x: pen,
                            y: 0,
                            width: label_width.saturating_add(2),
                            lpad: 0,
                        },
                        label,
                        fg,
                    );
                    pen = pen
                        .saturating_add(label_width as i32)
                        .saturating_add(separator as i32);
                }
            } else {
                self.bar.clock_font().draw_text(
                    Canvas::new(&mut *self.pixels, width, height),
                    TextPlacement {
                        x: cx,
                        y: 0,
                        width: cw,
                        lpad: left_pad,
                    },
                    clock_text,
                    self.config.theme.clock_fg.unwrap_or(c.sel_fg),
                );
            }
        }

        clock_span
    }
}

impl Bar {
    fn highlight(&self, pixels: &mut [u32], width: u32, height: u32, x: i32, w: u32, alpha: u8) {
        let inset_y = self.scaled_px(PILL_INSET_Y).min(height / 4);
        let inset_x = self.scaled_px(PILL_INSET_X).min(w / 4);
        blend_round_rect(
            pixels,
            (width, height),
            Rect::new(
                x.saturating_add(inset_x as i32),
                inset_y as i32,
                w - 2 * inset_x,
                height - 2 * inset_y,
            ),
            self.scaled_px(HIGHLIGHT_RADIUS),
            0x00ff_ffff,
            alpha,
        );
    }
}

/// Blend `color` over a rounded rectangle, with smoothed corners.
pub(crate) fn blend_round_rect(
    pixels: &mut [u32],
    (width, height): (u32, u32),
    rect: Rect,
    radius: u32,
    color: u32,
    alpha: u8,
) {
    let radius = radius.min(rect.w / 2).min(rect.h / 2) as f32;
    let (w, h) = (rect.w as f32, rect.h as f32);
    for row in 0..rect.h {
        for column in 0..rect.w {
            let (px, py) = (
                i64::from(rect.x) + i64::from(column),
                i64::from(rect.y) + i64::from(row),
            );
            if px < 0 || py < 0 || px >= i64::from(width) || py >= i64::from(height) {
                continue;
            }
            // Distance of the pixel centre from the corner's circle centre.
            let (cx, cy) = (column as f32 + 0.5, row as f32 + 0.5);
            let dx = (radius - cx).max(cx - (w - radius)).max(0.0);
            let dy = (radius - cy).max(cy - (h - radius)).max(0.0);
            let coverage = (radius - dx.hypot(dy) + 0.5).clamp(0.0, 1.0);
            let a = (f32::from(alpha) * coverage).round() as u32;
            let Some(pixel) = pixels.get_mut(py as usize * width as usize + px as usize) else {
                continue;
            };
            let mix = |shift: u32| {
                let under = (*pixel >> shift) & 0xff;
                let over = (color >> shift) & 0xff;
                ((under * (255 - a) + over * a) / 255) << shift
            };
            *pixel = (*pixel & 0xff00_0000) | mix(16) | mix(8) | mix(0);
        }
    }
}

fn capitalized(name: &str) -> String {
    let mut chars = name.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Brand display name for Veytune, whose toolkit reports `WM_CLASS`/title as
/// `VeyTune`/`veytune`; the bar shows the project's spelling.
fn veytune_name(name: &str) -> Option<&'static str> {
    name.eq_ignore_ascii_case("veytune").then_some("Veytune")
}

/// Substitute `{title}`/`{class}` for the bar's window-title module. Veytune
/// titles/classes are normalised so they are recognised and shown as
/// `Veytune` regardless of toolkit casing. An empty class falls back to
/// `Window`.
pub(crate) fn format_window_title(format: &str, title: &str, class: &str) -> String {
    let title_text = veytune_name(title).unwrap_or(title);
    let class_text = if class.is_empty() {
        "Window".to_string()
    } else if let Some(name) = veytune_name(class) {
        name.to_string()
    } else {
        capitalized(class)
    };
    format
        .replace("{title}", title_text)
        .replace("{class}", &class_text)
}

/// Convert one opaque RGB pixel to a premultiplied ARGB pixel at `opacity`.
/// At 255 this is the plain RGB colour (the alpha byte stays clear so depth-24
/// uploads remain unchanged).
pub(crate) fn premultiply_pixel(color: u32, opacity: u8) -> u32 {
    if opacity == 255 {
        return color & 0x00ff_ffff;
    }
    let a = u32::from(opacity);
    let channel = |v: u32| (v * a / 255) & 0xff;
    (a << 24)
        | (channel((color >> 16) & 0xff) << 16)
        | (channel((color >> 8) & 0xff) << 8)
        | channel(color & 0xff)
}

/// Apply the bar opacity to a fully composed RGB frame. Every primitive is
/// rendered opaque first, then each pixel is premultiplied and receives the
/// same alpha byte, matching OVER compositing of the depth-32 bar surface.
pub(crate) fn premultiply_frame(pixels: &mut [u32], opacity: u8) {
    if opacity == 255 {
        return;
    }
    for pixel in pixels {
        *pixel = premultiply_pixel(*pixel, opacity);
    }
}

/// Fill a pixel buffer with a horizontal left-to-right colour gradient
/// (each row identical, like Polybar's background gradient).
pub(crate) fn fill_horizontal_gradient(
    pixels: &mut [u32],
    width: u32,
    height: u32,
    from: u32,
    to: u32,
) {
    if width == 0 || height == 0 {
        return;
    }
    let row = gradient_row(width, from, to);
    for chunk in pixels.chunks_mut(width as usize) {
        let n = chunk.len().min(row.len());
        chunk[..n].copy_from_slice(&row[..n]);
    }
}

fn gradient_row(width: u32, from: u32, to: u32) -> Vec<u32> {
    let chan = |c: u32, shift: u32| (c >> shift) & 0xff;
    let blend = |x: u32, shift: u32| -> u32 {
        if width <= 1 {
            chan(from, shift)
        } else {
            let a = u64::from(chan(from, shift));
            let b = u64::from(chan(to, shift));
            ((a * u64::from(width - 1 - x) + b * u64::from(x)) / u64::from(width - 1)) as u32
        }
    };
    let alpha = |x: u32| -> u32 {
        let a = u64::from((from >> 24) & 0xff);
        let b = u64::from((to >> 24) & 0xff);
        if width <= 1 {
            a as u32
        } else {
            ((a * u64::from(width - 1 - x) + b * u64::from(x)) / u64::from(width - 1)) as u32
        }
    };
    (0..width)
        .map(|x| (alpha(x) << 24) | (blend(x, 16) << 16) | (blend(x, 8) << 8) | blend(x, 0))
        .collect()
}

/// Ellipsize `text` to fit `max_width` pixels in `font` (Polybar-style
/// title trimming): returns the longest prefix plus "…" that fits, or
/// the text unchanged when it already fits.
pub(crate) fn truncate_to_width(font: &FontSet, text: &str, max_width: u32) -> String {
    if font.text_width(text) <= max_width {
        return text.to_owned();
    }
    let ellipsis = "…";
    let ell_w = font.text_width(ellipsis);
    if ell_w > max_width {
        return String::new();
    }
    let budget = max_width - ell_w;
    let mut used = 0u32;
    let mut out = String::new();
    for ch in text.chars() {
        let cw = font.text_width(&ch.to_string());
        if used.saturating_add(cw) > budget {
            break;
        }
        used = used.saturating_add(cw);
        out.push(ch);
    }
    out.push_str(ellipsis);
    out
}
