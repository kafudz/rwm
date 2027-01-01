//! Native, dynamic application menu in pure Rust.
//!
//! This is the dmenu replacement. It scans freedesktop `.desktop` files or
//! `PATH` executables on every launch, ranks them as the user types, and draws
//! the results with `x11rb` + `fontdue`. It uses no GTK, Cairo, C helper or
//! `unsafe` code; launching an app is a direct `Command::spawn`, not `sh -c`.

#![allow(clippy::cast_possible_truncation)]
use crate::util::{clamp_i16, clamp_u16};
use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{anyhow, Result};
#[cfg(target_os = "linux")]
use rustix::event::{poll, PollFd, PollFlags};
#[cfg(target_os = "linux")]
use rustix::io::Errno;
#[cfg(target_os = "linux")]
use rustix::process::{pidfd_open, Pid, PidfdFlags};
use x11rb::connection::Connection;
use x11rb::image::Image;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ButtonPressEvent, ChangeWindowAttributesAux, ClientMessageData,
    ClientMessageEvent, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask,
    Gcontext, GrabMode, GrabStatus, InputFocus, PropMode, StackMode, Window, WindowClass,
    CLIENT_MESSAGE_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::bar::write_pixels;
use crate::config::DEFAULT_CONFIG;
use crate::font::{Canvas, FontSet, TextPlacement};
use crate::keys::{KeyMap, MenuMode, CLEANMASK, CONTROL, MOD4, MODKEY, SHIFT};
use crate::present;
use crate::util::Rect;

const MENU_WM_CLASS: &[u8] = b"rwm-menu\0rwm-menu\0";
const MENU_TITLE: &[u8] = b"rwm menu";

const XK_BACKSPACE: u32 = 0xff08;
const XK_TAB: u32 = 0xff09;
const XK_RETURN: u32 = 0xff0d;
const XK_ESCAPE: u32 = 0xff1b;
const XK_HOME: u32 = 0xff50;
const XK_LEFT: u32 = 0xff51;
const XK_UP: u32 = 0xff52;
const XK_RIGHT: u32 = 0xff53;
const XK_DOWN: u32 = 0xff54;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_END: u32 = 0xff57;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_KP_0: u32 = 0xffb0;
const XK_KP_9: u32 = 0xffb9;
const XK_DELETE: u32 = 0xffff;

const ASCII_A: u32 = 0x0061;
const ASCII_E: u32 = 0x0065;
const ASCII_H: u32 = 0x0068;
const ASCII_K: u32 = 0x006b;
const ASCII_N: u32 = 0x006e;
const ASCII_P: u32 = 0x0070;
const ASCII_U: u32 = 0x0075;
const ASCII_W: u32 = 0x0077;

/// Space below the final visible row.
const LIST_PADDING: u32 = 4;
/// Blank space between application entries.
const ROW_GAP: u32 = 6;
/// Padding inside each application row, above and below the text.
const ROW_PADDING: u32 = 9;
/// Margin between the window edge and the input field / result rows.
const OUTER_PAD: u32 = 12;
/// Vertical padding inside the input field.
const FIELD_PAD_Y: u32 = 10;
/// Horizontal padding between a box's edge and its text.
const TEXT_INSET: u32 = 14;
/// Requested menu width in pixels. Narrow screens still clamp it down.
const MENU_WIDTH: u32 = 400;
/// Desktop entry files are normally small. Bound reads so a malformed or
/// unexpectedly large file cannot cause excessive allocation during launch.
const MAX_DESKTOP_ENTRY_BYTES: usize = 1024 * 1024;

mod apps;
mod session;

pub use self::apps::{load_desktop_apps, load_path_commands};
pub(crate) use self::session::{
    exit_when_orphaned, relay_click_to_wm, PopupSession, WorkspaceWatch,
};

use self::apps::*;

/// Parsed command line for the menu child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuInvocation {
    pub mode: MenuMode,
    pub geometry: Option<Rect>,
    /// Optional absolute X coordinate for callers that explicitly want an
    /// anchored menu. The bar launcher leaves this unset so its popup is
    /// horizontally centred at the top of the selected monitor.
    pub anchor_center: Option<i32>,
}

