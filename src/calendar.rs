//! Month-calendar popup opened by clicking the bar clock.
//!
//! Like the application menu, the popup is the same executable started as a
//! short-lived child (`rwm --calendar --geometry x,y,w,h [--bottom]`), so a
//! slow or crashing popup can never stall or take down the window manager.
//! It is an override-redirect window that grabs the pointer: a click outside
//! it, or Escape, closes it.
//!
//! Keys: Left/PageUp and Right/PageDown change month, Up/Down change year,
//! Home or `t` jumps to today, Escape or `q` closes. The mouse wheel changes
//! month; the `<` and `>` header buttons do the same, and clicking the title
//! returns to today.

#![allow(clippy::cast_possible_truncation)]
use crate::util::{clamp_i16, clamp_u16};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use x11rb::connection::Connection;
use x11rb::image::Image;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
    PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::bar::write_pixels;
use crate::clock::{clock_text, date_output, CLOCK_ICON};
use crate::config::DEFAULT_CONFIG;
use crate::font::{Canvas, FontSet, TextPlacement, POPUP_ICON_SIZE};
use crate::keys::KeyMap;
use crate::menu::{
    exit_when_orphaned, keymap, mix, parse_rect, relay_click_to_wm, PopupSession, WorkspaceWatch,
};
use crate::present;
use crate::util::{wait_for_x_input, Rect};

/// How often the idle calendar wakes to refresh its clock line.
const CLOCK_POLL_INTERVAL: Duration = Duration::from_secs(1);

const CAL_WM_CLASS: &[u8] = b"rwm-calendar\0rwm-calendar\0";
const CAL_TITLE: &[u8] = b"rwm calendar";

const XK_ESCAPE: u32 = 0xff1b;
const XK_HOME: u32 = 0xff50;
const XK_LEFT: u32 = 0xff51;
const XK_UP: u32 = 0xff52;
const XK_RIGHT: u32 = 0xff53;
const XK_DOWN: u32 = 0xff54;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const ASCII_Q: u32 = 0x0071;
const ASCII_T: u32 = 0x0074;

/// Outer padding, and the gap between the popup and the bar.
const PAD: u32 = 14;
const EDGE_GAP: u32 = 4;
const CELL_W: u32 = 44;
const FONT_PX: f32 = 15.0;
/// A month never needs more than six week rows.
const WEEK_ROWS: u32 = 6;

/// Gap between the clock block and the calendar header.
const CLOCK_GAP: u32 = 10;
/// Width of the clock icon column.
const CLOCK_ICON_COL: u32 = 28;

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
/// Weeks start on Monday.
const WEEKDAYS: [&str; 7] = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];
const WEEKDAYS_FULL: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

/// Parsed command line for the calendar child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalendarInvocation {
    pub geometry: Option<Rect>,
    /// Anchor to the bottom edge of the area (bar at the bottom of the screen).
    pub bottom: bool,
    /// Absolute x of the right edge of the bar item the popup belongs to
    /// (`--anchor-right N`). Right-aligns the popup under that item; the clock
    /// leaves it unset so the calendar stays centred.
    pub anchor_right: Option<i32>,
    /// Absolute x of the centre of the bar control that opened the popup
    /// (`--anchor-center N`). Used by status popups and the dynamically placed
    /// clock calendar; the popup is centred under that point and kept on screen.
    pub anchor_center: Option<i32>,
}

/// Parse `--calendar [--geometry x,y,w,h] [--bottom]`. `None` means the
/// arguments are not a calendar invocation.
pub fn parse_cli(args: &[String]) -> Option<Result<CalendarInvocation>> {
    if args.first().map(String::as_str) != Some("--calendar") {
        return None;
    }
    Some(parse_args(&args[1..]))
}

