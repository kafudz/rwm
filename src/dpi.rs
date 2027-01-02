//! Display DPI detection.
//!
//! The first of these wins: `RWM_DPI`, an `Xft.dpi` already in the X resources,
//! then a value chosen from the primary monitor's resolution and physical size.
//! The result is published as `Xft.dpi` so that applications scale like rwm.

use std::sync::OnceLock;

use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::config::DEFAULT_DPI;

static DETECTED: OnceLock<f32> = OnceLock::new();

/// The DPI rwm draws its own bar, popups and notifications at: 96, so the bar
/// is 32 px high with the same text size on every screen. `RWM_DPI` overrides
/// it. The detected value below is only published for applications.
pub fn ui() -> f32 {
    requested().unwrap_or(DEFAULT_DPI)
}

/// How much larger than normal text is drawn, as picked in the screen popup.
pub fn text_factor() -> f32 {
    static FACTOR: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *FACTOR.get_or_init(|| {
        crate::display::saved_text_scale().map_or(1.0, |percent| percent as f32 / 100.0)
    })
}

/// The size of rwm's own text whose normal size is `base` pixels.
pub fn font_px(base: f32) -> f32 {
    crate::clock::scale_font_px(base, ui()) * text_factor()
}

/// `RWM_DPI`, else the scale picked in the screen popup.
fn requested() -> Option<f32> {
    choose_dpi(
        std::env::var("RWM_DPI").ok().as_deref(),
        crate::display::saved_scale(),
    )
}

fn choose_dpi(env: Option<&str>, scale: Option<u32>) -> Option<f32> {
    env.and_then(parse_dpi)
        .or_else(|| scale.map(|percent| DEFAULT_DPI * percent as f32 / 100.0))
}

/// Detect the DPI, publish it in the X resources and remember it. Any X error
/// leaves the default of 96.
pub fn init() -> f32 {
    *DETECTED.get_or_init(|| detect_and_publish().unwrap_or(DEFAULT_DPI))
}

fn detect_and_publish() -> Option<f32> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    // Only a successful read may be rewritten, or other resources would be lost.
    let resources = read_resources(&conn, root)?;
    // With a text size picked, work from the monitor rather than the resource
    // published last time, which already includes it.
    let text = crate::display::saved_text_scale().map(|percent| percent as f32 / 100.0);
    let requested = requested();
    let base = requested
        .or_else(|| match text {
            Some(_) => None,
            None => xft_dpi(&resources),
        })
        .or_else(|| monitor_dpi(&conn, root))
        .unwrap_or(DEFAULT_DPI);
    let dpi = base * text.unwrap_or(1.0);
    let updated = with_xft_dpi(&resources, dpi, requested.is_some() || text.is_some());
    if updated != resources {
        conn.change_property8(
            PropMode::REPLACE,
            root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            &updated,
        )
        .ok()?
        // Wait for the server: this connection closes right away, and requests
        // still unread at that point can be dropped.
        .check()
        .ok()?;
    }
    tracing::info!(dpi, "display DPI");
    Some(dpi)
}

fn read_resources(conn: &RustConnection, root: Window) -> Option<Vec<u8>> {
    let reply = conn
        .get_property(
            false,
            root,
            AtomEnum::RESOURCE_MANAGER,
            AtomEnum::STRING,
            0,
            1 << 20,
        )
        .ok()?
        .reply()
        .ok()?;
    Some(reply.value)
}

fn parse_dpi(text: &str) -> Option<f32> {
    let dpi: f32 = text.trim().parse().ok()?;
    (48.0..=480.0).contains(&dpi).then_some(dpi)
}

fn is_xft_dpi(line: &[u8]) -> bool {
    line.strip_prefix(b"Xft.dpi")
        .is_some_and(|rest| rest.trim_ascii_start().starts_with(b":"))
}

fn xft_dpi(resources: &[u8]) -> Option<f32> {
    let line = resources.split(|&b| b == b'\n').rfind(|l| is_xft_dpi(l))?;
    let value = line.splitn(2, |&b| b == b':').nth(1)?;
    parse_dpi(std::str::from_utf8(value).ok()?)
}

/// `resources` with an `Xft.dpi` entry. A usable one already there is kept
/// unless `replace` is set; all other bytes are untouched.
fn with_xft_dpi(resources: &[u8], dpi: f32, replace: bool) -> Vec<u8> {
    if !replace && xft_dpi(resources).is_some() {
        return resources.to_vec();
    }
    let mut out: Vec<u8> = resources
        .split_inclusive(|&b| b == b'\n')
        .filter(|line| !is_xft_dpi(line))
        .flatten()
        .copied()
        .collect();
    if out.last().is_some_and(|&b| b != b'\n') {
        out.push(b'\n');
    }
    out.extend_from_slice(format!("Xft.dpi:\t{}\n", dpi.round()).as_bytes());
    out
}