/// Parse `--menu apps|commands [--geometry x,y,w,h]` and the short `--commands` form.
/// `None` means the arguments are not a menu invocation.
pub fn parse_cli(args: &[String]) -> Option<Result<MenuInvocation>> {
    match args.first().map(String::as_str) {
        Some("--menu" | "--commands") => Some(parse_menu_args(args)),
        _ => None,
    }
}

fn parse_menu_args(args: &[String]) -> Result<MenuInvocation> {
    let first = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| anyhow!("missing menu mode"))?;

    let (mode, rest) = if first == "--commands" {
        (MenuMode::Commands, &args[1..])
    } else {
        let value = args
            .get(1)
            .map(String::as_str)
            .ok_or_else(|| anyhow!("--menu needs apps or commands"))?;
        let mode = MenuMode::parse(value).ok_or_else(|| anyhow!("unknown menu mode: {value}"))?;
        (mode, &args[2..])
    };

    let mut geometry = None;
    let mut anchor_center = None;
    let mut i = 0;
    while i < rest.len() {
        let arg = &rest[i];
        if arg == "--geometry" {
            let value = rest
                .get(i + 1)
                .map(String::as_str)
                .ok_or_else(|| anyhow!("--geometry needs x,y,width,height"))?;
            geometry = Some(parse_rect(value)?);
            i += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--geometry=") {
            geometry = Some(parse_rect(value)?);
            i += 1;
            continue;
        }
        if arg == "--anchor-center" {
            let value = rest
                .get(i + 1)
                .map(String::as_str)
                .ok_or_else(|| anyhow!("--anchor-center needs a pixel position"))?;
            anchor_center = Some(value.parse()?);
            i += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--anchor-center=") {
            anchor_center = Some(value.parse()?);
            i += 1;
            continue;
        }
        return Err(anyhow!("unknown menu argument: {arg}"));
    }
    Ok(MenuInvocation {
        mode,
        geometry,
        anchor_center,
    })
}

pub(crate) fn parse_rect(value: &str) -> Result<Rect> {
    let parts: Vec<&str> = value.split(',').map(str::trim).collect();
    let parse = |index: usize, label: &str| -> Result<String> {
        parts
            .get(index)
            .map(|part| (*part).to_owned())
            .ok_or_else(|| anyhow!("missing {label} in menu geometry"))
    };
    if parts.len() != 4 {
        return Err(anyhow!("menu geometry must be x,y,width,height"));
    }
    Ok(Rect::new(
        parse(0, "x")?.parse()?,
        parse(1, "y")?.parse()?,
        parse(2, "width")?.parse()?,
        parse(3, "height")?.parse()?,
    ))
}

struct MenuState {
    query: String,
    query_lower: Vec<char>,
    cursor: usize,
    ranked: Vec<usize>,
    selected: usize,
    scroll: usize,
}

impl MenuState {
    fn new(apps: &[DesktopApp]) -> Self {
        let ranked = ranked_indices(apps, &[]);
        Self {
            query: String::new(),
            query_lower: Vec::new(),
            cursor: 0,
            ranked,
            selected: 0,
            scroll: 0,
        }
    }

    fn refresh(&mut self, apps: &[DesktopApp], visible_rows: usize) {
        self.cursor = self.cursor.min(self.query.chars().count());
        self.ranked = ranked_indices(apps, &self.query_lower);
        self.selected = self.selected.min(self.ranked.len().saturating_sub(1));
        self.clamp_scroll(visible_rows);
    }

    fn replace_query(&mut self, chars: Vec<char>, apps: &[DesktopApp], visible_rows: usize) {
        self.cursor = self.cursor.min(chars.len());
        self.query = chars.into_iter().collect();
        // Trim whitespace for the search needle, as the needle is trimmed.
        self.query_lower = self
            .query
            .trim()
            .chars()
            .flat_map(char::to_lowercase)
            .collect();
        self.refresh(apps, visible_rows);
    }

    fn prefix(&self) -> String {
        self.query.chars().take(self.cursor).collect()
    }

    fn move_cursor(&mut self, delta: i32) {
        let len = self.query.chars().count() as i32;
        self.cursor = (self.cursor as i32).saturating_add(delta).clamp(0, len) as usize;
    }