pub(crate) fn parse_args(rest: &[String]) -> Result<CalendarInvocation> {
    let mut geometry = None;
    let mut bottom = false;
    let mut anchor_right = None;
    let mut anchor_center = None;
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i].as_str();
        if arg == "--geometry" {
            let value = rest
                .get(i + 1)
                .ok_or_else(|| anyhow!("--geometry needs x,y,width,height"))?;
            geometry = Some(parse_rect(value)?);
            i += 2;
        } else if let Some(value) = arg.strip_prefix("--geometry=") {
            geometry = Some(parse_rect(value)?);
            i += 1;
        } else if arg == "--anchor-right" {
            let value = rest
                .get(i + 1)
                .ok_or_else(|| anyhow!("--anchor-right needs a pixel position"))?;
            anchor_right = Some(value.parse()?);
            i += 2;
        } else if arg == "--anchor-center" {
            let value = rest
                .get(i + 1)
                .ok_or_else(|| anyhow!("--anchor-center needs a pixel position"))?;
            anchor_center = Some(value.parse()?);
            i += 2;
        } else if arg == "--bottom" {
            bottom = true;
            i += 1;
        } else {
            return Err(anyhow!("unknown calendar argument: {arg}"));
        }
    }
    Ok(CalendarInvocation {
        geometry,
        bottom,
        anchor_right,
        anchor_center,
    })
}

// ------------------------------------------------------------- date maths

pub fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Days in `month` (1-12). Out-of-range months yield 30 rather than panicking.
pub fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 30,
    }
}

/// Weekday of a date, `0` = Monday … `6` = Sunday (Sakamoto's method).
pub fn weekday_monday0(year: i32, month: u32, day: u32) -> u32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let m = month.clamp(1, 12);
    let y = if m < 3 { year - 1 } else { year };
    let sunday0 = (y + y / 4 - y / 100 + y / 400 + T[(m - 1) as usize] + day as i32).rem_euclid(7);
    ((sunday0 + 6) % 7) as u32
}

/// Convert days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
pub fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = (yoe + era * 400 + i64::from(month <= 2)) as i32;
    (year, month, day)
}

/// Parse `YYYY-MM-DD`, rejecting impossible dates.
pub fn parse_ymd(text: &str) -> Option<(i32, u32, u32)> {
    let mut parts = text.trim().split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) {
        return None;
    }
    (1..=days_in_month(year, month))
        .contains(&day)
        .then_some((year, month, day))
}

/// Today's local date, from the pure-Rust zone lookup in `clock.rs`
/// (`TZ`/`/etc/localtime` TZif parsing); the UTC date is the fallback.
/// Full date line under the clock, e.g. "Tuesday, December 12, 2026".
fn date_line(today: (i32, u32, u32)) -> String {
    let (year, month, day) = today;
    let weekday = WEEKDAYS_FULL[weekday_monday0(year, month, day) as usize];
    let month_name = MONTHS[(month.clamp(1, 12) - 1) as usize];
    format!("{weekday}, {month_name} {day}, {year}")
}

fn today() -> (i32, u32, u32) {
    parse_ymd(&date_output("+%Y-%m-%d")).unwrap_or_else(|| {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        civil_from_days((secs / 86_400) as i64)
    })
}

/// The month being shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct View {
    year: i32,
    month: u32,
}

impl View {
    fn shift_months(&mut self, delta: i32) {
        let index = self
            .year
            .saturating_mul(12)
            .saturating_add(self.month as i32 - 1);
        let index = index.saturating_add(delta);
        self.year = index.div_euclid(12);
        self.month = index.rem_euclid(12) as u32 + 1;
    }
}

// --------------------------------------------------------------- geometry

struct Metrics {
    width: u32,
    height: u32,
    cell_h: u32,
    header_h: u32,
    clock_h: u32,
    /// Top of the calendar header, below the clock block.
    header_top: u32,
}

impl Metrics {
    fn new(font: &FontSet) -> Self {
        let cell_h = font.height + 14;
        let header_h = font.height + 18;
        let clock_h = font.height * 2 + 12;
        let header_top = PAD + clock_h + CLOCK_GAP;
        Self {
            width: PAD * 2 + CELL_W * 7,
            height: header_top + header_h + cell_h * (WEEK_ROWS + 1) + PAD,
            cell_h,
            header_h,
            clock_h,
            header_top,
        }
    }
}