/// Pick a UI DPI from a monitor's resolution and physical size. Desktop UIs
/// look right at a few fixed scales, not at the exact physical density.
fn dpi_for_monitor(pixels: (u32, u32), millimetres: (u32, u32)) -> f32 {
    let (mm_w, mm_h) = millimetres;
    // Missing sizes, and the aspect ratios some screens report instead of one.
    let bogus = mm_w == 0
        || mm_h == 0
        || matches!(
            millimetres,
            (160, 90) | (160, 100) | (1600, 900) | (1600, 1000) | (16, 9) | (16, 10)
        );
    if bogus {
        return DEFAULT_DPI;
    }
    // Diagonals, so that a rotated monitor gives the same answer.
    let diagonal = |a: u32, b: u32| f64::from(a).hypot(f64::from(b));
    let density = diagonal(pixels.0, pixels.1) / diagonal(mm_w, mm_h) * 25.4;
    // Adjusted to the 96 DPI baseline: displays up to ~170 DPI physical —
    // including common 14"/15.6" 1080p laptop panels (~140-160 DPI) — use
    // 96 (1.0x) instead of scaling the whole UI up to 120. Only genuinely
    // dense panels step up to the larger scales.
    match density {
        d if d < 170.0 => 96.0,
        d if d < 220.0 => 120.0,
        d if d < 280.0 => 144.0,
        _ => 192.0,
    }
}

/// The primary monitor's DPI, or that of the first active one.
fn monitor_dpi(conn: &RustConnection, root: Window) -> Option<f32> {
    let primary = conn
        .randr_get_output_primary(root)
        .ok()?
        .reply()
        .ok()?
        .output;
    let resources = conn
        .randr_get_screen_resources_current(root)
        .ok()?
        .reply()
        .ok()?;
    std::iter::once(primary)
        .chain(resources.outputs)
        .filter(|&output| output != x11rb::NONE)
        .find_map(|output| output_dpi(conn, output))
}

fn output_dpi(conn: &RustConnection, output: randr::Output) -> Option<f32> {
    let info = conn
        .randr_get_output_info(output, x11rb::CURRENT_TIME)
        .ok()?
        .reply()
        .ok()?;
    if info.connection != randr::Connection::CONNECTED || info.crtc == x11rb::NONE {
        return None;
    }
    let crtc = conn
        .randr_get_crtc_info(info.crtc, x11rb::CURRENT_TIME)
        .ok()?
        .reply()
        .ok()?;
    Some(dpi_for_monitor(
        (u32::from(crtc.width), u32::from(crtc.height)),
        (info.mm_width, info.mm_height),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_interface_stays_at_96_dpi_unless_asked() {
        assert_eq!(choose_dpi(None, None), None);
        assert_eq!(choose_dpi(Some("not a number"), Some(150)), Some(144.0));
        assert_eq!(choose_dpi(Some("120"), Some(200)), Some(120.0));
    }

    #[test]
    fn common_monitors_get_common_scales() {
        // Adjusted to the 96 baseline: 14"/15.6" 1080p panels (~140-160 DPI
        // physical) stay at 1.0x instead of scaling up to 120 (1.25x).
        assert_eq!(dpi_for_monitor((1920, 1080), (527, 296)), 96.0); // 24" 1080p
        assert_eq!(dpi_for_monitor((2560, 1440), (597, 336)), 96.0); // 27" 1440p
        assert_eq!(dpi_for_monitor((1920, 1080), (309, 174)), 96.0); // 14" 1080p
        assert_eq!(dpi_for_monitor((1080, 1920), (309, 174)), 96.0); // rotated
        assert_eq!(dpi_for_monitor((1920, 1080), (344, 194)), 96.0); // 15.6" 1080p
        assert_eq!(dpi_for_monitor((2560, 1600), (286, 179)), 144.0); // 13" 1600p
        assert_eq!(dpi_for_monitor((3840, 2160), (344, 194)), 192.0); // 15.6" 4K
    }

    #[test]
    fn unknown_sizes_fall_back_to_96() {
        assert_eq!(dpi_for_monitor((1920, 1080), (0, 0)), 96.0);
        assert_eq!(dpi_for_monitor((3840, 2160), (160, 90)), 96.0);
    }

    #[test]
    fn an_existing_setting_is_kept_and_other_resources_survive() {
        let user = b"*color: red\nXft.dpi:\t144\n";
        assert_eq!(xft_dpi(user), Some(144.0));
        assert_eq!(with_xft_dpi(user, 96.0, false), user);
        assert_eq!(
            with_xft_dpi(user, 120.0, true),
            b"*color: red\nXft.dpi:\t120\n"
        );
        assert_eq!(
            with_xft_dpi(b"*color: red", 96.0, false),
            b"*color: red\nXft.dpi:\t96\n"
        );
    }
}