    fn insert(&mut self, c: char, apps: &[DesktopApp], visible_rows: usize) {
        let mut chars: Vec<char> = self.query.chars().collect();
        chars.insert(self.cursor.min(chars.len()), c);
        self.cursor += 1;
        self.replace_query(chars, apps, visible_rows);
    }

    fn backspace(&mut self, apps: &[DesktopApp], visible_rows: usize) {
        if self.cursor == 0 {
            return;
        }
        let mut chars: Vec<char> = self.query.chars().collect();
        chars.remove(self.cursor - 1);
        self.cursor -= 1;
        self.replace_query(chars, apps, visible_rows);
    }

    fn delete(&mut self, apps: &[DesktopApp], visible_rows: usize) {
        let chars: Vec<char> = self.query.chars().collect();
        if self.cursor >= chars.len() {
            return;
        }
        let mut chars = chars;
        chars.remove(self.cursor);
        self.replace_query(chars, apps, visible_rows);
    }

    fn clear_before(&mut self, apps: &[DesktopApp], visible_rows: usize) {
        let mut chars: Vec<char> = self.query.chars().collect();
        chars.drain(..self.cursor.min(chars.len()));
        self.cursor = 0;
        self.replace_query(chars, apps, visible_rows);
    }

    fn clear_after(&mut self, apps: &[DesktopApp], visible_rows: usize) {
        let mut chars: Vec<char> = self.query.chars().collect();
        chars.truncate(self.cursor.min(chars.len()));
        self.replace_query(chars, apps, visible_rows);
    }

    fn delete_word_before(&mut self, apps: &[DesktopApp], visible_rows: usize) {
        let mut chars: Vec<char> = self.query.chars().collect();
        let mut start = self.cursor.min(chars.len());
        while start > 0 && chars[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        chars.drain(start..self.cursor.min(chars.len()));
        self.cursor = start;
        self.replace_query(chars, apps, visible_rows);
    }

    fn clamp_scroll(&mut self, visible_rows: usize) {
        let visible = visible_rows.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        }
        if self.selected >= self.scroll + visible {
            self.scroll = self.selected + 1 - visible;
        }
    }

    fn move_selection(&mut self, delta: i32, visible_rows: usize) {
        if self.ranked.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let len = self.ranked.len() as i32;
        self.selected = (self.selected as i32 + delta).clamp(0, len - 1) as usize;
        self.clamp_scroll(visible_rows);
    }

    fn jump(&mut self, index: usize, visible_rows: usize) {
        if self.ranked.is_empty() {
            return;
        }
        self.selected = index.min(self.ranked.len() - 1);
        self.clamp_scroll(visible_rows);
    }
}

pub(crate) fn keysym_to_char(sym: u32) -> Option<char> {
    if sym & 0xff00_0000 == 0x0100_0000 {
        return char::from_u32(sym & 0x00ff_ffff);
    }
    if (XK_KP_0..=XK_KP_9).contains(&sym) {
        return char::from_digit(sym - XK_KP_0, 10);
    }
    if sym < 0x100 {
        return char::from_u32(sym);
    }
    None
}

pub(crate) fn keymap(conn: &RustConnection) -> Result<KeyMap> {
    let setup = conn.setup();
    let reply = conn
        .get_keyboard_mapping(setup.min_keycode, setup.max_keycode - setup.min_keycode + 1)?
        .reply()?;
    Ok(KeyMap::new(
        setup.min_keycode,
        reply.keysyms_per_keycode,
        reply.keysyms,
    ))
}

fn menu_rect(
    area: Rect,
    screen_width: u32,
    screen_height: u32,
    anchor_center: Option<i32>,
) -> (i16, i16, u16, u16) {
    let margin_y = 80u32.min(area.h / 2);
    let limit = u32::from(u16::MAX);
    let width = MENU_WIDTH.min(area.w).min(screen_width).clamp(1, limit);
    let height = area.h.saturating_sub(margin_y * 2).clamp(1, 560.min(limit));
    let x = anchor_center
        .map(|centre| centre.saturating_sub((width / 2) as i32))
        .unwrap_or_else(|| area.x.saturating_add(((area.w - width) / 2) as i32));
    let y = area.y.saturating_add(margin_y as i32);
    let max_x = screen_width.saturating_sub(width) as i32;
    let max_y = screen_height.saturating_sub(height) as i32;
    (
        clamp_i16(x.clamp(0, max_x) as i64),
        clamp_i16(y.clamp(0, max_y) as i64),
        clamp_u16(width as i64),
        clamp_u16(height as i64),
    )
}