enum Hit {
    Prev,
    Next,
    Title,
    /// The clock block: no action.
    Clock,
    Outside,
}

/// Classify a click inside the popup. The calendar header is interactive;
/// clicks elsewhere keep the existing "jump to today" behaviour.
fn hit_test(m: &Metrics, x: i32, y: i32) -> Hit {
    let inside = x >= 0 && y >= 0 && x < m.width as i32 && y < m.height as i32;
    if !inside {
        return Hit::Outside;
    }
    let header_top = m.header_top as i32;
    if y < header_top {
        return Hit::Clock;
    }
    if y >= header_top + m.header_h as i32 {
        return Hit::Title;
    }
    if x < (PAD + CELL_W) as i32 {
        Hit::Prev
    } else if x >= (m.width - PAD - CELL_W) as i32 {
        Hit::Next
    } else {
        Hit::Title
    }
}

fn popup_origin(
    area: Rect,
    bottom: bool,
    anchor_right: Option<i32>,
    anchor_center: Option<i32>,
    m: &Metrics,
    screen_w: u32,
    screen_h: u32,
) -> (i16, i16) {
    // Prefer the centre of the clicked control. This matters when the clock is
    // dynamically shifted away from the monitor midpoint to make room for the
    // right-side status controls. Keep the older right-edge anchor as a
    // compatibility fallback for callers that still use it.
    let x = if let Some(centre) = anchor_center {
        centre.saturating_sub((m.width / 2) as i32)
    } else if let Some(right) = anchor_right {
        right.saturating_sub(m.width as i32)
    } else {
        area.x
            .saturating_add((area.w.saturating_sub(m.width) / 2) as i32)
    };
    let y = if bottom {
        area.y
            .saturating_add(area.h as i32)
            .saturating_sub((m.height + EDGE_GAP) as i32)
    } else {
        area.y.saturating_add(EDGE_GAP as i32)
    };
    let max_x = screen_w.saturating_sub(m.width) as i32;
    let max_y = screen_h.saturating_sub(m.height) as i32;
    (
        clamp_i16(x.clamp(0, max_x) as i64),
        clamp_i16(y.clamp(0, max_y) as i64),
    )
}

// ---------------------------------------------------------------- drawing

/// Everything `draw` needs besides the calendar state it renders.
struct CalendarDraw<'a> {
    conn: &'a RustConnection,
    gc: Gcontext,
    window: Window,
    image: &'a mut Option<Image<'static>>,
    pixels: &'a mut Vec<u32>,
    font: &'a FontSet,
    m: &'a Metrics,
    view: View,
    today: (i32, u32, u32),
    clock_line: &'a str,
    root_depth: u8,
}

/// Everything `calendar_loop` needs besides the month it shows.
struct CalendarLoopCtx<'a> {
    conn: &'a RustConnection,
    gc: Gcontext,
    window: Window,
    font: &'a FontSet,
    map: &'a KeyMap,
    m: &'a Metrics,
    root_depth: u8,
    watch: Option<WorkspaceWatch>,
}

fn centered(font: &FontSet, canvas: Canvas, m: &Metrics, cell: Rect, text: &str, fg: u32) {
    let Canvas { buf: pixels, .. } = canvas;
    let Rect {
        x: cx,
        y: top,
        w: cw,
        h,
    } = cell;
    let tw = font.text_width(text);
    let x = cx + (cw.saturating_sub(tw) / 2) as i32;
    let y = top + (h.saturating_sub(font.height) / 2) as i32;
    font.draw_text_at(
        Canvas::new(pixels, m.width, m.height),
        TextPlacement {
            x,
            y,
            width: tw + 2,
            lpad: 0,
        },
        text,
        fg,
    );
}

