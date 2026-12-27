//! Clock formatting, status icons, background ticker, and DPI scaling helpers.

#![allow(clippy::cast_possible_truncation)]
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as ProtoConnectionExt, PropMode, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;

use crate::font::dpi_scale;
use crate::network::status_text;

pub const CLOCK_ICON: &str = "\u{f0150}";
/// Calendar glyph drawn before the date (nf-md-calendar).
pub const CALENDAR_ICON: &str = "\u{f00ed}";
/// Lock glyph shown while Caps Lock is active (nf-fa-lock).
pub const CAPS_ICON: &str = "\u{f023}";

/// Preferred square layout/hit-test cell for the centered clock icon at 96 DPI.
pub const CLOCK_ICON_SIZE: u32 = 16;
pub const CLOCK_ICON_GAP: u32 = 8;
pub const CAPS_ICON_SIZE: u32 = 16;
/// Visible space between the launcher icon and the first status label, which
/// is drawn to its right.
pub const LAUNCHER_NETWORK_GAP: u32 = 15;

/// Application launcher button (nf-md-magnify, a search icon), just right of
/// the Caps Lock status icon.
pub const LAUNCHER_ICON: &str = "\u{f0349}";
/// Text label drawn for the launcher button instead of an icon.
pub const LAUNCHER_LABEL: &str = "MENU";
/// Minimum layout/hit-test width of the launcher button at 96 DPI.
pub const LAUNCHER_ICON_SIZE: u32 = 14;
/// Visible space between the tray and launcher in the default layout; when
/// the tray is hidden, this is the direct gap between Caps Lock and MENU.
pub const LAUNCHER_GAP: u32 = 20;

const TICK_INTERVAL: Duration = Duration::from_secs(1);
/// Network, audio, Bluetooth and battery icons do not need process-spawning
/// service queries every second. Keep those queries off the clock heartbeat.
const STATUS_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// Scale a 96-DPI integer pixel measurement to `dpi`, keeping at least `1` px
/// whenever `base > 0`.
pub fn scale_px(base: u32, dpi: f32) -> u32 {
    if base == 0 {
        return 0;
    }
    let scale = dpi_scale(dpi);
    ((base as f32) * scale).round().max(1.0) as u32
}

/// Scale a 96-DPI font pixel size to `dpi`.
pub fn scale_font_px(base: f32, dpi: f32) -> f32 {
    let clean_base = if base.is_finite() && base > 0.0 {
        base
    } else {
        12.0
    };
    (clean_base * dpi_scale(dpi)).round().max(1.0)
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn civil_from_days(days_since_epoch: i64) -> (i32, u32, u32, u32) {
    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y } as i32;
    // 1970-01-01 was a Thursday (index 3 in Mon=0..Sun=6).
    let weekday = ((days_since_epoch + 3).rem_euclid(7)) as u32;
    (year, m as u32, d as u32, weekday)
}

/// Parse a `%z`-style UTC offset (`+0700`, `-0530`, `+07:00`, `+07`) into
/// seconds east of UTC.
pub fn parse_utc_offset(text: &str) -> Option<i64> {
    let text = text.trim();
    let sign = match text.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let digits: String = text[1..].chars().filter(|&c| c != ':').collect();
    if !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (hours, minutes): (i64, i64) = match digits.len() {
        2 => (digits.parse().ok()?, 0),
        4 => (digits[..2].parse().ok()?, digits[2..].parse().ok()?),
        _ => return None,
    };
    if hours > 14 || minutes > 59 {
        return None;
    }
    Some(sign * (hours * 3_600 + minutes * 60))
}

/// How long a looked-up UTC offset is trusted. Daylight-saving changes and
/// `timedatectl set-timezone` are picked up within this time.
const OFFSET_REFRESH: Duration = Duration::from_secs(300);

/// The last `(offset seconds east of UTC, abbreviation)` looked up and when.
static OFFSET_CACHE: Mutex<Option<(Instant, i64, String)>> = Mutex::new(None);

