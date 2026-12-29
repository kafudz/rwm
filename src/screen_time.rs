//! How long the monitor has been on in this X session. The window manager adds
//! up the time and publishes it on the root window, where the brightness popup
//! reads it. The property outlives an in-place restart of rwm.

use std::time::{Duration, Instant};

use x11rb::protocol::dpms::{ConnectionExt as DpmsExt, DPMSMode};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, PropMode, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;

pub const PROPERTY: &[u8] = b"_RWM_SCREEN_ON_SECS";

/// Time the screen has been on. `Instant` does not advance while the machine is
/// suspended, so sleep is never counted.
#[derive(Debug)]
pub struct ScreenTime {
    total: Duration,
    last: Instant,
}

impl ScreenTime {
    pub fn starting_at(seconds: u64, now: Instant) -> Self {
        Self {
            total: Duration::from_secs(seconds),
            last: now,
        }
    }

    /// Account for the time since the previous call.
    pub fn advance(&mut self, now: Instant, screen_on: bool) -> u64 {
        if screen_on {
            self.total += now.saturating_duration_since(self.last);
        }
        self.last = now;
        self.total.as_secs()
    }
}

/// False only when DPMS has put the monitor in standby, suspend or off. A
/// server without DPMS counts as on.
pub fn screen_on(conn: &RustConnection) -> bool {
    conn.dpms_info()
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_none_or(|info| !info.state || info.power_level == DPMSMode::ON)
}

pub fn read(conn: &RustConnection, root: Window) -> Option<u64> {
    let atom = conn.intern_atom(false, PROPERTY).ok()?.reply().ok()?.atom;
    let reply = conn
        .get_property(false, root, atom, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    let value = reply.value32()?.next()?;
    Some(u64::from(value))
}

pub fn publish(conn: &RustConnection, root: Window, atom: u32, seconds: u64) {
    let value = u32::try_from(seconds).unwrap_or(u32::MAX);
    let _ = conn.change_property32(PropMode::REPLACE, root, atom, AtomEnum::CARDINAL, &[value]);
}

/// `2 h 05 min`, or `7 min` in the first hour.
pub fn format(seconds: u64) -> String {
    let minutes = seconds / 60;
    if minutes >= 60 {
        format!("{} h {:02} min", minutes / 60, minutes % 60)
    } else {
        format!("{minutes} min")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_time_with_the_screen_on_is_counted() {
        let start = Instant::now();
        let mut time = ScreenTime::starting_at(100, start);
        assert_eq!(time.advance(start + Duration::from_secs(10), true), 110);
        assert_eq!(time.advance(start + Duration::from_secs(70), false), 110);
        assert_eq!(time.advance(start + Duration::from_secs(75), true), 115);
    }

    #[test]
    fn formats_minutes_and_hours() {
        assert_eq!(format(59), "0 min");
        assert_eq!(format(7 * 60), "7 min");
        assert_eq!(format(2 * 3600 + 5 * 60), "2 h 05 min");
    }
}
