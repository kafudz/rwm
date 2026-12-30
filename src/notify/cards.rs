//! The on-screen notification cards: one override-redirect window each,
//! stacked in the top-right corner of the work area.

#![allow(clippy::cast_possible_truncation)]
use std::os::fd::AsFd;
use std::os::fd::BorrowedFd;

use anyhow::{anyhow, Result};
use x11rb::connection::Connection;
use x11rb::image::Image;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
    NotifyMode, PropMode, Screen, Window, WindowClass, ENTER_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::store::{Note, Urgency, MAX_ACTIONS};
use crate::bar::write_pixels;
use crate::clock::{scale_font_px, scale_px};
use crate::config::DEFAULT_CONFIG;
use crate::font::{Canvas, FontSet, TextPlacement};
use crate::present;
use crate::util::{clamp_i16, clamp_u16, Rect};

const WIDTH: u32 = 360;
const GAP: u32 = 8;
const PAD: u32 = 12;
const BORDER: u32 = 2;
const ICON_SIZE: u32 = 18;
const ICON_COL: u32 = 28;
const FONT_PX: f32 = 13.0;
const BODY_LINES: usize = 5;
const SUMMARY_LINES: usize = 2;
const BELL: char = '\u{f009a}';
const ALERT: u32 = 0x00ff_5f5f;

fn px(base: u32) -> u32 {
    scale_px(base, crate::dpi::current())
}

/// What the user did to the cards.
pub enum Click {
    Dismiss(u32),
    Action(u32, String),
    /// The pointer entered (`true`) or left a card.
    Hover(u32, bool),
}

struct Card {
    id: u32,
    revision: u32,
    window: Window,
    pixels: Vec<u32>,
    width: u32,
    height: u32,
    buttons: Vec<(Rect, String)>,
    default_action: Option<String>,
}

pub struct Cards {
    conn: RustConnection,
    screen: Screen,
    gc: Gcontext,
    font: FontSet,
    cards: Vec<Card>,
    queued: Vec<Event>,
    /// Work area the current stack hangs in.
    area: Rect,
}

