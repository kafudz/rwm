//! The notification list: ids, replacement, expiry and which ones are shown.
//! No X or D-Bus here, so it can be tested directly.

use std::time::{Duration, Instant};

/// Cards on screen at once; later ones wait their turn.
pub const MAX_VISIBLE: usize = 5;
/// Notifications kept in total, so a runaway sender cannot use up memory.
const MAX_STORED: usize = 64;
const MAX_SUMMARY: usize = 200;
const MAX_BODY: usize = 1000;
pub const MAX_ACTIONS: usize = 3;

const LOW_TIMEOUT: Duration = Duration::from_secs(4);
const NORMAL_TIMEOUT: Duration = Duration::from_secs(6);

/// Reasons carried by the `NotificationClosed` signal.
pub const EXPIRED: u32 = 1;
pub const DISMISSED: u32 = 2;
pub const CLOSED: u32 = 3;
pub const UNDEFINED: u32 = 4;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

/// What a `Notify` call asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    pub app_name: String,
    pub replaces_id: u32,
    pub summary: String,
    pub body: String,
    /// Icon for rwm's own events; other senders get the bell.
    pub glyph: Option<char>,
    /// `(key, label)` pairs.
    pub actions: Vec<(String, String)>,
    pub urgency: Urgency,
    pub resident: bool,
    /// Milliseconds: -1 lets the server decide, 0 never expires.
    pub timeout: i32,
}

#[derive(Debug, Clone)]
pub struct Note {
    pub id: u32,
    pub request: Request,
    /// Bumped on every replacement, so the card is redrawn.
    pub revision: u32,
    /// Set once the card is shown; the countdown starts then, not on arrival.
    pub deadline: Option<Instant>,
    pub shown: bool,
}

#[derive(Debug, Default)]
pub struct Store {
    notes: Vec<Note>,
    last_id: u32,
}

fn truncate(text: &mut String, max: usize) {
    if let Some((at, _)) = text.char_indices().nth(max) {
        text.truncate(at);
        text.push('\u{2026}');
    }
}

/// Whether `inner` (the text between `<` and `>`) is one of the tags the
/// notification specification allows, rather than text that looks like one.
fn is_markup(inner: &str) -> bool {
    let closing = inner.starts_with('/');
    let body = inner
        .trim_start_matches('/')
        .trim_end_matches('/')
        .trim_end();
    let (name, attributes) = body.split_once(' ').unwrap_or((body, ""));
    match name {
        "b" | "i" | "u" | "br" => attributes.is_empty(),
        "a" | "img" => closing || attributes.contains('='),
        _ => false,
    }
}