fn be_u32(data: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(off..off + 4)?.try_into().ok()?))
}

fn be_i32(data: &[u8], off: usize) -> Option<i32> {
    Some(i32::from_be_bytes(data.get(off..off + 4)?.try_into().ok()?))
}

fn be_i64(data: &[u8], off: usize) -> Option<i64> {
    Some(i64::from_be_bytes(data.get(off..off + 8)?.try_into().ok()?))
}

/// Offset and abbreviation in effect at `ts` from one TZif block starting at
/// `hdr`, plus the offset just past the block (where a v2 header follows).
/// `time_size` is 4 for the v1 block and 8 for the v2 block.
fn tzif_block(data: &[u8], hdr: usize, ts: i64, time_size: usize) -> Option<(i64, String, usize)> {
    if data.get(hdr..hdr + 4)? != b"TZif" {
        return None;
    }
    // Counts start at byte 20: isutcnt, isstdcnt, leapcnt, timecnt,
    // typecnt, charcnt (each a big-endian u32).
    let leapcnt = be_u32(data, hdr + 28)? as usize;
    let timecnt = be_u32(data, hdr + 32)? as usize;
    let typecnt = be_u32(data, hdr + 36)? as usize;
    let charcnt = be_u32(data, hdr + 40)? as usize;
    let isutcnt = be_u32(data, hdr + 20)? as usize;
    let isstdcnt = be_u32(data, hdr + 24)? as usize;
    if typecnt == 0 {
        return None;
    }
    let trans_start = hdr.checked_add(44)?;
    let idx_start = trans_start.checked_add(timecnt.checked_mul(time_size)?)?;
    let tt_start = idx_start.checked_add(timecnt)?;
    let abbr_start = tt_start.checked_add(typecnt.checked_mul(6)?)?;
    let end = abbr_start
        .checked_add(charcnt)?
        .checked_add(leapcnt.checked_mul(time_size + 4)?)?
        .checked_add(isstdcnt)?
        .checked_add(isutcnt)?;
    if end > data.len() {
        return None;
    }

    // Latest transition at or before `ts` selects the ttinfo; before the
    // first transition use the first standard-time ttinfo, else ttinfo 0.
    let mut chosen: Option<usize> = None;
    for i in 0..timecnt {
        let t = if time_size == 8 {
            be_i64(data, trans_start + i * 8)?
        } else {
            be_i32(data, trans_start + i * 4)? as i64
        };
        if t <= ts {
            chosen = Some(*data.get(idx_start + i)? as usize);
        } else {
            break;
        }
    }
    let type_idx = match chosen {
        Some(idx) if idx < typecnt => idx,
        _ => (0..typecnt)
            .find(|&i| data.get(tt_start + i * 6 + 4) == Some(&0))
            .unwrap_or(0),
    };
    let tt = tt_start + type_idx * 6;
    let offset = be_i32(data, tt)? as i64;
    let abbr_ind = *data.get(tt + 5)? as usize;
    let abbrev = data
        .get(abbr_start + abbr_ind..abbr_start + charcnt)
        .map(|bytes| {
            String::from_utf8_lossy(
                &bytes[..bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())],
            )
            .into_owned()
        })
        .unwrap_or_default();
    Some((offset, abbrev, end))
}

/// `(offset, abbreviation)` in effect at `ts` in TZif data. Version 2+
/// files carry a second, 64-bit block after the v1 block; prefer it.
fn tzif_offset_at(data: &[u8], ts: i64) -> Option<(i64, String)> {
    let version = *data.get(4)?;
    let (offset, abbrev, v1_end) = tzif_block(data, 0, ts, 4)?;
    if version >= b'2' {
        if let Some((offset, abbrev, _)) = tzif_block(data, v1_end, ts, 8) {
            return Some((offset, abbrev));
        }
    }
    Some((offset, abbrev))
}