/// Break `text` into at most `max_lines` lines no wider than `width`. A final
/// line that leaves text out ends in an ellipsis.
fn wrap(text: &str, width: u32, max_lines: usize, measure: impl Fn(&str) -> u32) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.lines() {
        let mut line = String::new();
        for word in paragraph.split_whitespace() {
            let joined = if line.is_empty() {
                word.to_string()
            } else {
                format!("{line} {word}")
            };
            if measure(&joined) <= width {
                line = joined;
                continue;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            // A word wider than the card is split between characters.
            for c in word.chars() {
                line.push(c);
                if measure(&line) > width && line.chars().count() > 1 {
                    line.pop();
                    lines.push(std::mem::replace(&mut line, c.to_string()));
                }
            }
            if lines.len() > max_lines {
                break;
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
        if lines.len() > max_lines {
            break;
        }
    }
    if lines.len() > max_lines {
        lines.truncate(max_lines);
        if let Some(last) = lines.last_mut() {
            while !last.is_empty() && measure(&format!("{last}...")) > width {
                last.pop();
            }
            last.push_str("...");
        }
    }
    lines
}

/// The work area holding `point`, from `_NET_WORKAREA` (rwm publishes one
/// rectangle per monitor).
fn area_at(workareas: &[u32], point: (i32, i32), screen: Rect) -> Rect {
    let mut areas = workareas
        .chunks_exact(4)
        .map(|a| Rect::new(a[0] as i32, a[1] as i32, a[2], a[3]));
    let first = areas.clone().next().unwrap_or(screen);
    areas
        .find(|a| {
            // The bar is outside the work area but still on that monitor, so
            // only the horizontal position and a generous margin decide.
            let margin = 64;
            point.0 >= a.x
                && point.0 < a.x + a.w as i32
                && point.1 >= a.y - margin
                && point.1 < a.y + a.h as i32 + margin
        })
        .unwrap_or(first)
}

impl Cards {
    pub fn new() -> Result<Self> {
        let (conn, screen_num) = RustConnection::connect(None)?;
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .cloned()
            .ok_or_else(|| anyhow!("X screen {screen_num} missing from connection setup"))?;
        let gc = conn.generate_id()?;
        conn.create_gc(gc, screen.root, &CreateGCAux::new())?;
        let font = FontSet::load_sized(
            DEFAULT_CONFIG.font,
            Some(scale_font_px(FONT_PX, crate::dpi::current())),
        )?;
        Ok(Self {
            area: Rect::new(
                0,
                0,
                u32::from(screen.width_in_pixels),
                u32::from(screen.height_in_pixels),
            ),
            conn,
            screen,
            gc,
            font,
            cards: Vec::new(),
            queued: Vec::new(),
        })
    }

    pub fn stream(&self) -> BorrowedFd<'_> {
        self.conn.stream().as_fd()
    }

    /// Move any event x11rb has already read into our queue.
    pub fn has_queued(&mut self) -> Result<bool> {
        self.conn.flush()?;
        if let Some(event) = self.conn.poll_for_event()? {
            self.queued.push(event);
        }
        Ok(!self.queued.is_empty())
    }

    pub fn events(&mut self) -> Result<Vec<Click>> {
        let mut events = std::mem::take(&mut self.queued);
        while let Some(event) = self.conn.poll_for_event()? {
            events.push(event);
        }
        let mut clicks = Vec::new();
        for event in events {
            match event {
                Event::Expose(e) if e.count == 0 => {
                    if let Some(card) = self.cards.iter().find(|c| c.window == e.window) {
                        self.present(card)?;
                    }
                }
                Event::EnterNotify(e) | Event::LeaveNotify(e) if e.mode == NotifyMode::NORMAL => {
                    let entered = e.response_type & 0x7f == ENTER_NOTIFY_EVENT;
                    if let Some(card) = self.cards.iter().find(|c| c.window == e.event) {
                        clicks.push(Click::Hover(card.id, entered));
                    }
                }
                Event::ButtonRelease(e) if matches!(e.detail, 1 | 3) => {
                    let Some(card) = self.cards.iter().find(|c| c.window == e.event) else {
                        continue;
                    };
                    let (x, y) = (i32::from(e.event_x), i32::from(e.event_y));
                    if x < 0 || y < 0 || x >= card.width as i32 || y >= card.height as i32 {
                        continue;
                    }
                    let button = card.buttons.iter().find(|(r, _)| {
                        x >= r.x && x < r.x + r.w as i32 && y >= r.y && y < r.y + r.h as i32
                    });
                    let action = button
                        .map(|(_, key)| key)
                        .or(card.default_action.as_ref())
                        .filter(|_| e.detail == 1);
                    clicks.push(match action {
                        Some(key) => Click::Action(card.id, key.clone()),
                        None => Click::Dismiss(card.id),
                    });
                }
                _ => {}
            }
        }
        Ok(clicks)
    }

    /// Make the windows match `notes`.
    pub fn sync(&mut self, notes: &[&Note]) -> Result<()> {
        let mut old = std::mem::take(&mut self.cards);
        if old.is_empty() && !notes.is_empty() {
            self.area = self.current_area()?;
        }
        let area = self.area;
        let width = px(WIDTH).min(area.w.saturating_sub(2 * px(GAP))).max(1);
        let x = area.x + area.w as i32 - width as i32 - px(GAP) as i32;
        let mut y = area.y + px(GAP) as i32;
        for note in notes {
            let existing = old
                .iter()
                .position(|c| c.id == note.id)
                .map(|i| old.remove(i));
            let card = match existing {
                Some(card) if card.revision == note.revision => {
                    self.conn
                        .configure_window(card.window, &ConfigureWindowAux::new().x(x).y(y))?;
                    card
                }
                existing => {
                    let fresh = existing.is_none();
                    let mut card = self.render(note, width);
                    card.window = match existing {
                        Some(previous) => {
                            self.conn.configure_window(
                                previous.window,
                                &ConfigureWindowAux::new()
                                    .x(x)
                                    .y(y)
                                    .width(card.width)
                                    .height(card.height),
                            )?;
                            previous.window
                        }
                        None => self.create_window(x, y, card.width, card.height)?,
                    };
                    // New windows start on top. They are never restacked
                    // later, so they cannot climb over the screen locker.
                    if fresh {
                        self.conn.map_window(card.window)?;
                    }
                    self.present(&card)?;
                    card
                }
            };
            y += card.height as i32 + px(GAP) as i32;
            self.cards.push(card);
        }
        for card in old {
            self.conn.destroy_window(card.window)?;
        }
        self.conn.flush()?;
        Ok(())
    }

    fn current_area(&self) -> Result<Rect> {
        let root = self.screen.root;
        let atom = self
            .conn
            .intern_atom(false, b"_NET_WORKAREA")?
            .reply()?
            .atom;
        let workareas: Vec<u32> = self
            .conn
            .get_property(false, root, atom, AtomEnum::CARDINAL, 0, 64)?
            .reply()?
            .value32()
            .map(Iterator::collect)
            .unwrap_or_default();
        let pointer = self.conn.query_pointer(root)?.reply()?;
        let screen = Rect::new(
            0,
            0,
            u32::from(self.screen.width_in_pixels),
            u32::from(self.screen.height_in_pixels),
        );
        Ok(area_at(
            &workareas,
            (i32::from(pointer.root_x), i32::from(pointer.root_y)),
            screen,
        ))
    }

    fn create_window(&self, x: i32, y: i32, width: u32, height: u32) -> Result<Window> {
        let window = self.conn.generate_id()?;
        self.conn.create_window(
            self.screen.root_depth,
            window,
            self.screen.root,
            clamp_i16(i64::from(x)),
            clamp_i16(i64::from(y)),
            clamp_u16(i64::from(width)),
            clamp_u16(i64::from(height)),
            0,
            WindowClass::INPUT_OUTPUT,
            self.screen.root_visual,
            &CreateWindowAux::new()
                .background_pixel(DEFAULT_CONFIG.colors.norm_bg)
                .override_redirect(1)
                .event_mask(
                    EventMask::EXPOSURE
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::ENTER_WINDOW
                        | EventMask::LEAVE_WINDOW,
                ),
        )?;
        self.conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"rwm-notification\0rwm-notification\0",
        )?;
        let kind = self.conn.intern_atom(false, b"_NET_WM_WINDOW_TYPE")?;
        let value = self
            .conn
            .intern_atom(false, b"_NET_WM_WINDOW_TYPE_NOTIFICATION")?;
        self.conn.change_property32(
            PropMode::REPLACE,
            window,
            kind.reply()?.atom,
            AtomEnum::ATOM,
            &[value.reply()?.atom],
        )?;
        Ok(window)
    }

    fn present(&self, card: &Card) -> Result<()> {
        let depth = self.screen.root_depth;
        let mut image = Image::allocate_native(
            clamp_u16(i64::from(card.width)),
            clamp_u16(i64::from(card.height)),
            depth,
            self.conn.setup(),
        )?;
        write_pixels(&mut image, &card.pixels);
        present::put_image(&self.conn, card.window, self.gc, depth, &image)?;
        Ok(())
    }

    /// Lay out and draw a card. The window is filled in by the caller.
    fn render(&self, note: &Note, width: u32) -> Card {
        let request = &note.request;
        let font = &self.font;
        let colors = DEFAULT_CONFIG.colors;
        let bg = colors.norm_bg & 0x00ff_ffff;
        let accent = if request.urgency == Urgency::Critical {
            ALERT
        } else {
            colors.sel_border & 0x00ff_ffff
        };
        let pad = px(PAD);
        let text_x = pad + px(ICON_COL);
        let text_w = width.saturating_sub(text_x + pad).max(1);
        let line_h = font.height + px(2);
        let title = if request.summary.is_empty() {
            &request.app_name
        } else {
            &request.summary
        };
        let measure = |s: &str| font.text_width(s);
        let title = wrap(&title.replace('\n', " "), text_w, SUMMARY_LINES, measure);
        let body = wrap(&request.body, text_w, BODY_LINES, measure);
        let labelled: Vec<&(String, String)> = request
            .actions
            .iter()
            .filter(|(key, _)| key != "default")
            .take(MAX_ACTIONS)
            .collect();

        let text_h = line_h * (title.len() + body.len()).max(1) as u32;
        let button_h = font.height + px(10);
        let buttons_h = if labelled.is_empty() {
            0
        } else {
            button_h + px(GAP)
        };
        let height = pad * 2 + text_h + buttons_h;
        let mut pixels = vec![bg; width as usize * height as usize];

        let edge = px(BORDER).max(1);
        for (x, y, w, h) in [
            (0, 0, width, edge),
            (0, height - edge, width, edge),
            (0, 0, edge, height),
            (width - edge, 0, edge, height),
        ] {
            FontSet::fill_rect(
                Canvas::new(&mut pixels, width, height),
                x as i32,
                y as i32,
                w,
                h,
                accent,
            );
        }
        let icon = px(ICON_SIZE);
        font.draw_icon_fitted(
            Canvas::new(&mut pixels, width, height),
            Rect::new(pad as i32, pad as i32, icon, icon),
            request.glyph.unwrap_or(BELL),
            accent,
        );

        let mut y = pad as i32;
        let lines = title
            .iter()
            .map(|l| (l, colors.sel_fg))
            .chain(body.iter().map(|l| (l, colors.norm_fg)));
        for (line, color) in lines {
            font.draw_text_at(
                Canvas::new(&mut pixels, width, height),
                TextPlacement {
                    x: text_x as i32,
                    y,
                    width: text_w,
                    lpad: 0,
                },
                line,
                color,
            );
            y += line_h as i32;
        }

        let mut buttons = Vec::new();
        if !labelled.is_empty() {
            let count = labelled.len() as u32;
            let gap = px(GAP);
            let each = width.saturating_sub(2 * pad + gap * (count - 1)) / count;
            let top = (height - pad - button_h) as i32;
            for (i, (key, label)) in labelled.iter().enumerate() {
                let left = (pad + i as u32 * (each + gap)) as i32;
                let rect = Rect::new(left, top, each, button_h);
                FontSet::fill_rect(
                    Canvas::new(&mut pixels, width, height),
                    left,
                    top,
                    each,
                    button_h,
                    colors.norm_border & 0x00ff_ffff,
                );
                let label_w = font.text_width(label).min(each);
                font.draw_text_at(
                    Canvas::new(&mut pixels, width, height),
                    TextPlacement {
                        x: left + ((each - label_w) / 2) as i32,
                        y: top + px(5) as i32,
                        width: label_w,
                        lpad: 0,
                    },
                    label,
                    colors.sel_fg,
                );
                buttons.push((rect, key.clone()));
            }
        }

        Card {
            id: note.id,
            revision: note.revision,
            window: x11rb::NONE,
            pixels,
            width,
            height,
            buttons,
            default_action: request
                .actions
                .iter()
                .find(|(key, _)| key == "default")
                .map(|(key, _)| key.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(s: &str) -> u32 {
        s.chars().count() as u32
    }

    #[test]
    fn text_wraps_by_words_splits_long_ones_and_marks_cuts() {
        assert_eq!(wrap("one two three", 7, 5, chars), ["one two", "three"]);
        assert_eq!(wrap("abcdefgh", 3, 5, chars), ["abc", "def", "gh"]);
        assert_eq!(wrap("a\nb c", 9, 5, chars), ["a", "b c"]);
        assert_eq!(
            wrap("one two three four", 7, 2, chars),
            ["one two", "thre..."]
        );
        assert!(wrap("", 5, 2, chars).is_empty());
    }

    #[test]
    fn cards_follow_the_monitor_under_the_pointer() {
        let areas = [0, 32, 800, 568, 800, 32, 1024, 736];
        let screen = Rect::new(0, 0, 1824, 768);
        assert_eq!(area_at(&areas, (900, 5), screen).x, 800);
        assert_eq!(area_at(&areas, (10, 300), screen).x, 0);
        assert_eq!(area_at(&[], (10, 10), screen).w, 1824);
    }
}