/// Remove markup tags and decode the basic entities. rwm does not advertise
/// `body-markup`, but plenty of senders use it regardless.
pub fn plain_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let tag = rest.find('>').map(|end| (end, &rest[1..end]));
        match tag {
            Some((end, inner)) if is_markup(inner) => {
                if inner.starts_with("br") {
                    out.push('\n');
                }
                rest = &rest[end + 1..];
            }
            _ => {
                out.push('<');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

impl Store {
    /// Add or replace a notification. Returns its id and the ids pushed out
    /// to stay within the limit.
    pub fn notify(&mut self, mut request: Request) -> (u32, Vec<u32>) {
        truncate(&mut request.summary, MAX_SUMMARY);
        truncate(&mut request.app_name, MAX_SUMMARY);
        request.body = plain_text(&request.body);
        truncate(&mut request.body, MAX_BODY);
        request.actions.truncate(MAX_ACTIONS + 1);

        let replaces = request.replaces_id;
        if let Some(note) = self.notes.iter_mut().find(|n| n.id == replaces) {
            note.request = request;
            note.revision = note.revision.wrapping_add(1);
            note.deadline = None;
            note.shown = false;
            return (replaces, Vec::new());
        }
        let id = if replaces != 0 {
            replaces
        } else {
            loop {
                self.last_id = self.last_id.checked_add(1).unwrap_or(1);
                if !self.notes.iter().any(|n| n.id == self.last_id) {
                    break self.last_id;
                }
            }
        };
        self.notes.push(Note {
            id,
            request,
            revision: 0,
            deadline: None,
            shown: false,
        });
        let excess = self.notes.len().saturating_sub(MAX_STORED);
        let dropped = self.notes.drain(..excess).map(|n| n.id).collect();
        (id, dropped)
    }

    pub fn close(&mut self, id: u32) -> Option<Note> {
        let at = self.notes.iter().position(|n| n.id == id)?;
        Some(self.notes.remove(at))
    }

    /// Stop the countdown while the pointer is on a card, and restart it in
    /// full when it leaves.
    pub fn hold(&mut self, id: u32, held: bool, now: Instant) {
        if let Some(note) = self.notes.iter_mut().find(|n| n.id == id && n.shown) {
            note.deadline = if held {
                None
            } else {
                timeout_of(&note.request).map(|t| now + t)
            };
        }
    }

    pub fn get(&self, id: u32) -> Option<&Note> {
        self.notes.iter().find(|n| n.id == id)
    }

    /// The cards to show, oldest first, starting their countdowns. Critical
    /// ones are never held back behind others.
    pub fn visible(&mut self, now: Instant) -> Vec<&Note> {
        let mut order: Vec<usize> = (0..self.notes.len()).collect();
        order.sort_by_key(|&i| (self.notes[i].request.urgency != Urgency::Critical, i));
        order.truncate(MAX_VISIBLE);
        order.sort_unstable();
        for &i in &order {
            let note = &mut self.notes[i];
            if !note.shown {
                note.shown = true;
                note.deadline = timeout_of(&note.request).map(|t| now + t);
            }
        }
        order.iter().map(|&i| &self.notes[i]).collect()
    }

    pub fn expire(&mut self, now: Instant) -> Vec<u32> {
        let mut expired = Vec::new();
        self.notes.retain(|n| {
            let done = n.deadline.is_some_and(|d| d <= now);
            if done {
                expired.push(n.id);
            }
            !done
        });
        expired
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.notes.iter().filter_map(|n| n.deadline).min()
    }
}

fn timeout_of(request: &Request) -> Option<Duration> {
    match u64::try_from(request.timeout) {
        Ok(0) => None,
        Ok(ms) => Some(Duration::from_millis(ms)),
        Err(_) => match request.urgency {
            Urgency::Low => Some(LOW_TIMEOUT),
            Urgency::Normal => Some(NORMAL_TIMEOUT),
            Urgency::Critical => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(summary: &str, timeout: i32) -> Request {
        Request {
            summary: summary.into(),
            timeout,
            ..Request::default()
        }
    }

    #[test]
    fn replacing_keeps_the_id_and_restarts_the_countdown() {
        let mut store = Store::default();
        let now = Instant::now();
        let (id, _) = store.notify(request("a", 1000));
        store.visible(now);
        let mut again = request("b", 5000);
        again.replaces_id = id;
        assert_eq!(store.notify(again).0, id);
        store.visible(now);
        assert!(store.expire(now + Duration::from_secs(2)).is_empty());
        assert_eq!(store.get(id).unwrap().request.summary, "b");
        assert_eq!(store.expire(now + Duration::from_secs(6)), [id]);
    }

    #[test]
    fn hidden_notifications_do_not_count_down() {
        let mut store = Store::default();
        let now = Instant::now();
        for _ in 0..=MAX_VISIBLE {
            store.notify(request("a", 1000));
        }
        assert_eq!(store.visible(now).len(), MAX_VISIBLE);
        let later = now + Duration::from_secs(2);
        assert_eq!(store.expire(later).len(), MAX_VISIBLE);
        assert_eq!(store.visible(later).len(), 1);
        assert!(store.expire(later).is_empty());
    }

    #[test]
    fn critical_stays_until_dismissed_and_jumps_the_queue() {
        let mut store = Store::default();
        for _ in 0..MAX_VISIBLE {
            store.notify(request("a", -1));
        }
        let mut urgent = request("low battery", -1);
        urgent.urgency = Urgency::Critical;
        let (id, _) = store.notify(urgent);
        let now = Instant::now();
        assert!(store.visible(now).iter().any(|n| n.id == id));
        assert_eq!(store.get(id).unwrap().deadline, None);
    }

    #[test]
    fn a_hovered_card_waits() {
        let mut store = Store::default();
        let now = Instant::now();
        let (id, _) = store.notify(request("a", 1000));
        store.visible(now);
        store.hold(id, true, now);
        let later = now + Duration::from_secs(5);
        assert!(store.expire(later).is_empty());
        store.hold(id, false, later);
        assert_eq!(store.expire(later + Duration::from_secs(2)), [id]);
    }

    #[test]
    fn a_flood_is_bounded() {
        let mut store = Store::default();
        let mut dropped = 0;
        for _ in 0..200 {
            dropped += store.notify(request(&"x".repeat(5000), 0)).1.len();
        }
        assert_eq!(dropped, 200 - MAX_STORED);
        assert!(store.get(200).unwrap().request.summary.chars().count() <= MAX_SUMMARY + 1);
    }

    #[test]
    fn markup_is_removed_but_plain_angle_brackets_stay() {
        assert_eq!(
            plain_text("<b>1 &lt; 2</b><br/><a href=\"x\">link</a>"),
            "1 < 2\nlink"
        );
        assert_eq!(plain_text("x < y > z"), "x < y > z");
        assert_eq!(plain_text("a<b && c>d"), "a<b && c>d");
        assert_eq!(plain_text("Vec<String>"), "Vec<String>");
    }
}
