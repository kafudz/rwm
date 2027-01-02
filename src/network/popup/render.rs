//! Popup rendering: metrics, hit-testing and pixmap drawing.

#![allow(clippy::cast_possible_truncation)]
use super::*;
use crate::util::{clamp_i16, clamp_u16};

pub(super) struct Metrics {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) rows: Vec<RowSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RowSpan {
    top: u32,
    height: u32,
}

pub(super) fn is_section_start(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Label
            | Kind::Header
            | Kind::WifiHeader
            | Kind::VolumeHeader
            | Kind::MicrophoneHeader
            | Kind::BatteryHeader
            | Kind::OutputHeader
            | Kind::BluetoothHeader
            | Kind::PowerHeader
    )
}

pub(super) fn is_track(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::VolumeSlider
            | Kind::MicrophoneSlider
            | Kind::BrightnessSlider
            | Kind::TextSlider
            | Kind::BatteryBar
    )
}

pub(super) fn track_center(kind: Kind, row_mid: i32) -> i32 {
    if matches!(
        kind,
        Kind::VolumeSlider | Kind::MicrophoneSlider | Kind::BrightnessSlider | Kind::TextSlider
    ) {
        row_mid.saturating_sub(SLIDER_VERTICAL_OFFSET)
    } else {
        row_mid
    }
}

impl Metrics {
    pub(super) fn new(font: &FontSet, lines: &[Line], available_width: u32) -> Self {
        let pad_y = ui_px(PAD_Y);
        let row_pad = ui_px(ROW_VERTICAL_PADDING);
        let section_gap = ui_px(SECTION_GAP);
        let track_extra = ui_px(TRACK_ROW_EXTRA);
        let action_extra = ui_px(ACTION_ROW_EXTRA);
        let pbtn_gap = ui_px(POWER_BUTTON_GAP);
        let pbtn_v_inset = ui_px(POWER_BUTTON_VERTICAL_INSET);
        let pbtn_h_extra = ui_px(POWER_BUTTON_HEIGHT_EXTRA);

        let base = font.height + row_pad * 2;
        let mut rows = Vec::with_capacity(lines.len());
        let mut y = pad_y;
        for (i, l) in lines.iter().enumerate() {
            if i > 0 && is_section_start(l.kind) {
                y = y.saturating_add(if l.kind == Kind::Label {
                    section_gap * 2
                } else {
                    section_gap
                });
            }
            let height = if is_track(l.kind) {
                base.saturating_add(track_extra)
            } else if matches!(l.kind, Kind::Action | Kind::BluetoothScan) {
                base.saturating_add(action_extra)
            } else if matches!(
                l.kind,
                Kind::Active
                    | Kind::WifiAccessPoint
                    | Kind::Output
                    | Kind::OutputActive
                    | Kind::BtDevice
                    | Kind::BtDeviceActive
                    | Kind::BtDeviceLowBattery
            ) {
                base.saturating_add(action_extra.max(ui_px(8)))
            } else if l.kind == Kind::Chips {
                font.height + ui_px(CHIP_PAD) * 2
            } else if l.kind == Kind::ScreenHeader {
                font.height * 2 + ui_px(CHIP_PAD) * 2
            } else if l.kind == Kind::Layout {
                ui_px(LAYOUT_HEIGHT)
            } else if l.kind == Kind::PowerButtons {
                (font.height + pbtn_h_extra) * POWER_BUTTON_ROWS
                    + pbtn_gap * (POWER_BUTTON_ROWS - 1)
                    + pbtn_v_inset * 2
            } else {
                base
            };
            rows.push(RowSpan { top: y, height });
            y = y.saturating_add(height);
        }
        let height = if rows.is_empty() {
            pad_y * 2
        } else {
            y + pad_y
        };
        let min_w = if lines.iter().any(|l| l.kind == Kind::ScreenHeader) {
            ui_px(SCREEN_MIN_WIDTH)
        } else {
            ui_px(MIN_WIDTH)
        };
        let text = crate::dpi::text_factor().max(1.0);
        let max_w = ((ui_px(MAX_WIDTH) as f32 * text) as u32).max(min_w);
        let width = Self::content_width(font, lines)
            .clamp(min_w, max_w)
            .min(available_width.max(1));
        Self {
            width,
            height,
            rows,
        }
    }