fn draw(ctx: CalendarDraw) -> Result<()> {
    let CalendarDraw {
        conn,
        gc,
        window,
        image,
        pixels,
        font,
        m,
        view,
        today,
        clock_line,
        root_depth,
    } = ctx;
    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;
    let dim = mix(bg, colors.norm_fg, 0.55);
    let accent = colors.sel_bg & 0x00ff_ffff;
    let border = mix(colors.norm_border, accent, 0.6);
    let rule = mix(bg, colors.norm_fg, 0.18);
    let (w, h) = (m.width, m.height);

    pixels.clear();
    pixels.resize(w as usize * h as usize, bg);
    FontSet::fill_rect(Canvas::new(pixels, w, h), 0, 0, w, 1, border);
    FontSet::fill_rect(Canvas::new(pixels, w, h), 0, h as i32 - 1, w, 1, border);
    FontSet::fill_rect(Canvas::new(pixels, w, h), 0, 0, 1, h, border);
    FontSet::fill_rect(Canvas::new(pixels, w, h), w as i32 - 1, 0, 1, h, border);

    // Clock block: current time, with the full date underneath.
    let clock_top = PAD as i32;
    let clock_text_x = (PAD + CLOCK_ICON_COL) as i32;
    let line1_y = clock_top + 2;
    let line2_y = line1_y + font.height as i32;
    let icon_y = clock_top + (m.clock_h.saturating_sub(POPUP_ICON_SIZE) / 2) as i32;
    font.draw_icon_fitted(
        Canvas::new(pixels, w, h),
        Rect::new(PAD as i32, icon_y, POPUP_ICON_SIZE, POPUP_ICON_SIZE),
        CLOCK_ICON.chars().next().unwrap_or(' '),
        accent,
    );
    let clock_w = ((w - PAD) as i32 - clock_text_x).max(0) as u32;
    font.draw_text_at(
        Canvas::new(pixels, w, h),
        TextPlacement {
            x: clock_text_x,
            y: line1_y,
            width: clock_w,
            lpad: 0,
        },
        clock_line,
        colors.sel_fg,
    );
    font.draw_text_at(
        Canvas::new(pixels, w, h),
        TextPlacement {
            x: clock_text_x,
            y: line2_y,
            width: clock_w,
            lpad: 0,
        },
        &date_line(today),
        dim,
    );
    let clock_sep = (PAD + m.clock_h + CLOCK_GAP / 2) as i32;
    FontSet::fill_rect(
        Canvas::new(pixels, w, h),
        PAD as i32,
        clock_sep,
        w - 2 * PAD,
        1,
        rule,
    );

    // Header: previous, "Month Year", next.
    let top = m.header_top as i32;
    centered(
        font,
        Canvas::new(pixels, m.width, m.height),
        m,
        Rect::new(PAD as i32, top, CELL_W, m.header_h),
        "<",
        colors.norm_fg,
    );
    centered(
        font,
        Canvas::new(pixels, m.width, m.height),
        m,
        Rect::new((w - PAD - CELL_W) as i32, top, CELL_W, m.header_h),
        ">",
        colors.norm_fg,
    );
    let title = format!(
        "{} {}",
        MONTHS[(view.month.clamp(1, 12) - 1) as usize],
        view.year
    );
    centered(
        font,
        Canvas::new(pixels, m.width, m.height),
        m,
        Rect::new(
            (PAD + CELL_W) as i32,
            top,
            w - 2 * (PAD + CELL_W),
            m.header_h,
        ),
        &title,
        colors.sel_fg,
    );

    // Weekday labels.
    let row0 = top + m.header_h as i32;
    for (col, label) in WEEKDAYS.iter().enumerate() {
        let cx = (PAD + col as u32 * CELL_W) as i32;
        centered(
            font,
            Canvas::new(pixels, m.width, m.height),
            m,
            Rect::new(cx, row0, CELL_W, m.cell_h),
            label,
            dim,
        );
    }

    // Day grid.
    let first = weekday_monday0(view.year, view.month, 1);
    let days = days_in_month(view.year, view.month);
    let is_today_month = today.0 == view.year && today.1 == view.month;
    for day in 1..=days {
        let slot = first + day - 1;
        let (col, row) = (slot % 7, slot / 7);
        let cx = (PAD + col * CELL_W) as i32;
        let cy = row0 + ((row + 1) * m.cell_h) as i32;
        let is_today = is_today_month && day == today.2;
        let fg = if is_today {
            FontSet::fill_rect(
                Canvas::new(pixels, w, h),
                cx + 2,
                cy + 1,
                CELL_W - 4,
                m.cell_h - 2,
                accent,
            );
            colors.sel_fg
        } else if col == 6 {
            // Sundays are slightly dimmed to mark the end of the week.
            mix(colors.norm_fg, bg, 0.25)
        } else {
            colors.norm_fg
        };
        centered(
            font,
            Canvas::new(pixels, m.width, m.height),
            m,
            Rect::new(cx, cy, CELL_W, m.cell_h),
            &day.to_string(),
            fg,
        );
    }

    let needs_buffer = image.as_ref().is_none_or(|img| {
        img.width() != clamp_u16(w as i64) || img.height() != clamp_u16(h as i64)
    });
    if needs_buffer {
        *image = Some(Image::allocate_native(
            clamp_u16(w as i64),
            clamp_u16(h as i64),
            root_depth,
            conn.setup(),
        )?);
    }
    let Some(image) = image.as_mut() else {
        return Err(anyhow!("image buffer is unavailable"));
    };
    write_pixels(image, pixels.as_slice());
    present::put_image(conn, window, gc, root_depth, image)?;
    Ok(())
}