fn desired_height(result_count: usize, input_h: u32, row_h: u32, max_height: u32) -> u32 {
    let list_top = input_h.saturating_add(LIST_PADDING);
    let rows = result_count.max(1) as u32;
    let needed = list_top.saturating_add(rows.saturating_mul(row_h));
    let minimum = list_top.saturating_add(row_h);
    needed.clamp(minimum.min(max_height), max_height)
}

pub(crate) fn mix(base: u32, over: u32, t: f32) -> u32 {
    let channel = |shift: u32| {
        let a = ((base >> shift) & 0xff) as f32;
        let b = ((over >> shift) & 0xff) as f32;
        (a + (b - a) * t).round().clamp(0.0, 255.0) as u32
    };
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

fn field_height(font: &FontSet) -> u32 {
    font.height + FIELD_PAD_Y * 2
}

pub(crate) use crate::font::round_corners;

/// Everything `draw` needs besides itself.
struct MenuDrawCtx<'a> {
    conn: &'a RustConnection,
    gc: Gcontext,
    window: Window,
    image: &'a mut Option<Image<'static>>,
    pixels: &'a mut Vec<u32>,
    state: &'a MenuState,
    apps: &'a [DesktopApp],
    prompt: &'a str,
    font: &'a FontSet,
    width: u32,
    height: u32,
    root_depth: u8,
    input_h: u32,
    row_h: u32,
}

/// Everything `menu_loop` needs besides the applications it lists.
struct MenuLoopCtx<'a> {
    conn: &'a RustConnection,
    gc: Gcontext,
    window: Window,
    apps: &'a [DesktopApp],
    prompt: &'a str,
    font: &'a FontSet,
    map: &'a KeyMap,
    width: u32,
    height: u32,
    root_depth: u8,
    input_h: u32,
    row_h: u32,
    max_height: u32,
}