    pub(super) fn content_width(font: &FontSet, lines: &[Line]) -> u32 {
        let pad = ui_px(PAD);
        let track_inset = ui_px(TRACK_INSET);
        let icon_col = icon_column();
        let detail_gap = ui_px(DETAIL_GAP);
        let track_min_w = ui_px(TRACK_MIN_WIDTH);

        let grid_width = lines.iter().fold(0u32, |widest, l| {
            let cell = l
                .chips
                .iter()
                .fold(0u32, |cell, chip| cell.max(font.text_width(&chip.label)));
            if l.kind != Kind::Chips || cell == 0 {
                return widest;
            }
            let cell = cell + ui_px(CHIP_PAD) * 2;
            widest.max(cell * l.columns + ui_px(CHIP_GAP) * (l.columns - 1) + pad * 2)
        });
        let track_min_w = track_min_w.max(grid_width);
        let row_width = lines.iter().fold(0u32, |widest, l| {
            let text_x = if matches!(l.kind, Kind::BatteryEstimate | Kind::BatteryInfo) {
                pad.saturating_add(track_inset)
            } else if l.icon.is_empty() {
                pad
            } else {
                pad.saturating_add(icon_col)
            };
            let detail = reserved_detail(l);
            let detail_width = if detail.is_empty() {
                0
            } else {
                font.text_width(detail).saturating_add(detail_gap)
            };
            let required = text_x
                .saturating_add(font.text_width(reserved_text(l)))
                .saturating_add(detail_width)
                .saturating_add(pad);
            widest.max(required)
        });
        if !lines.iter().any(|l| l.kind == Kind::PowerButtons) {
            return row_width.max(track_min_w);
        }
        let pbtn_gap = ui_px(POWER_BUTTON_GAP);
        let pbtn_text_gap = ui_px(POWER_BUTTON_TEXT_GAP);
        let pbtn_h_inset = ui_px(POWER_BUTTON_HORIZONTAL_INSET);
        let power_label = Power::ALL.iter().fold(0u32, |widest, action| {
            let width = font
                .text_width(action.icon())
                .saturating_add(pbtn_text_gap)
                .saturating_add(font.text_width(action.label()));
            widest.max(width)
        });
        let button_grid = power_label
            .saturating_add(pbtn_h_inset.saturating_mul(2))
            .saturating_mul(POWER_BUTTON_COLS)
            .saturating_add(pbtn_gap * (POWER_BUTTON_COLS - 1))
            .saturating_add(pad * 2);
        row_width.max(button_grid).max(track_min_w)
    }

    pub(super) fn row_at(&self, y: i32) -> Option<usize> {
        let pad_y = ui_px(PAD_Y);
        if y < pad_y as i32 {
            return None;
        }
        let y = y as u32;
        self.rows
            .iter()
            .position(|r| y >= r.top && y < r.top.saturating_add(r.height))
    }

    pub(super) fn contains(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && x < self.width as i32 && y < self.height as i32
    }
}

/// The icon column widens with larger text, so icons do not touch labels.
fn icon_column() -> u32 {
    (ui_px(ICON_COL) as f32 * crate::dpi::text_factor().max(1.0)).round() as u32
}

const TEXT_LAST_STOP: u32 = crate::display::TEXT_SCALES.len() as u32 - 1;

/// Position of a text size on its slider.
fn text_stop(percent: u32) -> u32 {
    crate::display::TEXT_SCALES
        .iter()
        .position(|&s| s == percent)
        .unwrap_or(1) as u32
}

fn draw_label(canvas: Canvas, font: &FontSet, (x, y): (i32, i32), text: &str, color: u32) {
    let width = font.text_width(text);
    font.draw_text_at(
        canvas,
        TextPlacement {
            x,
            y,
            width: width + 2,
            lpad: 0,
        },
        text,
        color,
    );
}

/// A filled disc with a soft edge.
fn fill_circle(canvas: Canvas, (cx, cy): (i32, i32), radius: u32, color: u32) {
    let Canvas { buf, w, h } = canvas;
    let r = radius as i32;
    for y in (cy - r).max(0)..(cy + r + 1).min(h as i32) {
        for x in (cx - r).max(0)..(cx + r + 1).min(w as i32) {
            let distance = f64::from(x - cx).hypot(f64::from(y - cy));
            let cover = (f64::from(r) + 0.5 - distance).clamp(0.0, 1.0);
            let pixel = &mut buf[(y as u32 * w + x as u32) as usize];
            *pixel = mix(*pixel, color, cover as f32);
        }
    }
}

/// Where button `index` of `line`, drawn as row `row`, is.
pub(super) fn chip_rect(m: &Metrics, row: usize, line: &Line, index: usize) -> Option<Rect> {
    let span = m.rows.get(row)?;
    let pad = ui_px(PAD);
    let gap = ui_px(CHIP_GAP);
    let index = index as u32;
    match line.kind {
        // Square buttons at the right of the header.
        Kind::ScreenHeader => {
            let side = span.height.saturating_sub(gap * 2);
            let after = (line.chips.len() as u32).saturating_sub(index);
            Some(Rect::new(
                m.width.saturating_sub(pad + after * (side + gap) - gap) as i32,
                (span.top + gap) as i32,
                side,
                side,
            ))
        }
        // The desktop, shrunk to fit and centred.
        Kind::Layout => {
            let areas = || line.chips.iter().filter_map(|c| c.area);
            let left = areas().map(|a| a.0).min()?;
            let top = areas().map(|a| a.1).min()?;
            let right = areas().map(|a| a.0 + a.2 as i32).max()?;
            let bottom = areas().map(|a| a.1 + a.3 as i32).max()?;
            let (all_w, all_h) = ((right - left).max(1) as f32, (bottom - top).max(1) as f32);
            let room_w = m.width.saturating_sub(pad * 2) as f32;
            let scale = (room_w * 0.8 / all_w).min(span.height as f32 / all_h);
            let (x, y, w, h) = line.chips.get(index as usize)?.area?;
            let x0 = pad as f32 + (room_w - all_w * scale) / 2.0;
            let y0 = span.top as f32 + (span.height as f32 - all_h * scale) / 2.0;
            Some(Rect::new(
                (x0 + (x - left) as f32 * scale) as i32 + 1,
                (y0 + (y - top) as f32 * scale) as i32 + 1,
                ((w as f32 * scale) as u32).saturating_sub(2),
                ((h as f32 * scale) as u32).saturating_sub(2),
            ))
        }
        _ => {
            let columns = line.columns.max(1);
            let width = m.width.saturating_sub(pad * 2 + gap * (columns - 1)) / columns;
            Some(Rect::new(
                (pad + index * (width + gap)) as i32,
                (span.top + gap / 2) as i32,
                width,
                span.height.saturating_sub(gap),
            ))
        }
    }
}