fn parse_digits(text: &str) -> Option<i64> {
    if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        text.parse().ok()
    } else {
        None
    }
}

/// Fallback for POSIX `TZ` strings that are not zoneinfo file names, e.g.
/// `EST5`, `CST-8`, `<+07>-7`. POSIX counts the offset the other way round
/// (what to add to local time to get UTC), so it is negated here. A DST
/// suffix (`EST5EDT,...`) is ignored: the standard-time offset is used.
fn posix_tz_std(name: &str) -> Option<(i64, String)> {
    let (abbr, rest) = if let Some(rest) = name.strip_prefix('<') {
        let end = rest.find('>')?;
        (&rest[..end], &rest[end + 1..])
    } else {
        let width: usize = name
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .map(|c| c.len_utf8())
            .sum();
        if width == 0 {
            return None;
        }
        (&name[..width], &name[width..])
    };
    let (sign, rest) = match rest.strip_prefix('-') {
        Some(rest) => (-1i64, rest),
        None => (1i64, rest.strip_prefix('+').unwrap_or(rest)),
    };
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() > 3 {
        return None;
    }
    let hours = parse_digits(parts.first().copied()?)?;
    let minutes = parts.get(1).map_or(Some(0), |p| parse_digits(p))?;
    let seconds = parts.get(2).map_or(Some(0), |p| parse_digits(p))?;
    if hours > 24 || minutes > 59 || seconds > 59 {
        return None;
    }
    Some((
        -(sign * (hours * 3_600 + minutes * 60 + seconds)),
        abbr.to_string(),
    ))
}

/// Resolve a `TZ` value (zone name, absolute path, or POSIX rule string)
/// to the offset/abbreviation in effect at `ts`.
fn offset_for_tz_name(name: &str, ts: i64) -> Option<(i64, String)> {
    let name = name.strip_prefix(':').unwrap_or(name);
    let mut candidates: Vec<PathBuf> = Vec::new();
    if Path::new(name).is_absolute() {
        candidates.push(PathBuf::from(name));
    } else {
        if let Ok(dir) = env::var("TZDIR") {
            if !dir.is_empty() {
                candidates.push(Path::new(&dir).join(name));
            }
        }
        for dir in [
            "/usr/share/zoneinfo",
            "/usr/share/zoneinfo.default",
            "/etc/zoneinfo",
        ] {
            candidates.push(Path::new(dir).join(name));
        }
    }
    for candidate in &candidates {
        if let Ok(data) = fs::read(candidate) {
            if let Some(found) = tzif_offset_at(&data, ts) {
                return Some(found);
            }
        }
    }
    posix_tz_std(name)
}

/// `(offset, abbreviation)` for the system zone at `ts`, from `TZ` or
/// `/etc/localtime` TZif data. Pure Rust; no `date(1)` subprocess.
fn zone_offset_at(ts: i64) -> Option<(i64, String)> {
    if let Ok(tz) = env::var("TZ") {
        let tz = tz.trim();
        if !tz.is_empty() {
            if let Some(found) = offset_for_tz_name(tz, ts) {
                return Some(found);
            }
        }
    }
    let data = fs::read("/etc/localtime").ok()?;
    tzif_offset_at(&data, ts)
}

/// Seconds east of UTC and the zone abbreviation (`%Z`), cached for
/// `OFFSET_REFRESH`. When the zone cannot be determined the last known
/// answer is kept, and UTC is used only if there never was one.
fn local_offset_and_abbrev() -> (i64, String) {
    let cached = {
        let guard = OFFSET_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .map(|(at, offset, abbrev)| (*at, *offset, abbrev.clone()))
    };
    if let Some((at, offset, abbrev)) = &cached {
        if at.elapsed() < OFFSET_REFRESH {
            return (*offset, abbrev.clone());
        }
    }
    let (offset, abbrev) = zone_offset_at(unix_seconds() as i64)
        .or_else(|| cached.map(|(_, offset, abbrev)| (offset, abbrev)))
        .unwrap_or_else(|| (0, String::new()));
    *OFFSET_CACHE.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((Instant::now(), offset, abbrev.clone()));
    (offset, abbrev)
}