// ------------------------------------------------------------- event loop

fn calendar_loop(ctx: CalendarLoopCtx) -> Result<()> {
    let CalendarLoopCtx {
        conn,
        gc,
        window,
        font,
        map,
        m,
        root_depth,
        mut watch,
    } = ctx;
    let today = today();
    let home = View {
        year: today.0,
        month: today.1,
    };
    let mut view = home;
    let mut pixels = Vec::new();
    let mut image = None;

    loop {
        let shown_clock = clock_text(false);
        draw(CalendarDraw {
            conn,
            gc,
            window,
            image: &mut image,
            pixels: &mut pixels,
            font,
            m,
            view,
            today,
            clock_line: &shown_clock,
            root_depth,
        })?;
        conn.flush()?;

        // Poll X11 events, waking once a second to refresh the clock line
        // when the displayed minute flips.
        let event = loop {
            if let Some(event) = conn.poll_for_event()? {
                break Some(event);
            }
            wait_for_x_input(conn, CLOCK_POLL_INTERVAL)?;
            if clock_text(false) != shown_clock {
                break None;
            }
        };
        let Some(event) = event else {
            continue;
        };
        if watch
            .as_mut()
            .is_some_and(|watch| watch.changed(conn, &event))
        {
            break;
        }
        match event {
            Event::KeyPress(e) => {
                let sym = map.lookup(e.detail, 0).unwrap_or(0);
                match sym {
                    XK_ESCAPE | ASCII_Q => break,
                    XK_LEFT | XK_PAGE_UP => view.shift_months(-1),
                    XK_RIGHT | XK_PAGE_DOWN => view.shift_months(1),
                    XK_UP => view.shift_months(-12),
                    XK_DOWN => view.shift_months(12),
                    XK_HOME | ASCII_T => view = home,
                    _ => {}
                }
            }
            Event::ButtonPress(e) => {
                // The pointer grab reports clicks anywhere on screen relative
                // to the grab window, so `Outside` covers the whole desktop.
                let hit = if e.event == window {
                    hit_test(m, i32::from(e.event_x), i32::from(e.event_y))
                } else {
                    Hit::Outside
                };
                match (e.detail, hit) {
                    (_, Hit::Outside) => {
                        relay_click_to_wm(conn, window, &e);
                        break;
                    }
                    (1, Hit::Prev) | (4, _) => view.shift_months(-1),
                    (1, Hit::Next) | (5, _) => view.shift_months(1),
                    (1, Hit::Title) => view = home,
                    _ => {}
                }
            }
            Event::UnmapNotify(e) if e.window == window => break,
            Event::DestroyNotify(e) if e.window == window => break,
            _ => {}
        }
    }
    Ok(())
}