/// The button of row `row` under the pointer.
pub(super) fn chip_at(m: &Metrics, row: usize, line: &Line, x: i32, y: i32) -> Option<usize> {
    (0..line.chips.len()).find(|&index| {
        chip_rect(m, row, line, index)
            .is_some_and(|r| x >= r.x && x < r.x + r.w as i32 && y >= r.y && y < r.y + r.h as i32)
    })
}

pub(super) fn track_bounds(m: &Metrics) -> (i32, i32) {
    let pad = ui_px(PAD);
    let track_inset = ui_px(TRACK_INSET);
    (
        (pad + track_inset) as i32,
        (m.width - pad - track_inset) as i32,
    )
}

pub(super) fn current_percent(panel: &Panel, target: Target) -> Option<u32> {
    match target {
        Target::Volume => panel.vol.map(|v| v.percent),
        Target::Microphone => panel.mic.map(|v| v.percent),
        Target::Brightness => panel.bright,
        Target::Text => Some(text_stop(panel.text) * 100 / TEXT_LAST_STOP),
    }
}

pub(super) fn apply_target(panel: &mut Panel, target: Target, percent: u32) {
    match target {
        Target::Volume => {
            if let Some(v) = panel.vol.as_mut() {
                let percent = percent.min(100);
                if v.percent != percent {
                    if set_volume(percent) {
                        v.percent = percent;
                    } else if let Some(actual) = read_volume() {
                        *v = actual;
                    }
                }
            }
        }
        Target::Microphone => {
            if let Some(v) = panel.mic.as_mut() {
                let percent = percent.min(100);
                if v.percent != percent {
                    if set_microphone(percent) {
                        v.percent = percent;
                    } else if let Some(actual) = read_microphone() {
                        *v = actual;
                    }
                }
            }
        }
        // Applied when the slider is let go: it restarts the window manager.
        Target::Text => {
            let stop = (percent.min(100) * TEXT_LAST_STOP + 50) / 100;
            panel.text = crate::display::TEXT_SCALES[stop as usize];
        }
        Target::Brightness => {
            if let Some(b) = panel.bright.as_mut() {
                let percent = percent.clamp(5, 100);
                if *b != percent {
                    if set_brightness(percent) {
                        *b = percent;
                    } else if let Some(actual) = read_brightness() {
                        *b = actual;
                    }
                }
            }
        }
    }
}

pub(super) fn popup_origin(
    area: Rect,
    bottom: bool,
    anchor_center: Option<i32>,
    m: &Metrics,
    screen_w: u32,
    screen_h: u32,
) -> (i16, i16) {
    let edge_gap = ui_px(EDGE_GAP);
    let x = match anchor_center {
        Some(centre) => centre.saturating_sub((m.width / 2) as i32),
        None => area.x.saturating_add(edge_gap as i32),
    };
    let y = if bottom {
        area.y
            .saturating_add(area.h as i32)
            .saturating_sub((m.height + edge_gap) as i32)
    } else {
        area.y.saturating_add(edge_gap as i32)
    };
    let max_x = screen_w.saturating_sub(m.width) as i32;
    let max_y = screen_h.saturating_sub(m.height) as i32;
    (
        clamp_i16(x.clamp(0, max_x) as i64),
        clamp_i16(y.clamp(0, max_y) as i64),
    )
}

pub(super) fn draw_track(
    canvas: Canvas,
    (x0, x1): (i32, i32),
    mid: i32,
    percent: u32,
    fill: u32,
    empty: u32,
    knob: Option<u32>,
) {
    let Canvas { buf: pixels, w, h } = canvas;
    let len = (x1 - x0).max(1);
    let thickness = ui_px(TRACK_THICKNESS);
    let track_top = mid.saturating_sub((thickness / 2) as i32);
    FontSet::fill_rect(
        Canvas::new(pixels, w, h),
        x0,
        track_top,
        len as u32,
        thickness,
        empty,
    );
    let end = x0 + (i64::from(len) * i64::from(percent.min(100)) / 100) as i32;
    let filled = (end - x0).max(0) as u32;
    if filled > 0 {
        FontSet::fill_rect(
            Canvas::new(pixels, w, h),
            x0,
            track_top,
            filled,
            thickness,
            fill,
        );
    }
    if let Some(color) = knob {
        let handle_h = ui_px(SLIDER_HANDLE_HEIGHT);
        let handle_top = mid.saturating_sub((handle_h / 2) as i32);
        FontSet::fill_rect(
            Canvas::new(pixels, w, h),
            end,
            handle_top,
            SLIDER_HANDLE_WIDTH,
            handle_h,
            color,
        );
    }
}