fn local_offset_secs() -> i64 {
    local_offset_and_abbrev().0
}

fn format_clock_and_date() -> (String, String) {
    format_local(unix_seconds() as i64 + local_offset_secs())
}

/// Calendar/clock fields of a moment already shifted to local time.
struct CivilParts {
    year: i32,
    month: u32,
    day: u32,
    /// Monday = 0.
    weekday: u32,
    hour: u32,
    minute: u32,
    second: u32,
}

fn civil_parts(local_secs: i64) -> CivilParts {
    let days = local_secs.div_euclid(86_400);
    let tod = local_secs.rem_euclid(86_400);
    let (year, month, day, weekday) = civil_from_days(days);
    CivilParts {
        year,
        month,
        day,
        weekday,
        hour: ((tod / 3_600) % 24) as u32,
        minute: ((tod % 3_600) / 60) as u32,
        second: (tod % 60) as u32,
    }
}

/// Format a time given as seconds since the epoch *already shifted to local
/// time*, as `("HH:MM", "Wed, Nov 25, 2026")`.
fn format_local(local_secs: i64) -> (String, String) {
    let p = civil_parts(local_secs);

    const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    let time_str = format!("{:02}:{:02}", p.hour, p.minute);
    let date_str = format!(
        "{}, {} {:02}, {}",
        WEEKDAYS[p.weekday as usize],
        MONTHS[p.month.saturating_sub(1) as usize],
        p.day,
        p.year
    );
    (time_str, date_str)
}

/// Splits combined clock/status text into `(tail_without_caps, caps_lock_active)`.
pub fn clock_text_parts(text: &str) -> Option<(&str, bool)> {
    const CAPS_SUFFIX: &str = "  [CAPS]";
    if let Some(stripped) = text.strip_suffix(CAPS_SUFFIX) {
        Some((stripped, true))
    } else if text.contains("  |  ") || text.contains(':') {
        Some((text, false))
    } else {
        None
    }
}

/// Splits the bar line `Sun 27 Dec  09:11` into its date and time. A bare
/// time has no date part.
pub fn split_date_time(text: &str) -> (Option<&str>, &str) {
    match text.split_once("  ") {
        Some((date, time)) => (Some(date), time),
        None => (None, text),
    }
}

/// Returns formatted clock time (without date or status icons).
pub fn clock_text(caps_lock: bool) -> String {
    let (time_str, _) = format_clock_and_date();
    let caps = if caps_lock { "  [CAPS]" } else { "" };
    format!("{time_str}{caps}")
}

/// Returns the bar clock line: a compact day status (weekday, day of month
/// and month) followed by the time, e.g. `Fri 25 Dec  14:32`. The locker
/// keeps using [`clock_text`] because it draws its own full date line.
pub fn bar_clock_text(caps_lock: bool) -> String {
    format_local_bar_clock(unix_seconds() as i64 + local_offset_secs(), caps_lock)
}

/// Format `local_secs` (already shifted to local time) as the bar clock
/// line, e.g. `Wed 25 Nov  23:30`.
fn format_local_bar_clock(local_secs: i64, caps_lock: bool) -> String {
    let p = civil_parts(local_secs);

    const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    let caps = if caps_lock { "  [CAPS]" } else { "" };
    format!(
        "{} {:02} {}  {:02}:{:02}{caps}",
        WEEKDAYS[p.weekday as usize],
        p.day,
        MONTHS[p.month.saturating_sub(1) as usize],
        p.hour,
        p.minute
    )
}