fn draw(ctx: MenuDrawCtx) -> Result<()> {
    let MenuDrawCtx {
        conn,
        gc,
        window,
        image,
        pixels,
        state,
        apps,
        prompt,
        font,
        width,
        height,
        root_depth,
        input_h,
        row_h,
    } = ctx;
    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;
    let dim = mix(bg, colors.norm_fg, 0.55);
    let field_bg = mix(bg, colors.norm_fg, 0.09);
    let accent = colors.sel_bg & 0x00ff_ffff;
    let border = mix(colors.norm_border, accent, 0.6);

    pixels.clear();
    pixels.resize(width as usize * height as usize, bg);

    FontSet::fill_rect(Canvas::new(pixels, width, height), 0, 0, width, 1, border);
    FontSet::fill_rect(
        Canvas::new(pixels, width, height),
        0,
        height as i32 - 1,
        width,
        1,
        border,
    );
    FontSet::fill_rect(Canvas::new(pixels, width, height), 0, 0, 1, height, border);
    FontSet::fill_rect(
        Canvas::new(pixels, width, height),
        width as i32 - 1,
        0,
        1,
        height,
        border,
    );

    let pad = OUTER_PAD as i32;
    let field_w = width.saturating_sub(OUTER_PAD * 2);
    let field_h = field_height(font);
    FontSet::fill_rect(
        Canvas::new(pixels, width, height),
        pad,
        pad,
        field_w,
        field_h,
        field_bg,
    );
    FontSet::fill_rect(
        Canvas::new(pixels, width, height),
        pad,
        pad,
        3,
        field_h,
        accent,
    );
    round_corners(
        Canvas::new(pixels, width, height),
        Rect::new(pad, pad, field_w, field_h),
        bg,
    );

    let text_y = pad + FIELD_PAD_Y as i32;
    let prompt_x = pad + TEXT_INSET as i32;
    let prompt_width = font.text_width(prompt);
    font.draw_text_at(
        Canvas::new(pixels, width, height),
        TextPlacement {
            x: prompt_x,
            y: text_y,
            width: field_w,
            lpad: 0,
        },
        prompt,
        dim,
    );

    let count = state.ranked.len().to_string();
    let count_width = font.text_width(&count);
    let count_x = pad + field_w as i32 - TEXT_INSET as i32 - count_width as i32;
    font.draw_text_at(
        Canvas::new(pixels, width, height),
        TextPlacement {
            x: count_x,
            y: text_y,
            width: count_width + 2,
            lpad: 0,
        },
        &count,
        dim,
    );

    let query_x = prompt_x + prompt_width as i32 + 4;
    let query_width = (count_x - 12 - query_x).max(0) as u32;
    font.draw_text_at(
        Canvas::new(pixels, width, height),
        TextPlacement {
            x: query_x,
            y: text_y,
            width: query_width,
            lpad: 0,
        },
        &state.query,
        colors.sel_fg,
    );

    let caret_x = query_x + font.text_width(&state.prefix()) as i32;
    if caret_x < count_x - 8 {
        FontSet::fill_rect(
            Canvas::new(pixels, width, height),
            caret_x,
            text_y,
            2,
            font.height,
            colors.sel_fg,
        );
    }

    let visible_rows = (height.saturating_sub(input_h + LIST_PADDING) / row_h) as usize;
    let item_h = row_h.saturating_sub(ROW_GAP);
    let item_w = width.saturating_sub(OUTER_PAD * 2);
    let text_dy = (item_h.saturating_sub(font.height) / 2) as i32;
    let row_text_x = pad + TEXT_INSET as i32;
    let row_text_w = item_w.saturating_sub(TEXT_INSET * 2);

    if state.ranked.is_empty() {
        font.draw_text_at(
            Canvas::new(pixels, width, height),
            TextPlacement {
                x: row_text_x,
                y: input_h as i32 + text_dy,
                width: row_text_w,
                lpad: 0,
            },
            "No matching entries",
            dim,
        );
    }

    for (row, &idx) in state
        .ranked
        .iter()
        .skip(state.scroll)
        .take(visible_rows)
        .enumerate()
    {
        let y = input_h as i32 + row as i32 * row_h as i32;
        let selected = state.scroll + row == state.selected;
        let fg = if selected {
            colors.sel_fg
        } else {
            colors.norm_fg
        };
        if selected {
            FontSet::fill_rect(
                Canvas::new(pixels, width, height),
                pad,
                y,
                item_w,
                item_h,
                accent,
            );
            round_corners(
                Canvas::new(pixels, width, height),
                Rect::new(pad, y, item_w, item_h),
                bg,
            );
        }
        font.draw_text_at(
            Canvas::new(pixels, width, height),
            TextPlacement {
                x: row_text_x,
                y: y + text_dy,
                width: row_text_w,
                lpad: 0,
            },
            &apps[idx].name,
            fg,
        );
    }

    let total = state.ranked.len();
    if visible_rows > 0 && total > visible_rows {
        let track_h = (visible_rows as u32 * row_h).saturating_sub(ROW_GAP);
        let thumb_h =
            (track_h * visible_rows as u32 / total as u32).clamp(20.min(track_h), track_h);
        let travel = track_h - thumb_h;
        let max_scroll = (total - visible_rows).max(1) as u32;
        let thumb_y = input_h as i32 + (travel * state.scroll as u32 / max_scroll) as i32;
        FontSet::fill_rect(
            Canvas::new(pixels, width, height),
            width as i32 - 6,
            thumb_y,
            3,
            thumb_h,
            mix(bg, colors.norm_fg, 0.35),
        );
    }

    let needs_buffer = image.as_ref().is_none_or(|img| {
        img.width() != clamp_u16(width as i64) || img.height() != clamp_u16(height as i64)
    });
    if needs_buffer {
        *image = Some(Image::allocate_native(
            clamp_u16(width as i64),
            clamp_u16(height as i64),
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

fn menu_loop(ctx: MenuLoopCtx) -> Result<()> {
    let MenuLoopCtx {
        conn,
        gc,
        window,
        apps,
        prompt,
        font,
        map,
        width,
        height,
        root_depth,
        input_h,
        row_h,
        max_height,
    } = ctx;
    let mut state = MenuState::new(apps);
    let mut pixels = Vec::new();
    let mut image = None;
    let mut current_height = height;

    let mut last_release = None;
    loop {
        let next_height = desired_height(state.ranked.len(), input_h, row_h, max_height);
        if next_height != current_height {
            conn.configure_window(window, &ConfigureWindowAux::new().height(next_height))?;
            current_height = next_height;
        }

        // CRITICAL FIX: Calculate visible_rows dynamically based on current_height,
        // not max_height. Otherwise, scrolling and page-down go out of bounds when
        // the menu window shrinks.
        let visible_rows =
            (current_height.saturating_sub(input_h.saturating_add(LIST_PADDING)) / row_h) as usize;

        draw(MenuDrawCtx {
            conn,
            gc,
            window,
            image: &mut image,
            pixels: &mut pixels,
            state: &state,
            apps,
            prompt,
            font,
            width,
            height: current_height,
            root_depth,
            input_h,
            row_h,
        })?;
        conn.flush()?;

        match conn.wait_for_event()? {
            Event::KeyRelease(e) => last_release = Some((e.detail, e.time)),
            Event::KeyPress(e) => {
                let key_state = u16::from(e.state);
                let clean = key_state & CLEANMASK;
                let sym = map.lookup_for_event(e.detail, key_state).unwrap_or(0);

                if clean & CONTROL != 0 {
                    let handled = match sym {
                        ASCII_U | 0x0055 => {
                            state.clear_before(apps, visible_rows);
                            true
                        }
                        ASCII_H | 0x0048 => {
                            state.backspace(apps, visible_rows);
                            true
                        }
                        ASCII_W | 0x0057 => {
                            state.delete_word_before(apps, visible_rows);
                            true
                        }
                        ASCII_K | 0x004b => {
                            state.clear_after(apps, visible_rows);
                            true
                        }
                        ASCII_A | 0x0041 => {
                            state.move_cursor(i32::MIN);
                            true
                        }
                        ASCII_E | 0x0045 => {
                            state.move_cursor(i32::MAX);
                            true
                        }
                        ASCII_N | 0x004e => {
                            state.move_selection(1, visible_rows);
                            true
                        }
                        ASCII_P | 0x0050 => {
                            state.move_selection(-1, visible_rows);
                            true
                        }
                        XK_HOME => {
                            state.jump(0, visible_rows);
                            true
                        }
                        XK_END => {
                            state.jump(state.ranked.len().saturating_sub(1), visible_rows);
                            true
                        }
                        _ => false,
                    };
                    if handled {
                        continue;
                    }
                }

                // The keys that open the menu close it too, but not by
                // auto-repeating while still held from opening it.
                let repeat = last_release == Some((e.detail, e.time));
                if !repeat && clean == MODKEY && matches!(sym, 0x0070 | 0x006f) {
                    break;
                }

                match sym {
                    XK_ESCAPE => break,
                    XK_RETURN | XK_KP_ENTER => {
                        if let Some(&idx) = state.ranked.get(state.selected) {
                            apps[idx].launch();
                        }
                        break;
                    }
                    XK_BACKSPACE => state.backspace(apps, visible_rows),
                    XK_DELETE => state.delete(apps, visible_rows),
                    XK_LEFT => state.move_cursor(-1),
                    XK_RIGHT => state.move_cursor(1),
                    XK_HOME => state.move_cursor(i32::MIN),
                    XK_END => state.move_cursor(i32::MAX),
                    XK_UP => state.move_selection(-1, visible_rows),
                    XK_DOWN => state.move_selection(1, visible_rows),
                    XK_PAGE_UP => state.move_selection(-(visible_rows as i32), visible_rows),
                    XK_PAGE_DOWN => state.move_selection(visible_rows as i32, visible_rows),
                    XK_TAB => {
                        state.move_selection(if clean & SHIFT != 0 { -1 } else { 1 }, visible_rows)
                    }
                    _ => {
                        if clean & (CONTROL | MOD4) == 0 {
                            if let Some(c) = keysym_to_char(sym) {
                                state.insert(c, apps, visible_rows);
                            }
                        }
                    }
                }
            }
            Event::MotionNotify(e) => {
                // Hover follows the pointer, mirroring the click row mapping
                // below so the highlighted row is the one a click launches.
                if e.event == window && i32::from(e.event_y) >= input_h as i32 {
                    let offset = (i32::from(e.event_y) - input_h as i32) as u32;
                    let in_columns = i32::from(e.event_x) >= OUTER_PAD as i32
                        && i32::from(e.event_x) < width as i32 - OUTER_PAD as i32;
                    let inside_row = in_columns && offset % row_h < row_h.saturating_sub(ROW_GAP);
                    if inside_row {
                        let row = state.scroll + (offset / row_h) as usize;
                        if row < state.ranked.len() && row != state.selected {
                            state.selected = row;
                            state.clamp_scroll(visible_rows);
                        }
                    }
                }
            }
            Event::ButtonPress(e) => {
                let inside = e.event == window
                    && e.event_x >= 0
                    && e.event_y >= 0
                    && i32::from(e.event_x) < width as i32
                    && i32::from(e.event_y) < current_height as i32;
                if !inside {
                    relay_click_to_wm(conn, window, &e);
                    break;
                }

                match e.detail {
                    1 => {
                        let y = i32::from(e.event_y);
                        if y >= input_h as i32 {
                            let offset = (y - input_h as i32) as u32;
                            let row = state.scroll + offset as usize / row_h as usize;
                            let in_columns = i32::from(e.event_x) >= OUTER_PAD as i32
                                && i32::from(e.event_x) < width as i32 - OUTER_PAD as i32;
                            let inside_row =
                                in_columns && offset % row_h < row_h.saturating_sub(ROW_GAP);
                            if inside_row && row < state.ranked.len() {
                                state.selected = row;
                                apps[state.ranked[row]].launch();
                                break;
                            }
                        }
                    }
                    4 => state.move_selection(-1, visible_rows),
                    5 => state.move_selection(1, visible_rows),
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

pub fn run(invocation: MenuInvocation) -> Result<()> {
    let mut apps = match invocation.mode {
        MenuMode::Apps => load_desktop_apps(),
        MenuMode::Commands => load_path_commands(),
    };
    apps.sort_by(|a, b| {
        a.name_lower
            .cmp(&b.name_lower)
            .then_with(|| a.name.cmp(&b.name))
    });

    let (conn, screen_num) = RustConnection::connect(None)?;
    let screen = conn.setup().roots[screen_num].clone();
    let root = screen.root;
    let area = invocation.geometry.unwrap_or_else(|| {
        Rect::new(
            0,
            0,
            u32::from(screen.width_in_pixels),
            u32::from(screen.height_in_pixels),
        )
    });

    let (x, y, width_u16, height_u16) = menu_rect(
        area,
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
        invocation.anchor_center,
    );
    let width = u32::from(width_u16);
    let max_height = u32::from(height_u16);
    let font = FontSet::load_sized(
        DEFAULT_CONFIG.font,
        Some(crate::clock::scale_font_px(15.0, crate::dpi::ui())),
    )?;
    let row_h = font.height + ROW_PADDING * 2 + ROW_GAP;
    let input_h = OUTER_PAD * 2 + field_height(&font);
    let initial_height = desired_height(apps.len(), input_h, row_h, max_height);

    let gc = conn.generate_id()?;
    conn.create_gc(gc, root, &CreateGCAux::new())?;

    let window = conn.generate_id()?;
    conn.create_window(
        screen.root_depth,
        window,
        root,
        x,
        y,
        width_u16,
        clamp_u16(initial_height as i64),
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(DEFAULT_CONFIG.colors.norm_bg)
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
        MENU_WM_CLASS.len() as u32,
        MENU_WM_CLASS,
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        8,
        MENU_TITLE.len() as u32,
        MENU_TITLE,
    )?;
    conn.map_window(window)?;
    conn.configure_window(
        window,
        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    )?;

    let map = keymap(&conn)?;
    let result = {
        let _session = PopupSession::acquire(
            &conn,
            window,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
        )?;
        menu_loop(MenuLoopCtx {
            conn: &conn,
            gc,
            window,
            apps: &apps,
            prompt: invocation.mode.prompt(),
            font: &font,
            map: &map,
            width,
            height: initial_height,
            root_depth: screen.root_depth,
            input_h,
            row_h,
            max_height,
        })
    };
    result
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
