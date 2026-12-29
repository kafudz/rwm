//! Bar rendering: `Bar::draw` and its pixel helpers.

use super::*;
use crate::config::Colors;
use crate::util::{clamp_u16, Rect};

/// Everything `Bar::draw` needs besides the bar itself. The bar issues no
/// property requests while drawing (the old per-draw `_NET_WM_NAME` delete
/// was a redundant round-trip), so no `Atoms` are passed.
pub struct BarDraw<'a> {
    pub conn: &'a RustConnection,
    pub monitor: &'a Monitor,
    pub config: &'a Config,
    pub occupied: u32,
    pub urgent: u32,
    pub hide_vacant: bool,
    pub urgent_visible: bool,
    pub focused_tags: u32,
    pub systray_width: u32,
    pub status_width: u32,
    pub modules: &'a [ModuleValue],
    /// Focused client title for the window-title module (empty = none).
    pub title: &'a str,
    /// Focused client WM_CLASS for `{class}` in the title format.
    pub title_class: &'a str,
    pub is_selected: bool,
    pub clock_text: &'a str,
    pub network_text: &'a str,
    pub network_span: Option<(i32, u32)>,
    pub active_popup: Option<PopupAnchor>,
    /// Box `(x, width)` of the item under the pointer, drawn lit.
    pub hover: Option<(i32, u32)>,
}