/// Format the local date/time with a small pure-Rust subset of strftime,
/// e.g. `"+%Y-%m-%d"` (the leading `+` is accepted and ignored, matching
/// the old `date(1)` invocation). Supported specifiers: `%Y %m %d %e %H %M
/// %S %a %A %b %B %h %F %T %R %z %Z %%`. Unknown specifiers are passed
/// through literally. An empty format yields the bar date string.
pub fn date_output(fmt: &str) -> String {
    let fmt = fmt.strip_prefix('+').unwrap_or(fmt);
    if fmt.is_empty() {
        return format_clock_and_date().1;
    }
    let (offset, abbrev) = local_offset_and_abbrev();
    let p = civil_parts(unix_seconds() as i64 + offset);

    const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const WEEKDAYS_FULL: [&str; 7] = [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    const MONTHS_FULL: [&str; 12] = [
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

    let weekday = p.weekday as usize;
    let month = p.month.saturating_sub(1) as usize;
    let mut out = String::new();
    let mut chars = fmt.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let Some(spec) = chars.next() else {
            out.push('%');
            break;
        };
        match spec {
            'Y' => out.push_str(&format!("{:04}", p.year)),
            'm' => out.push_str(&format!("{:02}", p.month)),
            'd' => out.push_str(&format!("{:02}", p.day)),
            'e' => out.push_str(&format!("{:2}", p.day)),
            'H' => out.push_str(&format!("{:02}", p.hour)),
            'M' => out.push_str(&format!("{:02}", p.minute)),
            'S' => out.push_str(&format!("{:02}", p.second)),
            'a' => out.push_str(WEEKDAYS[weekday]),
            'A' => out.push_str(WEEKDAYS_FULL[weekday]),
            'b' | 'h' => out.push_str(MONTHS[month]),
            'B' => out.push_str(MONTHS_FULL[month]),
            'F' => out.push_str(&format!("{:04}-{:02}-{:02}", p.year, p.month, p.day)),
            'T' => out.push_str(&format!("{:02}:{:02}:{:02}", p.hour, p.minute, p.second)),
            'R' => out.push_str(&format!("{:02}:{:02}", p.hour, p.minute)),
            'z' => {
                let sign = if offset < 0 { '-' } else { '+' };
                let abs = offset.abs();
                out.push_str(&format!(
                    "{sign}{:02}{:02}",
                    abs / 3_600,
                    (abs % 3_600) / 60
                ));
            }
            'Z' => out.push_str(&abbrev),
            '%' => out.push('%'),
            other => {
                out.push('%');
                out.push(other);
            }
        }
    }
    out
}

/// Spawns a background ticker thread that periodically updates root properties
/// for clock and network status on X11.
pub fn spawn_ticker(
    root: Window,
    clock_tick: u32,
    network_status: u32,
    system_status: u32,
    utf8_string: u32,
) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("rwm-clock-ticker".into())
        .spawn(move || {
            let Ok((conn, _)) = RustConnection::connect(None) else {
                return;
            };

            // Keep potentially slow nmcli/bluetoothctl/pactl calls off this
            // thread. Otherwise one slow service delays the 1 Hz clock
            // heartbeat and therefore makes the bar clock visibly stutter.
            let (status_tx, status_rx) = mpsc::channel();
            let _status_worker = match thread::Builder::new()
                .name("rwm-status-poller".into())
                .spawn(move || loop {
                    if status_tx.send(status_text()).is_err() {
                        break;
                    }
                    thread::sleep(STATUS_REFRESH_INTERVAL);
                }) {
                Ok(worker) => Some(worker),
                Err(error) => {
                    tracing::warn!("could not start status poller: {error}");
                    None
                }
            };

            // Module collectors (especially user scripts) must never run on
            // the clock/X-property heartbeat. Keep only the newest snapshot
            // in a one-slot channel so a slow sampler cannot build a backlog.
            let (module_tx, module_rx) = mpsc::sync_channel(1);
            let _module_worker = if crate::modules::has_enabled_modules() {
                match thread::Builder::new()
                    .name("rwm-module-poller".into())
                    .spawn(move || {
                        let mut sampler = crate::modules::Sampler::default();
                        loop {
                            let snapshot = sampler.sample_wire();
                            match module_tx.try_send(snapshot) {
                                Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                                Err(mpsc::TrySendError::Disconnected(_)) => break,
                            }
                            thread::sleep(Duration::from_secs(1));
                        }
                    }) {
                    Ok(worker) => Some(worker),
                    Err(error) => {
                        tracing::warn!("could not start module poller: {error}");
                        None
                    }
                }
            } else {
                // Drop the sender so the receiver is immediately disconnected;
                // the ticker then skips module updates without waking a sampler.
                drop(module_tx);
                None
            };

            let mut tick_counter: u32 = 0;
            let mut last_minute: Option<u64> = None;
            let mut last_network_text: Option<String> = None;
            let mut last_system_text: Option<String> = None;
            loop {
                thread::sleep(TICK_INTERVAL);
                tick_counter = tick_counter.wrapping_add(1);
                let mut latest_system_text = None;
                while let Ok(text) = module_rx.try_recv() {
                    latest_system_text = Some(text);
                }
                if let Some(text) = latest_system_text {
                    if last_system_text.as_ref() != Some(&text) {
                        crate::util::discard_logged(
                            ProtoConnectionExt::change_property(
                                &conn,
                                PropMode::REPLACE,
                                root,
                                system_status,
                                utf8_string,
                                8,
                                text.len() as u32,
                                text.as_bytes(),
                            ),
                            "publish status property",
                        );
                        last_system_text = Some(text);
                    }
                }

                // Drain the channel and retain only the newest completed
                // snapshot. Publish only when its value changes; this avoids
                // needless X property notifications and bar redraws.
                let mut latest_network_text = None;
                while let Ok(text) = status_rx.try_recv() {
                    latest_network_text = Some(text);
                }
                if let Some(net) = latest_network_text {
                    if last_network_text.as_ref() != Some(&net) {
                        crate::util::discard_logged(
                            ProtoConnectionExt::change_property(
                                &conn,
                                PropMode::REPLACE,
                                root,
                                network_status,
                                utf8_string,
                                8,
                                net.len() as u32,
                                net.as_bytes(),
                            ),
                            "publish status property",
                        );
                        last_network_text = Some(net);
                    }
                }

                // The bar clock changes once a minute (its day label flips
                // at midnight, together with the minute), so wake the
                // window manager only then (once a minute, not per second).
                // Status and module snapshots above are published on change.
                let minute = unix_seconds() / 60;
                if last_minute != Some(minute) {
                    last_minute = Some(minute);
                    crate::util::discard_logged(
                        WrapperConnectionExt::change_property32(
                            &conn,
                            PropMode::REPLACE,
                            root,
                            clock_tick,
                            utf8_string,
                            &[tick_counter],
                        ),
                        "publish clock tick",
                    );
                }
                if conn.flush().is_err() {
                    break;
                }
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_px_preserves_96_dpi_and_zero() {
        assert_eq!(scale_px(0, 96.0), 0);
        assert_eq!(scale_px(0, 144.0), 0);
        assert_eq!(scale_px(14, 96.0), 14);
        assert_eq!(scale_px(10, 96.0), 10);
        assert_eq!(scale_px(14, 144.0), 21);
    }

    #[test]
    fn scale_font_px_handles_invalid_and_scaled_dpi() {
        assert_eq!(scale_font_px(13.0, 96.0), 13.0);
        assert_eq!(scale_font_px(13.0, 192.0), 26.0);
        assert_eq!(scale_font_px(f32::NAN, 96.0), 12.0);
    }

    /// Build a single-block TZif file: `times` transitions with 8-byte (v2)
    /// or 4-byte entries selecting ttinfos `(offset, isdst, abbr_index)`.
    fn make_tzif(
        version: u8,
        times: &[i64],
        indices: &[u8],
        ttinfos: &[(i32, u8, u8)],
        chars: &[u8],
    ) -> Vec<u8> {
        fn block(
            out: &mut Vec<u8>,
            version: u8,
            times: &[i64],
            indices: &[u8],
            ttinfos: &[(i32, u8, u8)],
            chars: &[u8],
            size8: bool,
        ) {
            out.extend_from_slice(b"TZif");
            out.push(version);
            out.resize(out.len() + 15, 0);
            for count in [
                0u32,
                0,
                0,
                times.len() as u32,
                ttinfos.len() as u32,
                chars.len() as u32,
            ] {
                out.extend_from_slice(&count.to_be_bytes());
            }
            for &t in times {
                if size8 {
                    out.extend_from_slice(&t.to_be_bytes());
                } else {
                    out.extend_from_slice(&(t as i32).to_be_bytes());
                }
            }
            out.extend_from_slice(indices);
            for &(offset, isdst, abbr) in ttinfos {
                out.extend_from_slice(&offset.to_be_bytes());
                out.push(isdst);
                out.push(abbr);
            }
            out.extend_from_slice(chars);
        }
        let mut out = Vec::new();
        if version >= b'2' {
            // v1 block with decoy offsets, then the real v2 block.
            let decoys: Vec<(i32, u8, u8)> = ttinfos.iter().map(|_| (111, 0, 0)).collect();
            block(&mut out, b'2', times, indices, &decoys, chars, false);
            block(&mut out, b'2', times, indices, ttinfos, chars, true);
        } else {
            block(&mut out, version, times, indices, ttinfos, chars, false);
        }
        out
    }

    #[test]
    fn tzif_v1_selects_offset_and_abbreviation_by_transition() {
        let data = make_tzif(
            0,
            &[1_000, 2_000],
            &[0, 1],
            &[(3_600, 0, 0), (7_200, 1, 4)],
            b"AAA\0BBB\0",
        );
        // Before the first transition: first standard-time ttinfo.
        assert_eq!(tzif_offset_at(&data, 500), Some((3_600, "AAA".to_string())));
        assert_eq!(
            tzif_offset_at(&data, 1_500),
            Some((3_600, "AAA".to_string()))
        );
        assert_eq!(
            tzif_offset_at(&data, 2_500),
            Some((7_200, "BBB".to_string()))
        );
    }

    #[test]
    fn tzif_v2_prefers_the_64bit_block() {
        let data = make_tzif(
            b'2',
            &[1_000, 2_000],
            &[1, 0],
            &[(3_600, 0, 0), (7_200, 1, 4)],
            b"AAA\0BBB\0",
        );
        assert_eq!(
            tzif_offset_at(&data, 1_500),
            Some((7_200, "BBB".to_string()))
        );
        assert_eq!(
            tzif_offset_at(&data, 2_500),
            Some((3_600, "AAA".to_string()))
        );
    }

    #[test]
    fn tzif_rejects_malformed_data() {
        assert_eq!(tzif_offset_at(&[], 0), None);
        assert_eq!(tzif_offset_at(b"TZif", 0), None);
        assert_eq!(tzif_offset_at(b"NOPE....................", 0), None);
        let mut truncated = make_tzif(0, &[1_000], &[0], &[(3_600, 0, 0)], b"AAA\0");
        truncated.truncate(10);
        assert_eq!(tzif_offset_at(&truncated, 0), None);
    }

    #[test]
    fn posix_tz_strings_negate_the_offset() {
        assert_eq!(posix_tz_std("EST5"), Some((-5 * 3_600, "EST".to_string())));
        assert_eq!(posix_tz_std("CST-8"), Some((8 * 3_600, "CST".to_string())));
        assert_eq!(posix_tz_std("UTC0"), Some((0, "UTC".to_string())));
        assert_eq!(
            posix_tz_std("<+07>-7"),
            Some((7 * 3_600, "+07".to_string()))
        );
        assert_eq!(posix_tz_std("CET-1:30"), Some((5_400, "CET".to_string())));
        assert_eq!(posix_tz_std("EST"), None);
        assert_eq!(posix_tz_std(""), None);
        assert_eq!(posix_tz_std("EST25"), None);
    }

    #[test]
    fn date_output_expands_the_supported_specifiers() {
        let ymd = date_output("+%Y-%m-%d");
        assert_eq!(ymd.len(), 10, "got {ymd:?}");
        assert_eq!(ymd.as_bytes()[4], b'-');
        assert_eq!(ymd.as_bytes()[7], b'-');
        let hm = date_output("%H:%M");
        assert_eq!(hm.len(), 5, "got {hm:?}");
        assert_eq!(hm.as_bytes()[2], b':');
        assert!(date_output("%F").len() == 10);
        assert!(date_output("%Y|%%").ends_with('%'));
        assert!(!date_output("").is_empty());
        assert!(!date_output("%z").is_empty());
    }

    #[test]
    fn parses_utc_offset_text() {
        assert_eq!(parse_utc_offset("+0700\n"), Some(7 * 3_600));
        assert_eq!(parse_utc_offset("-0530"), Some(-(5 * 3_600 + 30 * 60)));
        assert_eq!(parse_utc_offset("+05:45"), Some(5 * 3_600 + 45 * 60));
        assert_eq!(parse_utc_offset("+00"), Some(0));
        assert_eq!(parse_utc_offset("+1400"), Some(14 * 3_600));
        assert_eq!(parse_utc_offset("+1500"), None);
        assert_eq!(parse_utc_offset("+0775"), None);
        assert_eq!(parse_utc_offset("0700"), None);
        assert_eq!(parse_utc_offset("Wed"), None);
        assert_eq!(parse_utc_offset(""), None);
    }

    #[test]
    fn local_time_shifts_the_clock_and_can_change_the_date() {
        // 2026-11-25 23:30 UTC.
        let utc: i64 = 1_795_649_400;
        let (time, date) = format_local(utc);
        assert_eq!(time, "23:30");
        assert_eq!(date, "Wed, Nov 25, 2026");
        // UTC+7 is already past midnight, on the next day.
        let (time, date) = format_local(utc + 7 * 3_600);
        assert_eq!(time, "06:30");
        assert_eq!(date, "Thu, Nov 26, 2026");
        // UTC-8 is still earlier the same day.
        let (time, date) = format_local(utc - 8 * 3_600);
        assert_eq!(time, "15:30");
        assert_eq!(date, "Wed, Nov 25, 2026");
        // Before the epoch (negative local seconds) does not panic.
        assert_eq!(format_local(-60).0, "23:59");
    }

    #[test]
    fn bar_clock_shows_the_day_before_the_time() {
        // 2026-11-25 23:30 UTC, shifted to local time by the caller.
        let utc: i64 = 1_795_649_400;
        assert_eq!(format_local_bar_clock(utc, false), "Wed 25 Nov  23:30");
        assert_eq!(
            format_local_bar_clock(utc, true),
            "Wed 25 Nov  23:30  [CAPS]"
        );
        // UTC+7 is already past midnight, on the next day.
        assert_eq!(
            format_local_bar_clock(utc + 7 * 3_600, false),
            "Thu 26 Nov  06:30"
        );
        // The bar text still parses into (tail, caps) for the bar layout.
        let bar_text = format_local_bar_clock(utc, true);
        let (tail, caps) = clock_text_parts(&bar_text).expect("bar clock text parts");
        assert!(caps);
        assert_eq!(tail, "Wed 25 Nov  23:30");
    }

    #[test]
    fn clock_parts_and_date_are_non_empty() {
        let sample = clock_text(true);
        let (tail, caps) = clock_text_parts(&sample).expect("expected clock text parts");
        assert!(caps);
        assert!(!tail.is_empty());
        assert!(!date_output("+%Y-%m-%d").is_empty());
    }
}