pub(super) fn power_button_rect(
    m: &Metrics,
    row_index: usize,
    index: usize,
    font_height: u32,
) -> Option<(i32, i32, u32, u32)> {
    let pad = ui_px(PAD);
    let pbtn_gap = ui_px(POWER_BUTTON_GAP);
    let pbtn_v_inset = ui_px(POWER_BUTTON_VERTICAL_INSET);
    let pbtn_h_extra = ui_px(POWER_BUTTON_HEIGHT_EXTRA);

    let row = *m.rows.get(row_index)?;
    let col = index as u32 % POWER_BUTTON_COLS;
    let button_row = index as u32 / POWER_BUTTON_COLS;
    let gap = pbtn_gap * (POWER_BUTTON_COLS - 1);
    let button_w = m.width.saturating_sub(pad * 2 + gap) / POWER_BUTTON_COLS;
    let button_h = font_height + pbtn_h_extra;
    let x = pad + col * (button_w + pbtn_gap);
    let y = row.top + pbtn_v_inset + button_row * (button_h + pbtn_gap);
    Some((x as i32, y as i32, button_w, button_h))
}

pub(super) fn power_action_at(
    m: &Metrics,
    row_index: usize,
    x: i32,
    y: i32,
    font_height: u32,
) -> Option<Power> {
    Power::ALL.iter().enumerate().find_map(|(i, action)| {
        let (bx, by, bw, bh) = power_button_rect(m, row_index, i, font_height)?;
        (x >= bx && x < bx + bw as i32 && y >= by && y < by + bh as i32).then_some(*action)
    })
}

/// A rounded box with an outline: `edge` colour `thickness` pixels wide around
/// a `face` fill. `outside` is the colour behind the box, which shows through
/// the cut corners.
pub(crate) fn draw_bordered_box(
    canvas: Canvas,
    rect: Rect,
    thickness: u32,
    face: u32,
    edge: u32,
    outside: u32,
) {
    let Canvas { buf: pixels, w, h } = canvas;
    let Rect { x, y, w: bw, h: bh } = rect;
    FontSet::fill_rect(Canvas::new(pixels, w, h), x, y, bw, bh, edge);
    let t = thickness.min(bw / 2).min(bh / 2);
    if bw > 2 * t && bh > 2 * t {
        let (ix, iy) = (x + t as i32, y + t as i32);
        let (iw, ih) = (bw - 2 * t, bh - 2 * t);
        FontSet::fill_rect(Canvas::new(pixels, w, h), ix, iy, iw, ih, face);
        // The inner corners fade into the outline instead of the background.
        round_corners(Canvas::new(pixels, w, h), Rect::new(ix, iy, iw, ih), edge);
    }
    round_corners(Canvas::new(pixels, w, h), Rect::new(x, y, bw, bh), outside);
}

/// The outline every popup has.
pub(crate) fn accent_frame(canvas: Canvas, thickness: u32, color: u32) {
    let Canvas { buf, w, h } = canvas;
    let t = thickness.max(1);
    for (x, y, bw, bh) in [
        (0, 0, w, t),
        (0, h.saturating_sub(t) as i32, w, t),
        (0, 0, t, h),
        (w.saturating_sub(t) as i32, 0, t, h),
    ] {
        FontSet::fill_rect(Canvas::new(buf, w, h), x, y, bw, bh, color);
    }
}

/// A square box with an outline.
fn outlined_box(canvas: Canvas, rect: Rect, thickness: u32, face: u32, edge: u32) {
    let Canvas { buf, w, h } = canvas;
    FontSet::fill_rect(Canvas::new(buf, w, h), rect.x, rect.y, rect.w, rect.h, edge);
    FontSet::fill_rect(
        Canvas::new(buf, w, h),
        rect.x + thickness as i32,
        rect.y + thickness as i32,
        rect.w.saturating_sub(thickness * 2),
        rect.h.saturating_sub(thickness * 2),
        face,
    );
}