/// Outcome of `draw_network_labels`: the label cluster's left edge, the
/// popup overline span for status icons, the updated right boundary for
/// the centre group, and the network span itself.
struct NetworkLabels {
    network_left: Option<i32>,
    status_overline: Option<(i32, u32)>,
    right_limit: i32,
    net: Option<(i32, u32)>,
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
    urgent: u32,
    hide_vacant: bool,
    urgent_visible: bool,
    focused_tags: u32,
    tray: u32,
    status_width: u32,
    modules: &'a [ModuleValue],
    title: &'a str,
    title_class: &'a str,
    is_selected: bool,
    clock_text: &'a str,
    network_text: &'a str,
    network_span: Option<(i32, u32)>,
    active_popup: Option<PopupAnchor>,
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
            urgent,
            hide_vacant,
            urgent_visible,
            focused_tags,
            systray_width,
            status_width,
            modules,
            title,
            title_class,
            is_selected,
            clock_text,
            network_text,
            network_span,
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
            urgent,
            hide_vacant,
            urgent_visible,
            focused_tags,
            tray,
            status_width,
            modules,
            title,
            title_class,
            is_selected,
            clock_text,
            network_text,
            network_span,
            active_popup,
        };

        let mut x = 0i32;
        if config.theme.show_launcher {
            state.draw_menu_button(&mut x);
        }
        if config.theme.show_tags {
            state.draw_tags(&mut x);
        }
        if config.theme.show_layout {
            state.draw_layout_symbol(&mut x);
        }
        let status_x = state.draw_status_area(x);
        let NetworkLabels {
            network_left,
            status_overline,
            right_limit,
            net,
        } = state.draw_network_labels(x, status_x);
        // Without the clock, Caps Lock cannot live in the clock group; the
        // legacy right-side cluster keeps it visible.
        let center_caps = config.caps_lock_centered_with_clock() && config.theme.show_clock;
        let (caps_left, mut right_limit) =
            state.draw_caps_launcher(x, status_x, right_limit, net, center_caps);

        // Legacy dynamic mode anchors the clock/tray group to the full bar
        // midpoint. In after-Caps mode the tray is part of the right-side
        // controls, so the clock is balanced independently.
        // Preserve the old reserved-space behavior only for legacy modes.
        if tray > 1
            && !config.systray_after_caps_lock_active()
            && !config.systray_centered
            && config.systray_before_network
        {
            let gap = self
                .scaled_px(config.systray_network_gap)
                .min(i32::MAX as u32) as i32;
            let anchor = caps_left.or(network_left).unwrap_or(status_x);
            let tray_left = anchor
                .saturating_sub(tray.min(i32::MAX as u32) as i32)
                .saturating_sub(gap);
            right_limit = right_limit.min(tray_left.saturating_sub(gap).max(0));
        }

        let (clock_span, dynamic_layout) = state.compute_clock_span(x, right_limit, center_caps);
        let clock_overline = state.draw_clock(x, clock_span, dynamic_layout);
        state.draw_overlines(clock_overline, status_overline);
        if let Some(span) = hover {
            light_span(state.pixels.as_mut_slice(), width, span);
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
                self.c.sel_border,
            );
        }
        *x_out += self.bar.menu_button_width(self.config) as i32;
    }

    fn draw_tags(&mut self, x_out: &mut i32) {
        let width = self.width;
        let height = self.height;
        let c = self.c;
        let wfont = self.wfont;
        let wlrpad = self.wlrpad;
        let hide_vacant = self.hide_vacant;
        let occupied = self.occupied;
        let urgent = self.urgent;
        let urgent_visible = self.urgent_visible;
        let focused_tags = self.focused_tags;
        let is_selected = self.is_selected;
        let monitor = self.monitor;
        let config = self.config;
        let mut x = *x_out;
        for (i, &label) in config.tags.iter().enumerate() {
            let w = self.bar.workspace_text_width(label) + wlrpad;
            let mask = 1u32 << i;
            let selected = monitor.selected_tags & mask != 0;
            if hide_vacant && occupied & mask == 0 && !selected {
                continue;
            }
            let (fg, bg) = if selected {
                (c.sel_fg, c.sel_bg)
            } else {
                (
                    self.config.theme.tags_fg.unwrap_or(c.norm_fg),
                    self.config.theme.tags_bg.unwrap_or(c.norm_bg),
                )
            };
            // Urgent tags blink: the caller flips `urgent_visible` once a
            // second, so an urgent tag alternates inverted/normal.
            let invert = urgent_visible && urgent & mask != 0;
            self.text_box(x, w, label, TextColors { fg, bg, invert }, wfont, wlrpad);
            if selected {
                self.underline_box(x, w);
            }

            if occupied & mask != 0 {
                let boxs = (wlrpad / 9).max(1) as i32;
                let boxw = (wlrpad / 6 + 2).max(2);
                let color = if invert { bg } else { fg };
                let sx = x + boxs;
                let sy = boxs;
                let filled = is_selected && focused_tags & mask != 0;
                if filled {
                    FontSet::fill_rect(
                        Canvas::new(&mut *self.pixels, width, height),
                        sx,
                        sy,
                        boxw,
                        boxw,
                        color,
                    );
                } else {
                    FontSet::fill_rect(
                        Canvas::new(&mut *self.pixels, width, height),
                        sx,
                        sy,
                        boxw,
                        1,
                        color,
                    );
                    FontSet::fill_rect(
                        Canvas::new(&mut *self.pixels, width, height),
                        sx,
                        sy + boxw as i32 - 1,
                        boxw,
                        1,
                        color,
                    );
                    FontSet::fill_rect(
                        Canvas::new(&mut *self.pixels, width, height),
                        sx,
                        sy,
                        1,
                        boxw,
                        color,
                    );
                    FontSet::fill_rect(
                        Canvas::new(&mut *self.pixels, width, height),
                        sx + boxw as i32 - 1,
                        sy,
                        1,
                        boxw,
                        color,
                    );
                }
            }
            x += w as i32;
        }

        *x_out = x;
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

    fn draw_status_area(&mut self, x: i32) -> i32 {
        let width = self.width;
        let height = self.height;
        let c = self.c;
        let lrpad = self.bar.lrpad();
        let config = self.config;
        let is_selected = self.is_selected;
        let status_width = self.status_width;
        let modules = self.modules;
        let monitor = self.monitor;
        // Free strip up to the status slot: clear it, then (when enabled)
        // draw the focused window's title Polybar-style. The tray overlays
        // its clock-adjacent slot in a separate X window.
        let status_reserved = if is_selected {
            status_width.min(width)
        } else {
            0
        };
        let gap = if status_reserved > 0 {
            self.bar.scaled_px(config.status_gap).min(width) as i32
        } else {
            0
        };
        let status_x = (width as i32 - status_reserved as i32 - gap).max(x);

        if status_x > x && config.show_window_title && config.theme.show_title {
            FontSet::fill_rect(
                Canvas::new(&mut *self.pixels, width, height),
                x,
                0,
                (status_x - x) as u32,
                height,
                self.config.theme.title_bg.unwrap_or(c.norm_bg),
            );
            self.draw_window_title(x, status_x);
        }
        if is_selected && status_reserved > 0 {
            let external_width =
                if !config.theme.show_status || monitor.status_text.trim().is_empty() {
                    0
                } else {
                    crate::util::effective_status_width(
                        self.bar.text_width(&monitor.status_text),
                        lrpad,
                    )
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
                    &monitor.status_text,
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
            let module_right = (width as i32 - gap).max(module_left);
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

        status_x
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
        let formatted = self
            .config
            .title_format
            .replace("{title}", self.title)
            .replace(
                "{class}",
                if self.title_class.is_empty() {
                    "Window"
                } else {
                    self.title_class
                },
            );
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

    fn draw_network_labels(&mut self, x: i32, status_x: i32) -> NetworkLabels {
        let width = self.width;
        let height = self.height;
        let c = self.c;
        let network_span = self.network_span;
        let network_text = self.network_text;
        let active_popup = self.active_popup;
        // Compact status labels are right-aligned immediately left of the
        // status area. In dynamic-centre mode Caps Lock joins the clock group
        // (and the tray only when centred); otherwise it remains in the
        // launcher/status control cluster.
        let mut right_limit = status_x;
        let net = if self.config.theme.show_network {
            network_span.filter(|&(nx, _)| nx >= x)
        } else {
            None
        };
        let network_left = net.map(|(nx, nw)| {
            FontSet::fill_rect(
                Canvas::new(&mut *self.pixels, width, height),
                nx,
                0,
                nw,
                height,
                c.norm_bg,
            );
            self.bar.draw_status_labels(
                Canvas::new(&mut *self.pixels, width, height),
                nx,
                network_text,
                c.norm_fg,
                c.sel_border,
            );
            right_limit = right_limit.min(nx);
            nx
        });
        let status_overline = match (active_popup, net) {
            (Some(PopupAnchor::Status(icon)), Some(span)) => {
                status_label_index_for(network_text, icon)
                    .and_then(|index| self.bar.status_label_span(span, network_text, index))
            }
            _ => None,
        };

        NetworkLabels {
            network_left,
            status_overline,
            right_limit,
            net,
        }
    }

    fn draw_caps_launcher(
        &mut self,
        x: i32,
        status_x: i32,
        mut right_limit: i32,
        net: Option<(i32, u32)>,
        center_caps: bool,
    ) -> (Option<i32>, i32) {
        let width = self.width;
        let height = self.height;
        let c = self.c;
        let config = self.config;
        let clock_text = self.clock_text;
        let tray = self.tray;
        // Caps Lock is drawn here only in legacy layouts; in the default
        // layout its measured cell is supplied by the dynamic Caps/clock
        // centre group.
        let caps_left = {
            let caps_lock = clock_text_parts(clock_text).is_some_and(|(_, caps)| caps);
            let (caps, _) = self
                .bar
                .status_icon_prefix_spans(net, status_x, tray, config, caps_lock);
            let (caps_x, caps_sz) = caps;
            if !center_caps && caps_lock && caps_x >= x && config.theme.show_caps {
                let glyph_color = c.sel_border;
                if let Some(glyph) = CAPS_ICON.chars().next() {
                    self.bar.font.draw_icon_at_baseline(
                        Canvas::new(&mut *self.pixels, width, height),
                        Rect::new(caps_x, self.bar.font.baseline_y(height), caps_sz, caps_sz),
                        glyph,
                        glyph_color,
                    );
                }
            }
            // A hidden module contributes no right-side reservation: when
            // Caps is toggled off the launcher (if visible) becomes the
            // boundary, and when the launcher is hidden too the status area
            // remains the only constraint.
            if !center_caps && config.theme.show_caps {
                right_limit = right_limit.min(caps_x.max(0));
            }
            (!center_caps && config.theme.show_caps).then_some(caps_x)
        };

        (caps_left, right_limit)
    }

    fn compute_clock_span(
        &self,
        x: i32,
        right_limit: i32,
        center_caps: bool,
    ) -> (Option<(i32, u32)>, Option<CenterModuleLayout>) {
        let config = self.config;
        let tray = self.tray;
        let clock_text = self.clock_text;
        let full_width = self.monitor.bar_width;
        let width = self.width;
        if !config.theme.show_clock {
            return (None, None);
        }
        // The dynamic center module anchors the clock (and in legacy mode its
        // tray) to the monitor midpoint. In after-Caps mode, the separate tray
        // is accounted for by the right-side control cluster. Drawing and click
        // handling share the same measured geometry.
        let dynamic_center = config.dynamic_center_module;
        let dynamic_layout = if dynamic_center {
            let active_tray = if config.show_systray
                && config.systray_centered
                && !config.systray_after_caps_lock_active()
            {
                tray
            } else {
                0
            };
            let tray_gap = if active_tray > 1 {
                self.bar.scaled_px(config.systray_network_gap)
            } else {
                0
            };
            if center_caps {
                self.bar.center_module_layout_with_caps(
                    CenterCapsInput {
                        left: x,
                        right: right_limit,
                        full_width: width,
                        tray_width: active_tray,
                        tray_gap,
                        caps_width: if config.theme.show_caps {
                            self.bar.caps_icon_size()
                        } else {
                            0
                        },
                        caps_gap: self.bar.scaled_px(config.systray_network_gap),
                    },
                    clock_text,
                )
            } else {
                self.bar.center_module_layout(
                    x,
                    right_limit,
                    width,
                    clock_text,
                    active_tray,
                    tray_gap,
                )
            }
        } else {
            None
        };
        let clock_span = if dynamic_center {
            dynamic_layout.map(|layout| layout.clock_span)
        } else {
            self.bar
                .clock_span(full_width, clock_text)
                .filter(|(cx, cw)| {
                    *cx >= x
                        && cx.saturating_add(*cw as i32) <= right_limit
                        && cx.saturating_add(*cw as i32) <= width as i32
                })
        };
        (clock_span, dynamic_layout)
    }

    fn draw_clock(
        &mut self,
        x: i32,
        clock_span: Option<(i32, u32)>,
        dynamic_layout: Option<CenterModuleLayout>,
    ) -> Option<(i32, u32)> {
        let width = self.width;
        let height = self.height;
        let c = self.c;
        let wlrpad = self.wlrpad;
        let clock_text = self.clock_text;
        if let Some((caps_x, caps_sz)) = dynamic_layout.and_then(|layout| layout.caps_span) {
            if caps_x >= x && self.config.theme.show_caps {
                // The centre layout only reports a Caps span while Caps
                // Lock is active, so this is always the locked indicator.
                let glyph_color = c.sel_bg;
                if let Some(glyph) = CAPS_ICON.chars().next() {
                    self.bar.font.draw_icon_at_baseline(
                        Canvas::new(&mut *self.pixels, width, height),
                        Rect::new(caps_x, self.bar.font.baseline_y(height), caps_sz, caps_sz),
                        glyph,
                        glyph_color,
                    );
                }
            }
        }

        let mut clock_overline = None;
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
                            c.sel_border,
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
                let drawn = pen.saturating_sub(separator as i32).saturating_sub(start);
                clock_overline = Some((start, drawn.max(0) as u32));
            } else {
                clock_overline = Some((
                    cx.saturating_add(left_pad.min(i32::MAX as u32) as i32),
                    self.bar.clock_font().text_width(clock_text),
                ));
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

        clock_overline
    }

    fn draw_overlines(
        &mut self,
        clock_overline: Option<(i32, u32)>,
        status_overline: Option<(i32, u32)>,
    ) {
        let width = self.width;
        let height = self.height;
        let c = self.c;
        let active_popup = self.active_popup;
        let config = self.config;
        let launcher_overline = config
            .theme
            .show_launcher
            .then(|| self.bar.menu_icon_span());
        let overline = popup_overline_span(
            active_popup,
            clock_overline,
            launcher_overline,
            status_overline,
        );
        if let Some((ox, ow)) = overline {
            FontSet::fill_rect(
                Canvas::new(&mut *self.pixels, width, height),
                ox,
                POPUP_OVERLINE_Y,
                ow,
                self.bar.scaled_px(POPUP_OVERLINE_HEIGHT),
                c.sel_bg,
            );
        }
        // Permanent themed overline across the full bar width.
        if let Some(color) = config.theme.overline_color {
            FontSet::fill_rect(
                Canvas::new(&mut *self.pixels, width, height),
                0,
                0,
                width,
                config.theme.overline_height,
                color,
            );
        }
    }
}

/// Mix a column of the finished frame toward white, so the hovered item
/// stands out whatever it draws.
pub(crate) fn light_span(pixels: &mut [u32], width: u32, (x, w): (i32, u32)) {
    let width = width as usize;
    if width == 0 {
        return;
    }
    let from = usize::try_from(x.max(0)).unwrap_or(0).min(width);
    let to = usize::try_from(i64::from(x) + i64::from(w))
        .unwrap_or(0)
        .min(width);
    let lift = |v: u32| v + (255 - v) * 15 / 100;
    for row in pixels.chunks_exact_mut(width) {
        for pixel in &mut row[from..to.max(from)] {
            let p = *pixel;
            *pixel = (p & 0xff00_0000)
                | (lift((p >> 16) & 0xff) << 16)
                | (lift((p >> 8) & 0xff) << 8)
                | lift(p & 0xff);
        }
    }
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