pub fn run(invocation: CalendarInvocation) -> Result<()> {
    exit_when_orphaned();
    let (conn, screen_num) = RustConnection::connect(None)?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .cloned()
        .ok_or_else(|| anyhow!("X screen {screen_num} missing from connection setup"))?;
    let (screen_w, screen_h) = (
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    );
    let area = invocation
        .geometry
        .unwrap_or_else(|| Rect::new(0, 0, screen_w, screen_h));

    let font = FontSet::load_sized(
        DEFAULT_CONFIG.font,
        Some(crate::clock::scale_font_px(FONT_PX, crate::dpi::ui())),
    )?;
    let m = Metrics::new(&font);
    let (x, y) = popup_origin(
        area,
        invocation.bottom,
        invocation.anchor_right,
        invocation.anchor_center,
        &m,
        screen_w,
        screen_h,
    );

    let gc = conn.generate_id()?;
    conn.create_gc(gc, screen.root, &CreateGCAux::new())?;

    let window = conn.generate_id()?;
    conn.create_window(
        screen.root_depth,
        window,
        screen.root,
        x,
        y,
        clamp_u16(m.width as i64),
        clamp_u16(m.height as i64),
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(DEFAULT_CONFIG.colors.norm_bg)
            // Override-redirect: the WM never manages or tiles the popup.
            .override_redirect(1)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::STRUCTURE_NOTIFY,
            ),
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        8,
        CAL_WM_CLASS.len() as u32,
        CAL_WM_CLASS,
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        8,
        CAL_TITLE.len() as u32,
        CAL_TITLE,
    )?;
    conn.map_window(window)?;
    conn.configure_window(
        window,
        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    )?;

    let map = keymap(&conn)?;
    let watch = WorkspaceWatch::new(&conn, screen.root);
    let result = {
        let _session = PopupSession::acquire(
            &conn,
            window,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
        )?;
        calendar_loop(CalendarLoopCtx {
            conn: &conn,
            gc,
            window,
            font: &font,
            map: &map,
            m: &m,
            root_depth: screen.root_depth,
            watch,
        })
    };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leap_years_and_month_lengths() {
        assert!(is_leap(2024) && is_leap(2000));
        assert!(!is_leap(1900) && !is_leap(2026));
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
        assert_eq!(days_in_month(2026, 11), 30);
        assert_eq!(days_in_month(2026, 12), 31);
    }

    #[test]
    fn weekday_is_monday_based() {
        assert_eq!(weekday_monday0(2026, 11, 26), 3); // Thursday
        assert_eq!(weekday_monday0(2026, 11, 1), 6); // Sunday
        assert_eq!(weekday_monday0(2026, 2, 1), 6); // Sunday
        assert_eq!(weekday_monday0(2000, 1, 1), 5); // Saturday
        assert_eq!(weekday_monday0(1970, 1, 1), 3); // Thursday
    }

    #[test]
    fn civil_dates_from_epoch_days() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_783), (2026, 11, 26));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
    }

    #[test]
    fn parses_dates_and_rejects_nonsense() {
        assert_eq!(parse_ymd("2026-11-26\n"), Some((2026, 11, 26)));
        assert_eq!(parse_ymd("2026-02-29"), None);
        assert_eq!(parse_ymd("2026-13-01"), None);
        assert_eq!(parse_ymd("2026-11"), None);
        assert_eq!(parse_ymd("2026-11-01-02"), None);
        assert_eq!(parse_ymd(""), None);
    }

    #[test]
    fn month_navigation_wraps_years() {
        let mut v = View {
            year: 2026,
            month: 12,
        };
        v.shift_months(1);
        assert_eq!(
            v,
            View {
                year: 2027,
                month: 1
            }
        );
        v.shift_months(-1);
        assert_eq!(
            v,
            View {
                year: 2026,
                month: 12
            }
        );
        let mut v = View {
            year: 2026,
            month: 1,
        };
        v.shift_months(-1);
        assert_eq!(
            v,
            View {
                year: 2025,
                month: 12
            }
        );
        v.shift_months(-12);
        assert_eq!(
            v,
            View {
                year: 2024,
                month: 12
            }
        );
    }

    #[test]
    fn every_month_fits_six_rows() {
        for year in [2023, 2024, 2026, 2100] {
            for month in 1..=12 {
                let slots = weekday_monday0(year, month, 1) + days_in_month(year, month);
                assert!(slots <= WEEK_ROWS * 7, "{year}-{month}");
            }
        }
    }

    #[test]
    fn parses_cli() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(parse_cli(&args(&["--menu", "apps"])).is_none());
        let inv = parse_cli(&args(&[
            "--calendar",
            "--geometry",
            "0,30,1920,1050",
            "--bottom",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(inv.geometry, Some(Rect::new(0, 30, 1920, 1050)));
        assert!(inv.bottom);
        assert_eq!(inv.anchor_center, None);
        let inv = parse_cli(&args(&["--calendar", "--anchor-center", "960"]))
            .unwrap()
            .unwrap();
        assert_eq!(inv.anchor_center, Some(960));
        assert!(parse_cli(&args(&["--calendar", "--anchor-center"]))
            .unwrap()
            .is_err());
        assert!(parse_cli(&args(&["--calendar", "--bogus"]))
            .unwrap()
            .is_err());
    }

    fn test_metrics() -> Metrics {
        Metrics {
            width: 336,
            height: 356,
            cell_h: 30,
            header_h: 34,
            clock_h: 50,
            header_top: 74,
        }
    }

    #[test]
    fn popup_is_centred_and_kept_on_screen() {
        let m = test_metrics();
        let area = Rect::new(0, 30, 1920, 1050);
        let (x, y) = popup_origin(area, false, None, None, &m, 1920, 1080);
        assert_eq!((i32::from(x), i32::from(y)), ((1920 - 336) / 2, 34));
        let (_, y) = popup_origin(area, true, None, None, &m, 1920, 1080);
        assert_eq!(i32::from(y), 30 + 1050 - 360);
        let tiny = Rect::new(0, 0, 100, 100);
        let (x, y) = popup_origin(tiny, false, None, None, &m, 100, 100);
        assert_eq!((x, y), (0, 0));
        // An explicit anchor aligns the popup under the invoking bar item.
        let (x, y) = popup_origin(area, false, Some(1900), None, &m, 1920, 1080);
        assert_eq!((i32::from(x), i32::from(y)), (1900 - 336, 34));

        // Dynamic clock placement may move left of the monitor midpoint. The
        // calendar must follow the actual clock anchor, not recenter itself.
        let (x, y) = popup_origin(area, false, None, Some(430), &m, 1920, 1080);
        assert_eq!((i32::from(x), i32::from(y)), (430 - 168, 34));

        // Keep the anchored popup fully inside the screen near either edge.
        let (left_x, _) = popup_origin(area, false, None, Some(20), &m, 1920, 1080);
        let (right_x, _) = popup_origin(area, false, None, Some(1910), &m, 1920, 1080);
        assert_eq!(left_x, 0);
        assert_eq!(right_x, 1584);
    }

    #[test]
    fn date_line_spells_the_full_date() {
        assert_eq!(date_line((2026, 12, 12)), "Saturday, December 12, 2026");
        assert_eq!(date_line((2024, 2, 29)), "Thursday, February 29, 2024");
    }

    #[test]
    fn header_hit_zones() {
        let m = test_metrics();
        assert!(matches!(hit_test(&m, 20, 80), Hit::Prev));
        assert!(matches!(hit_test(&m, 320, 80), Hit::Next));
        assert!(matches!(hit_test(&m, 168, 80), Hit::Title));
        assert!(matches!(hit_test(&m, 20, 20), Hit::Clock));
        assert!(matches!(hit_test(&m, -1, 20), Hit::Outside));
        assert!(matches!(hit_test(&m, 336, 20), Hit::Outside));
    }
}