pub(super) fn draw(
    surface: PopupSurface,
    window: Window,
    m: &Metrics,
    lines: &[Line],
    panel: Panel,
    pending_power: Option<Power>,
) -> Result<()> {
    let PopupSurface {
        conn,
        gc,
        font,
        root_depth,
    } = surface;
    let pad = ui_px(PAD);
    let section_gap = ui_px(SECTION_GAP);
    let icon_col = icon_column();
    let detail_gap = ui_px(DETAIL_GAP);
    let switch_w = ui_px(SWITCH_W);
    let switch_h = ui_px(SWITCH_H);
    let popup_icon_sz = ui_px(POPUP_ICON_SIZE);
    let pbtn_text_gap = ui_px(POWER_BUTTON_TEXT_GAP);

    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;
    let dim = mix(bg, colors.norm_fg, 0.55);
    let accent = colors.sel_bg & 0x00ff_ffff;
    let rule = mix(bg, colors.norm_fg, 0.18);
    let selected_bg = mix(bg, colors.norm_fg, 0.17);
    let empty = mix(bg, colors.norm_fg, 0.22);
    let bright_fill = mix(accent, colors.sel_fg, 0.5);
    // Outline of the buttons and switches, so they read as controls.
    let control_edge = mix(bg, colors.norm_fg, 0.4);
    let edge_px = ui_px(1).max(1);
    let (w, h) = (m.width, m.height);

    let mut pixels = vec![bg; w as usize * h as usize];
    accent_frame(Canvas::new(&mut pixels, w, h), edge_px * 2, accent);

    let text_x = (pad + icon_col) as i32;
    let right_edge = (w - pad) as i32;
    let bounds = track_bounds(m);
    for (i, l) in lines.iter().enumerate() {
        let Some(row) = m.rows.get(i) else {
            continue;
        };
        let top = row.top as i32;
        let row_h = row.height;
        let mid = top + row_h as i32 / 2;
        let fg = match l.kind {
            Kind::Header
            | Kind::WifiHeader
            | Kind::PowerHeader
            | Kind::VolumeHeader
            | Kind::MicrophoneHeader
            | Kind::BatteryHeader
            | Kind::OutputHeader
            | Kind::OutputActive
            | Kind::KeepMode
            | Kind::BluetoothHeader
            | Kind::BtDeviceActive
            | Kind::Active => colors.sel_fg,
            Kind::BtDeviceLowBattery => 0xff5f5f,
            Kind::Dim | Kind::BatteryEstimate | Kind::BatteryInfo => dim,
            Kind::Action | Kind::BluetoothScan => colors.sel_fg,
            _ => colors.norm_fg,
        };
        if i > 0 && is_section_start(l.kind) {
            let sep_y = top - (section_gap as i32 / 2);
            FontSet::fill_rect(
                Canvas::new(&mut pixels, w, h),
                pad as i32,
                sep_y,
                w - 2 * pad,
                1,
                rule,
            );
        }

        if l.kind == Kind::BatteryBar {
            let battery = panel
                .battery
                .map_or((0, false), |b| (b.percent, b.charging));
            let fill = match battery {
                (_, true) => 0x0050_b070,
                (0..=15, false) => 0x00d0_5050,
                _ => colors.norm_fg,
            };
            draw_track(
                Canvas::new(&mut pixels, w, h),
                bounds,
                mid,
                battery.0,
                fill,
                empty,
                None,
            );
            continue;
        }

        if matches!(
            l.kind,
            Kind::VolumeSlider | Kind::MicrophoneSlider | Kind::BrightnessSlider | Kind::TextSlider
        ) {
            let track_mid = track_center(l.kind, mid);
            let (x0, x1) = bounds;
            let len = (x1 - x0).max(1) as u32;
            let thickness = ui_px(TRACK_THICKNESS) + ui_px(1);
            let ty = track_mid - (thickness / 2) as i32;
            let mut muted = false;
            let (percent, segments) = match l.kind {
                Kind::TextSlider => (text_stop(panel.text) * 100 / TEXT_LAST_STOP, TEXT_LAST_STOP),
                Kind::BrightnessSlider => (panel.bright.unwrap_or(0).min(100), 1),
                _ => {
                    let volume = if l.kind == Kind::VolumeSlider {
                        panel.vol
                    } else {
                        panel.mic
                    };
                    muted = volume.is_some_and(|v| v.muted);
                    (volume.map_or(0, |v| v.percent.min(100)), 1)
                }
            };
            let fill = if muted { dim } else { colors.norm_fg };
            let knob_x = x0 + (len * percent / 100) as i32;
            let gap = if segments > 1 { ui_px(4) } else { 0 };
            for part in 0..segments {
                let start = x0 + (len * part / segments) as i32;
                let end = x0 + (len * (part + 1) / segments) as i32;
                let width = ((end - start) as u32).saturating_sub(gap);
                let filled = (knob_x - start).clamp(0, width as i32) as u32;
                for (width, color) in [(width, empty), (filled, fill)] {
                    FontSet::fill_rect(
                        Canvas::new(&mut pixels, w, h),
                        start,
                        ty,
                        width,
                        thickness,
                        color,
                    );
                }
            }
            fill_circle(
                Canvas::new(&mut pixels, w, h),
                (knob_x, track_mid),
                ui_px(KNOB_RADIUS),
                if muted { dim } else { colors.sel_fg },
            );
            continue;
        }

        if l.kind == Kind::Label {
            let y = top + (row_h.saturating_sub(font.height) / 2) as i32;
            let mut value = Cow::Borrowed(l.detail.as_str());
            if l.id == "brightness" {
                value = panel
                    .bright
                    .map(brightness_detail)
                    .unwrap_or_default()
                    .into();
            } else if l.id == "text" {
                let px = (TEXT_BASE_PX * panel.text + 50) / 100;
                value = format!("{px}px").into();
            }
            let value_x = right_edge - font.text_width(&value) as i32;
            for (x, text) in [(pad as i32, l.text.as_str()), (value_x, &*value)] {
                draw_label(Canvas::new(&mut pixels, w, h), font, (x, y), text, dim);
            }
            continue;
        }

        if l.kind == Kind::ScreenHeader {
            let icon = popup_icon_sz * 2;
            if let Some(glyph) = l.icon.chars().next() {
                font.draw_icon_fitted(
                    Canvas::new(&mut pixels, w, h),
                    Rect::new(pad as i32, mid - (icon / 2) as i32, icon, icon),
                    glyph,
                    colors.sel_fg,
                );
            }
            let x = (pad + icon + pad) as i32;
            let title_y = if l.detail.is_empty() {
                mid - (font.height / 2) as i32
            } else {
                mid - font.height as i32
            };
            draw_label(
                Canvas::new(&mut pixels, w, h),
                font,
                (x, title_y),
                &l.text,
                colors.sel_fg,
            );
            draw_label(
                Canvas::new(&mut pixels, w, h),
                font,
                (x, mid + 2),
                &l.detail,
                dim,
            );
        }

        if matches!(l.kind, Kind::ScreenHeader | Kind::Chips | Kind::Layout) {
            for (index, chip) in l.chips.iter().enumerate() {
                let Some(rect) = chip_rect(m, i, l, index) else {
                    continue;
                };
                let face = if chip.active { selected_bg } else { bg };
                // The header switcher has no outline, only a filled choice.
                let (edge, thick) = match l.kind {
                    Kind::ScreenHeader => (face, edge_px),
                    Kind::Layout if chip.active => (accent, edge_px * 2),
                    _ => (control_edge, edge_px),
                };
                FontSet::fill_rect(
                    Canvas::new(&mut pixels, w, h),
                    rect.x,
                    rect.y,
                    rect.w,
                    rect.h,
                    edge,
                );
                FontSet::fill_rect(
                    Canvas::new(&mut pixels, w, h),
                    rect.x + thick as i32,
                    rect.y + thick as i32,
                    rect.w.saturating_sub(thick * 2),
                    rect.h.saturating_sub(thick * 2),
                    face,
                );
                let fg = if chip.active {
                    colors.sel_fg
                } else {
                    colors.norm_fg
                };
                if l.kind == Kind::ScreenHeader {
                    if let Some(glyph) = chip.label.chars().next() {
                        let size = popup_icon_sz;
                        font.draw_icon_fitted(
                            Canvas::new(&mut pixels, w, h),
                            Rect::new(
                                rect.x + (rect.w.saturating_sub(size) / 2) as i32,
                                rect.y + (rect.h.saturating_sub(size) / 2) as i32,
                                size,
                                size,
                            ),
                            glyph,
                            fg,
                        );
                    }
                    continue;
                }
                let width = font.text_width(&chip.label).min(rect.w);
                let at = (
                    rect.x + ((rect.w - width) / 2) as i32,
                    rect.y + (rect.h.saturating_sub(font.height) / 2) as i32,
                );
                draw_label(Canvas::new(&mut pixels, w, h), font, at, &chip.label, fg);
            }
            continue;
        }

        if l.kind == Kind::PowerButtons {
            for (button_index, action) in Power::ALL.iter().enumerate() {
                let Some((bx, by, bw, bh)) = power_button_rect(m, i, button_index, font.height)
                else {
                    continue;
                };
                let active = pending_power == Some(*action);
                let button_bg = if active { mix(bg, DANGER, 0.45) } else { bg };
                let button_edge = if active { DANGER } else { control_edge };
                outlined_box(
                    Canvas::new(&mut pixels, w, h),
                    Rect::new(bx, by, bw, bh),
                    edge_px,
                    button_bg,
                    button_edge,
                );
                let fg = if active { 0x00ff_ffff } else { colors.sel_fg };
                let label = if active { "Confirm?" } else { action.label() };
                let icon_w = font.text_width(action.icon());
                let label_w = font.text_width(label);
                let total = icon_w + pbtn_text_gap + label_w;
                let start = bx + (bw.saturating_sub(total) / 2) as i32;
                let ty = by + (bh.saturating_sub(font.height) / 2) as i32;
                font.draw_text_at(
                    Canvas::new(&mut pixels, w, h),
                    TextPlacement {
                        x: start,
                        y: ty,
                        width: icon_w + 2,
                        lpad: 0,
                    },
                    action.icon(),
                    fg,
                );
                font.draw_text_at(
                    Canvas::new(&mut pixels, w, h),
                    TextPlacement {
                        x: start + icon_w as i32 + pbtn_text_gap as i32,
                        y: ty,
                        width: label_w + 2,
                        lpad: 0,
                    },
                    label,
                    fg,
                );
            }
            continue;
        }

        let chosen = matches!(
            l.kind,
            Kind::Active | Kind::OutputActive | Kind::BtDeviceActive
        );
        if chosen
            || matches!(
                l.kind,
                Kind::Action
                    | Kind::BluetoothScan
                    | Kind::WifiAccessPoint
                    | Kind::Output
                    | Kind::BtDevice
                    | Kind::BtDeviceLowBattery
            )
        {
            let inset = pad / 2;
            let face = if chosen { selected_bg } else { bg };
            outlined_box(
                Canvas::new(&mut pixels, w, h),
                Rect::new(
                    inset as i32,
                    top + 2,
                    w - 2 * inset,
                    row_h.saturating_sub(4),
                ),
                edge_px,
                face,
                control_edge,
            );
        }
        let y = top + (row_h.saturating_sub(font.height) / 2) as i32 - 1;
        // Section titles are small capitals; only the ones that mute on a
        // click keep their icon.
        let title = matches!(
            l.kind,
            Kind::Header
                | Kind::WifiHeader
                | Kind::PowerHeader
                | Kind::VolumeHeader
                | Kind::MicrophoneHeader
                | Kind::BatteryHeader
                | Kind::OutputHeader
                | Kind::BluetoothHeader
        );
        let fg = if title { dim } else { fg };
        let icon = if title && !matches!(l.kind, Kind::VolumeHeader | Kind::MicrophoneHeader) {
            Cow::Borrowed("")
        } else {
            Cow::Borrowed(live_icon(l, &panel))
        };
        if let Some(glyph) = icon.chars().next() {
            let icon_y = top + (row_h.saturating_sub(popup_icon_sz) / 2) as i32;
            font.draw_icon_fitted(
                Canvas::new(&mut pixels, w, h),
                Rect::new(pad as i32, icon_y, popup_icon_sz, popup_icon_sz),
                glyph,
                fg,
            );
        }
        let x = if matches!(l.kind, Kind::BatteryEstimate | Kind::BatteryInfo) {
            bounds.0
        } else if icon.is_empty() {
            pad as i32
        } else {
            text_x
        };
        let text = if title {
            Cow::Owned(live_text(l, &panel).to_uppercase())
        } else {
            live_text(l, &panel)
        };
        let is_switch = l.kind == Kind::BluetoothHeader
            || (l.kind == Kind::WifiHeader && panel.wifi_enabled.is_some());
        let detail = if is_switch {
            Cow::Borrowed("")
        } else {
            live_detail(l, &panel)
        };
        let detail_w = if detail.is_empty() {
            0
        } else {
            font.text_width(&detail) + detail_gap
        };
        if is_switch {
            let on = if l.kind == Kind::WifiHeader {
                panel.wifi_enabled == Some(true)
            } else {
                l.detail == "On"
            };
            let (sx, sy) = (
                right_edge - switch_w as i32,
                top + (row_h.saturating_sub(switch_h) / 2) as i32,
            );
            let track = if on {
                accent
            } else {
                mix(bg, colors.norm_fg, 0.3)
            };
            let switch_edge = if on { bright_fill } else { control_edge };
            draw_bordered_box(
                Canvas::new(&mut pixels, w, h),
                Rect::new(sx, sy, switch_w, switch_h),
                edge_px,
                track,
                switch_edge,
                bg,
            );
            let inset = ui_px(3).max(1);
            let knob = switch_h.saturating_sub(inset * 2).max(1);
            let kx = if on {
                sx + (switch_w - knob - inset) as i32
            } else {
                sx + inset as i32
            };
            FontSet::fill_rect(
                Canvas::new(&mut pixels, w, h),
                kx,
                sy + inset as i32,
                knob,
                knob,
                colors.sel_fg,
            );
        }
        let reserved = if is_switch { switch_w + detail_gap } else { 0 };
        let text_w = (right_edge - x - reserved as i32).max(0) as u32;
        font.draw_text_at(
            Canvas::new(&mut pixels, w, h),
            TextPlacement {
                x,
                y,
                width: text_w.saturating_sub(detail_w),
                lpad: 0,
            },
            &text,
            fg,
        );
        if !detail.is_empty() {
            let dw = font.text_width(&detail);
            let detail_fg = if chosen { colors.sel_fg } else { dim };
            font.draw_text_at(
                Canvas::new(&mut pixels, w, h),
                TextPlacement {
                    x: right_edge - dw as i32,
                    y,
                    width: dw,
                    lpad: 0,
                },
                &detail,
                detail_fg,
            );
        }
    }

    let mut image = Image::allocate_native(
        clamp_u16(w as i64),
        clamp_u16(h as i64),
        root_depth,
        conn.setup(),
    )?;
    write_pixels(&mut image, &pixels);
    present::put_image(conn, window, gc, root_depth, &image)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PromptLayout {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) row_h: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PromptHit {
    Connect,
    Cancel,
    Nothing,
}

impl PromptLayout {
    pub(super) fn new(font_height: u32, available_width: u32) -> Self {
        let pad_y = ui_px(PAD_Y);
        let row_pad = ui_px(ROW_VERTICAL_PADDING);
        let prompt_gap = ui_px(PROMPT_GAP);
        let prompt_w = ui_px(PROMPT_WIDTH);
        let prompt_min_w = ui_px(PROMPT_MIN_WIDTH);
        let row_h = font_height + 2 * row_pad;
        Self {
            width: prompt_w.min(available_width).max(prompt_min_w),
            height: 2 * pad_y + 4 * row_h + 3 * prompt_gap,
            row_h,
        }
    }

    pub(super) fn row_top(&self, index: u32) -> i32 {
        (ui_px(PAD_Y) + index * (self.row_h + ui_px(PROMPT_GAP))) as i32
    }

    pub(super) fn buttons(&self) -> [(i32, u32); 2] {
        let pad = ui_px(PAD);
        let prompt_gap = ui_px(PROMPT_GAP);
        let inner = self.width.saturating_sub(2 * pad);
        let bw = inner.saturating_sub(prompt_gap) / 2;
        [(pad as i32, bw), ((pad + bw + prompt_gap) as i32, bw)]
    }

    pub(super) fn contains(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && x < self.width as i32 && y < self.height as i32
    }

    pub(super) fn hit(&self, x: i32, y: i32) -> PromptHit {
        let top = self.row_top(3);
        if y < top || y >= top + self.row_h as i32 {
            return PromptHit::Nothing;
        }
        let [(cx, cw), (px, pw)] = self.buttons();
        if x >= cx && x < cx + cw as i32 {
            PromptHit::Connect
        } else if x >= px && x < px + pw as i32 {
            PromptHit::Cancel
        } else {
            PromptHit::Nothing
        }
    }
}

pub(super) fn masked(text: &str, capacity: usize) -> String {
    "\u{2022}".repeat(text.chars().count().min(capacity))
}

pub(super) fn draw_prompt(
    surface: PopupSurface,
    window: Window,
    layout: &PromptLayout,
    ssid: &str,
    text: &str,
) -> Result<()> {
    let PopupSurface {
        conn,
        gc,
        font,
        root_depth,
    } = surface;
    let pad = ui_px(PAD);
    let icon_col = ui_px(ICON_COL);
    let field_pad = ui_px(FIELD_PAD);
    let popup_icon_sz = ui_px(POPUP_ICON_SIZE);

    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;
    let dim = mix(bg, colors.norm_fg, 0.55);
    let accent = colors.sel_bg & 0x00ff_ffff;
    let action_bg = mix(bg, colors.norm_fg, 0.09);
    let field_bg = mix(bg, 0x0000_0000, 0.35);
    let (w, h) = (layout.width, layout.height);

    let mut pixels = vec![bg; w as usize * h as usize];
    accent_frame(Canvas::new(&mut pixels, w, h), ui_px(2), accent);

    let text_y = |top: i32| top + (layout.row_h.saturating_sub(font.height) / 2) as i32 - 1;
    let text_x = (pad + icon_col) as i32;

    let top = layout.row_top(0);
    let icon_y = top + (layout.row_h.saturating_sub(popup_icon_sz) / 2) as i32;
    font.draw_icon_fitted(
        Canvas::new(&mut pixels, w, h),
        Rect::new(pad as i32, icon_y, popup_icon_sz, popup_icon_sz),
        ICON_LOCK.chars().next().unwrap_or(' '),
        colors.sel_fg,
    );
    font.draw_text_at(
        Canvas::new(&mut pixels, w, h),
        TextPlacement {
            x: text_x,
            y: text_y(top),
            width: (w - pad).saturating_sub(text_x as u32),
            lpad: 0,
        },
        &format!("Connect to {ssid}"),
        colors.sel_fg,
    );

    let top = layout.row_top(1);
    let field_w = w - 2 * pad;
    FontSet::fill_rect(
        Canvas::new(&mut pixels, w, h),
        pad as i32,
        top,
        field_w,
        layout.row_h,
        accent,
    );
    FontSet::fill_rect(
        Canvas::new(&mut pixels, w, h),
        pad as i32 + 1,
        top + 1,
        field_w - 2,
        layout.row_h - 2,
        field_bg,
    );
    let inner_w = field_w.saturating_sub(2 * field_pad);
    let bullet_w = font.text_width("\u{2022}").max(1);
    let capacity = (inner_w.saturating_sub(4) / bullet_w) as usize;
    let shown = masked(text, capacity);
    let field_x = (pad + field_pad) as i32;
    let caret_x = if text.is_empty() {
        font.draw_text_at(
            Canvas::new(&mut pixels, w, h),
            TextPlacement {
                x: field_x + 4,
                y: text_y(top),
                width: inner_w,
                lpad: 0,
            },
            "Password",
            dim,
        );
        field_x
    } else {
        font.draw_text_at(
            Canvas::new(&mut pixels, w, h),
            TextPlacement {
                x: field_x,
                y: text_y(top),
                width: inner_w,
                lpad: 0,
            },
            &shown,
            colors.sel_fg,
        );
        field_x + font.text_width(&shown) as i32 + 1
    };
    FontSet::fill_rect(
        Canvas::new(&mut pixels, w, h),
        caret_x,
        top + 4,
        1,
        layout.row_h.saturating_sub(8),
        colors.sel_fg,
    );

    let top = layout.row_top(2);
    font.draw_text_at(
        Canvas::new(&mut pixels, w, h),
        TextPlacement {
            x: pad as i32,
            y: text_y(top),
            width: w - 2 * pad,
            lpad: 0,
        },
        "Enter to connect \u{b7} Esc to cancel",
        dim,
    );

    let top = layout.row_top(3);
    let ready = !text.is_empty();
    for (i, (bx, bw)) in layout.buttons().into_iter().enumerate() {
        let (label, face, fg) = if i == 0 {
            if ready {
                ("Connect", accent, colors.sel_fg)
            } else {
                ("Connect", action_bg, dim)
            }
        } else {
            ("Cancel", action_bg, colors.norm_fg)
        };
        FontSet::fill_rect(
            Canvas::new(&mut pixels, w, h),
            bx,
            top,
            bw,
            layout.row_h,
            face,
        );
        round_corners(
            Canvas::new(&mut pixels, w, h),
            Rect::new(bx, top, bw, layout.row_h),
            bg,
        );
        let tw = font.text_width(label);
        let tx = bx + (bw.saturating_sub(tw) / 2) as i32;
        font.draw_text_at(
            Canvas::new(&mut pixels, w, h),
            TextPlacement {
                x: tx,
                y: text_y(top),
                width: tw + 2,
                lpad: 0,
            },
            label,
            fg,
        );
    }

    let mut image = Image::allocate_native(
        clamp_u16(w as i64),
        clamp_u16(h as i64),
        root_depth,
        conn.setup(),
    )?;
    write_pixels(&mut image, &pixels);
    present::put_image(conn, window, gc, root_depth, &image)?;
    Ok(())
}
