//! Native screen locker: `rwm --lock`, spawned by the system popup's
//! Lock action (or by hand). The keyboard grab is acquired first with
//! retries, then a fullscreen override-redirect cover is mapped and the
//! pointer grab is acquired; password input is accepted only once both
//! grabs succeed. Verification goes through PAM (dedicated `rwm` service
//! when installed, otherwise `login`). No external locker is involved
//! unless `Config::lock_cmd` names one.
//!
//! Trade-off: during a brief keyboard-grab retry (for example while another
//! popup is releasing its grab) the screen is not yet covered, exactly as
//! before the locker started. Mapping first would hide that window but would
//! expose a mapped window that can still deliver keystrokes to the session;
//! if the grab never succeeds the cover is still mapped fail-closed and grabs
//! are retried.
//!
//! Safety properties, mirroring slock: input goes nowhere else while
//! grabbed, a wrong password costs PAM's failure delay before the next
//! attempt, and draw failures are logged rather than unlocking.

use std::time::Duration;

use anyhow::{anyhow, Result};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask,
    GrabMode, GrabStatus, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::bar::write_pixels;
use crate::clock::{clock_text, date_output};
use crate::config::DEFAULT_CONFIG;
use crate::font::{Canvas, FontSet, TextPlacement};
use crate::menu::{keymap, keysym_to_char};
use crate::present;
use crate::util::{clamp_u16, wait_for_x_input};

const XK_ESCAPE: u32 = 0xff1b;
const XK_RETURN: u32 = 0xff0d;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_BACKSPACE: u32 = 0xff08;

/// Generous cap (passphrases are far shorter than this). Input beyond
/// it is not appended and flashes the field border instead.
const MAX_PASSWORD_CHARS: usize = 1024;
const INVALID_COLOR: u32 = 0x00d0_5050;
const GRAB_ATTEMPTS: u32 = 50;

/// Dedicated PAM service for the locker, used when
/// `/etc/pam.d/rwm` exists (see `pam_verify`).
const PAM_SERVICE_DEDICATED: &str = "rwm";
/// Fallback PAM service when no dedicated service file is installed.
const PAM_SERVICE_FALLBACK: &str = "login";

/// Password being typed, in a `Zeroizing` buffer wiped on clear and on
/// drop. (The copy PAM's conversation handler makes internally is the
/// pam crate's own business; ours never outlives an attempt.)
#[derive(Default)]
struct PasswordBuffer(zeroize::Zeroizing<String>);

impl PasswordBuffer {
    /// Append if under the cap; `false` means the character was rejected.
    fn push(&mut self, c: char) -> bool {
        if self.0.chars().count() < MAX_PASSWORD_CHARS {
            self.0.push(c);
            true
        } else {
            false
        }
    }

    fn pop(&mut self) {
        self.0.pop();
    }

    fn clear(&mut self) {
        use zeroize::Zeroize;
        self.0.zeroize();
        self.0.clear();
    }

    fn len_chars(&self) -> usize {
        self.0.chars().count()
    }

    fn as_str(&self) -> &str {
        &self.0
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Current username via `getpwuid` (correct for NSS/SSSD/LDAP users,
/// unlike `$USER` or a hand-parsed `/etc/passwd`), falling back to
/// `$USER` if the lookup fails. Empty when neither works — the caller
/// refuses to lock then, since a locker that can never verify would
/// strand the user.
fn current_username() -> String {
    if let Some(user) = uzers::get_user_by_uid(uzers::get_current_uid()) {
        if let Some(name) = user.name().to_str() {
            if !name.is_empty() {
                return name.to_owned();
            }
        }
    }
    std::env::var("USER").unwrap_or_default()
}

/// One PAM authentication attempt. `None` means the service could not
/// even be initialised (as opposed to a rejected password).
fn pam_authenticate(service: &str, user: &str, password: &str) -> Option<bool> {
    let mut client = pam::Client::with_password(service).ok()?;
    client.conversation_mut().set_credentials(user, password);
    Some(client.authenticate().is_ok())
}

/// Which PAM service is primary: the dedicated `rwm` service when
/// its service file is installed, otherwise `login` (never the implicit
/// `other` stack, which is deny-by-default on some systems and could be
/// permissive on others — fail closed either way).
fn pam_primary_service(dedicated_exists: bool) -> &'static str {
    if dedicated_exists {
        PAM_SERVICE_DEDICATED
    } else {
        PAM_SERVICE_FALLBACK
    }
}

/// Verify a password through PAM. Exactly one service is tried per
/// attempt: trying a second would double both the failure delay and
/// the `pam_faillock` strike count.
fn pam_verify(user: &str, password: &str) -> bool {
    let dedicated = std::path::Path::new("/etc/pam.d/rwm").exists();
    let primary = pam_primary_service(dedicated);
    match pam_authenticate(primary, user, password) {
        Some(ok) => ok,
        None if dedicated => {
            pam_authenticate(PAM_SERVICE_FALLBACK, user, password).unwrap_or(false)
        }
        None => false,
    }
}

fn expand_home_with(path: &str, home: Option<&str>) -> std::path::PathBuf {
    if let Some(home) = home {
        if let Some(rest) = path.strip_prefix("~/") {
            return std::path::PathBuf::from(home).join(rest);
        }
        if path == "~" {
            return std::path::PathBuf::from(home);
        }
    }
    std::path::PathBuf::from(path)
}

fn expand_home(path: &str) -> std::path::PathBuf {
    expand_home_with(path, std::env::var("HOME").ok().as_deref())
}

/// Decode a PNG into packed `0xRRGGBB` pixels. Palette/grey/16-bit inputs
/// are normalized by the decoder's EXPAND/STRIP_16 transforms.
fn decode_png(bytes: &[u8]) -> Option<(Vec<u32>, u32, u32)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    // Reject absurd dimensions from the header BEFORE allocating the
    // frame buffer sized by them.
    let (w, h) = (reader.info().width, reader.info().height);
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 32_000_000 {
        return None;
    }
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let pixels: Vec<u32> = match info.color_type {
        png::ColorType::Rgba => buf
            .chunks_exact(4)
            .map(|c| (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32)
            .collect(),
        png::ColorType::Rgb => buf
            .chunks_exact(3)
            .map(|c| (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32)
            .collect(),
        png::ColorType::Grayscale => buf.iter().map(|&g| (g as u32) * 0x0001_0101).collect(),
        png::ColorType::GrayscaleAlpha => buf
            .chunks_exact(2)
            .map(|c| (c[0] as u32) * 0x0001_0101)
            .collect(),
        png::ColorType::Indexed => return None,
    };
    if pixels.len() as u64 != u64::from(w) * u64::from(h) {
        return None;
    }
    Some((pixels, w, h))
}

/// Cover-fit nearest-neighbour scale to `dw`×`dh`, cropping the overflow.
fn scale_cover(src: &[u32], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u32> {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return Vec::new();
    }
    let (scaled_w, scaled_h) = if u64::from(dw) * u64::from(sh) >= u64::from(dh) * u64::from(sw) {
        (
            u64::from(dw),
            ((u64::from(sh) * u64::from(dw)).div_ceil(u64::from(sw))).max(1),
        )
    } else {
        (
            ((u64::from(sw) * u64::from(dh)).div_ceil(u64::from(sh))).max(1),
            u64::from(dh),
        )
    };
    let crop_x = (scaled_w - u64::from(dw)) / 2;
    let crop_y = (scaled_h - u64::from(dh)) / 2;
    let mut out = Vec::with_capacity(dw as usize * dh as usize);
    for y in 0..u64::from(dh) {
        let sy = (((y + crop_y) * u64::from(sh)) / scaled_h).min(u64::from(sh - 1));
        for x in 0..u64::from(dw) {
            let sx = (((x + crop_x) * u64::from(sw)) / scaled_w).min(u64::from(sw - 1));
            out.push(src[sy as usize * sw as usize + sx as usize]);
        }
    }
    out
}

fn dim_pixel(pixel: u32, keep_percent: u32) -> u32 {
    let keep = keep_percent.min(100);
    let channel = |c: u32| (c * keep / 100) & 0xff;
    (channel((pixel >> 16) & 0xff) << 16)
        | (channel((pixel >> 8) & 0xff) << 8)
        | channel(pixel & 0xff)
}

fn dim_region(
    pixels: &mut [u32],
    width: u32,
    height: u32,
    area: crate::util::Rect,
    keep_percent: u32,
) {
    let crate::util::Rect { x, y, w, h } = area;
    let x0 = x.max(0) as u32;
    let y0 = y.max(0) as u32;
    let x1 = (x.saturating_add(w as i32).max(0) as u32).min(width);
    let y1 = (y.saturating_add(h as i32).max(0) as u32).min(height);
    for row in y0..y1 {
        let start = row as usize * width as usize + x0 as usize;
        let end = row as usize * width as usize + x1 as usize;
        for px in &mut pixels[start..end] {
            *px = dim_pixel(*px, keep_percent);
        }
    }
}

/// Load the configured lock wallpaper: decode, cover-scale to the screen,
/// and dim it so the UI text stays readable. `None` (empty path, missing
/// or undecodable file) falls back to the plain background colour.
fn load_wallpaper(path: &str, dw: u32, dh: u32) -> Option<Vec<u32>> {
    if path.is_empty() {
        return None;
    }
    let bytes = std::fs::read(expand_home(path)).ok()?;
    if bytes.len() > 64 * 1024 * 1024 {
        return None;
    }
    let (src, sw, sh) = decode_png(&bytes)?;
    let scaled = scale_cover(&src, sw, sh, dw, dh);
    if scaled.len() as u64 != u64::from(dw) * u64::from(dh) {
        return None;
    }
    Some(scaled.into_iter().map(|p| dim_pixel(p, 65)).collect())
}

fn date_line() -> String {
    date_output("%A, %B %e")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Put the lock window back on top (another override-redirect client
/// mapping above it must not bury the password prompt).
fn raise_lock_window(conn: &RustConnection, window: Window) {
    conn.configure_window(
        window,
        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    )
    .ok();
}

/// Try to acquire just the keyboard grab. Done before mapping so no
/// keystroke can reach the app underneath while grabs are pending.
fn try_grab_keyboard(conn: &RustConnection, root: Window) -> bool {
    conn.grab_keyboard(
        false,
        root,
        x11rb::CURRENT_TIME,
        GrabMode::ASYNC,
        GrabMode::ASYNC,
    )
    .ok()
    .and_then(|c| c.reply().ok())
    .is_some_and(|r| r.status == GrabStatus::SUCCESS)
}

/// Try to acquire the pointer grab (assumes the keyboard grab is held;
/// on failure the keyboard grab is kept — releasing it would reopen the
/// keystroke-leak window this ordering exists to close).
fn try_grab_pointer(conn: &RustConnection, root: Window) -> bool {
    conn.grab_pointer(
        false,
        root,
        EventMask::BUTTON_PRESS | EventMask::BUTTON_MOTION,
        GrabMode::ASYNC,
        GrabMode::ASYNC,
        root,
        x11rb::NONE,
        x11rb::CURRENT_TIME,
    )
    .ok()
    .and_then(|c| c.reply().ok())
    .is_some_and(|r| r.status == GrabStatus::SUCCESS)
}

pub fn run() -> Result<()> {
    // Best-effort OOM protection (slock does the same where it can):
    // lowering oom_score_adj below 0 needs CAP_SYS_RESOURCE, so for an
    // unprivileged locker this write normally fails with EPERM and is a
    // no-op. Real protection would need a privileged helper or a systemd
    // unit setting OOMScoreAdjust); noted here rather than claimed.
    let _ = std::fs::write("/proc/self/oom_score_adj", "-1000");

    let user = current_username();
    if user.is_empty() {
        return Err(anyhow!(
            "cannot determine username for PAM verification; refusing to lock"
        ));
    }

    let (conn, screen_num) = RustConnection::connect(None)?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .cloned()
        .ok_or_else(|| anyhow!("X screen {screen_num} missing from connection setup"))?;
    let root = screen.root;
    let width = u32::from(screen.width_in_pixels);
    let height = u32::from(screen.height_in_pixels);
    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;

    // Fonts are best-effort: if none load (e.g. no fonts installed), the
    // locker still covers the screen with the solid background instead
    // of exiting unlocked.
    let font = FontSet::load_sized(DEFAULT_CONFIG.font, Some(16.0)).ok();
    let big_font = FontSet::load_sized(DEFAULT_CONFIG.font, Some(54.0))
        .ok()
        .or_else(|| FontSet::load_sized(DEFAULT_CONFIG.font, Some(16.0)).ok());
    let gc = conn.generate_id()?;
    conn.create_gc(gc, root, &x11rb::protocol::xproto::CreateGCAux::new())?;
    let window = conn.generate_id()?;
    conn.create_window(
        screen.root_depth,
        window,
        root,
        0,
        0,
        clamp_u16(width as i64),
        clamp_u16(height as i64),
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new()
            .background_pixel(bg)
            .override_redirect(1)
            .event_mask(EventMask::KEY_PRESS | EventMask::EXPOSURE | EventMask::STRUCTURE_NOTIFY),
    )?;
    // Watch for other clients mapping above us so the lock window can be
    // re-raised (STRUCTURE_NOTIFY on the lock window itself is what makes
    // the UnmapNotify defense below observable at all).
    conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
    )?;

    // Grab order (deliberate): keyboard FIRST, before mapping, so no
    // keystroke can reach the app underneath while grabs are pending —
    // the pre-grab window then has nothing visible to leak to, and once
    // the keyboard grab lands it is HELD across all later retries
    // (never released). The cover is mapped immediately after, and the
    // pointer grab follows behind it. Until both grabs succeed, no
    // password input is accepted (KeyPress is gated on `grabbed`).
    //
    // Trade-off: during the brief keyboard-grab retry (another client,
    // e.g. the system popup, may still be releasing its grab) nothing
    // covers the screen yet — the same exposure as before the locker
    // started, with no mapped-but-leaking state. If the keyboard grab
    // never succeeds, the window is still mapped (fail closed, screen
    // covered) and grabs keep retrying on idle wake-ups below.
    let mut keyboard_grabbed = false;
    for _ in 0..GRAB_ATTEMPTS {
        if try_grab_keyboard(&conn, root) {
            keyboard_grabbed = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    conn.map_window(window)?;
    conn.flush()?;
    let mut grabbed = keyboard_grabbed && try_grab_pointer(&conn, root);
    if !grabbed {
        // Fail closed: keep the covering window mapped and keep retrying
        // in the background instead of exiting to an unlocked desktop.
        // A fresh attempt is made on every idle wake-up below.
        tracing::error!("locker could not grab keyboard/pointer; staying mapped and retrying");
    }

    // Decode/scale the wallpaper behind the already-mapped lock window.
    let wallpaper = load_wallpaper(DEFAULT_CONFIG.lock_wallpaper, width, height);

    // Keymap and image allocation are best-effort too: on failure the
    // solid cover stays up and typing is inert (no map, no chars) rather
    // than exiting unlocked. The keymap is retried on MappingNotify.
    let mut map = keymap(&conn).ok();
    let mut password = PasswordBuffer::default();
    let mut failed = false;
    let mut flash_border = false;
    let mut shown_clock = clock_text(false);
    let mut shown_date = date_line();
    // Cap the software framebuffer by pixel count: absurd roots (tiled
    // virtual desktops spanning tens of megapixels) keep the solid
    // window background instead of allocating gigabytes.
    const MAX_FRAME_PIXELS: u64 = 64_000_000;
    let frame_ok = u64::from(width) * u64::from(height) <= MAX_FRAME_PIXELS;
    let mut image = if frame_ok {
        x11rb::image::Image::allocate_native(
            clamp_u16(width as i64),
            clamp_u16(height as i64),
            screen.root_depth,
            conn.setup(),
        )
        .ok()
    } else {
        None
    };
    let mut pixels = if frame_ok {
        vec![bg; width as usize * height as usize]
    } else {
        Vec::new()
    };
    let draw = |conn: &RustConnection,
                image: &mut Option<x11rb::image::Image>,
                pixels: &mut Vec<u32>,
                password: &PasswordBuffer,
                failed: bool,
                grabbed: bool,
                flash_border: bool,
                clock: &str,
                date: &str| {
        match &wallpaper {
            Some(wallpaper) => pixels.copy_from_slice(wallpaper),
            None => pixels.fill(bg),
        }
        let center_x = (width as i32) / 2;
        let center_y = (height as i32) / 2;
        let box_w = 360.min(width.saturating_sub(32)).max(1) as i32;
        let box_h = 44;
        let box_x = center_x - box_w / 2;
        let box_y = center_y - box_h / 2;
        // Soft dark panel behind the whole centre stack so the text stays
        // readable over any wallpaper.
        let panel_w = box_w + 72;
        let panel_x = center_x - panel_w / 2;
        let panel_y = (center_y - 215).max(0);
        let panel_h = 345.min(height as i32);
        dim_region(
            pixels,
            width,
            height,
            crate::util::Rect::new(panel_x, panel_y, panel_w as u32, panel_h as u32),
            30,
        );
        let draw_centered =
            |pixels: &mut Vec<u32>, font: &Option<FontSet>, y: i32, text: &str, fg: u32| {
                let Some(font) = font else { return };
                let tw = font.text_width(text);
                let x = (center_x - tw as i32 / 2).max(0);
                font.draw_text_at(
                    Canvas::new(pixels, width, height),
                    TextPlacement {
                        x,
                        y,
                        width: tw + 2,
                        lpad: 0,
                    },
                    text,
                    fg,
                );
            };
        draw_centered(pixels, &font, center_y - 185, "LOCKED", colors.norm_border);
        draw_centered(pixels, &big_font, center_y - 150, clock, colors.sel_fg);
        draw_centered(pixels, &font, center_y - 82, date, colors.norm_fg);
        // Long square password field: accent border (red while a grab is
        // still pending or input was rejected at the length cap), dark inset.
        let border_color = if flash_border || !grabbed {
            INVALID_COLOR
        } else {
            colors.sel_border
        };
        FontSet::fill_rect(
            Canvas::new(pixels, width, height),
            box_x,
            box_y,
            box_w as u32,
            box_h as u32,
            border_color,
        );
        FontSet::fill_rect(
            Canvas::new(pixels, width, height),
            box_x + 2,
            box_y + 2,
            (box_w - 4).max(0) as u32,
            (box_h - 4) as u32,
            dim_pixel(bg, 45),
        );
        if let Some(font) = &font {
            let text_y = box_y + (box_h - font.height as i32) / 2;
            if password.is_empty() {
                font.draw_text_at(
                    Canvas::new(pixels, width, height),
                    TextPlacement {
                        x: box_x + 14,
                        y: text_y,
                        width: (box_w - 28).max(0) as u32,
                        lpad: 0,
                    },
                    "Password",
                    colors.norm_border,
                );
            } else {
                let dots = "•".repeat(password.len_chars());
                let dots_w = font.text_width(&dots);
                font.draw_text_at(
                    Canvas::new(pixels, width, height),
                    TextPlacement {
                        x: box_x + 14,
                        y: text_y,
                        width: dots_w + 2,
                        lpad: 0,
                    },
                    &dots,
                    colors.norm_fg,
                );
                // Caret just after the last dot.
                FontSet::fill_rect(
                    Canvas::new(pixels, width, height),
                    box_x + 14 + dots_w as i32 + 4,
                    text_y + 2,
                    2,
                    (font.height - 4).max(1),
                    colors.sel_fg,
                );
            }
        }
        if !grabbed {
            draw_centered(
                pixels,
                &font,
                box_y + box_h + 12,
                "Securing input…",
                INVALID_COLOR,
            );
        } else if failed {
            draw_centered(
                pixels,
                &font,
                box_y + box_h + 12,
                "Invalid password",
                INVALID_COLOR,
            );
        } else if flash_border {
            draw_centered(
                pixels,
                &font,
                box_y + box_h + 12,
                "Maximum length reached",
                INVALID_COLOR,
            );
        } else {
            draw_centered(
                pixels,
                &font,
                box_y + box_h + 12,
                "Enter to unlock · Esc to clear",
                colors.norm_border,
            );
        }
        // Without an image buffer the window's bg pixel (solid colour)
        // is the fallback cover; a failed draw likewise never unlocks.
        if let Some(image) = image.as_mut() {
            write_pixels(image, pixels.as_slice());
            if let Err(error) = present::put_image(conn, window, gc, screen.root_depth, image) {
                tracing::warn!("locker draw failed (continuing): {error:#}");
            }
        }
    };
    draw(
        &conn,
        &mut image,
        &mut pixels,
        &password,
        failed,
        grabbed,
        flash_border,
        &shown_clock,
        &shown_date,
    );

    let mut unlocked = false;
    loop {
        let event = match conn.poll_for_event() {
            Ok(Some(event)) => event,
            Ok(None) => {
                // Idle wake-up once a second: retry pending grabs, clear
                // any rejected-input flash, and repaint when the minute
                // flips so the clock stays live without busy polling.
                if !grabbed {
                    // Re-acquiring the keyboard grab is idempotent for
                    // the current owner, and a held grab is never
                    // released here — retrying can only add the missing
                    // pointer grab.
                    if try_grab_keyboard(&conn, root) && try_grab_pointer(&conn, root) {
                        grabbed = true;
                    }
                }
                wait_for_x_input(&conn, Duration::from_secs(1)).ok();
                let cleared_flash = flash_border;
                flash_border = false;
                let now = clock_text(false);
                if now != shown_clock || cleared_flash || !grabbed {
                    shown_clock = now;
                    shown_date = date_line();
                    draw(
                        &conn,
                        &mut image,
                        &mut pixels,
                        &password,
                        failed,
                        grabbed,
                        flash_border,
                        &shown_clock,
                        &shown_date,
                    );
                    raise_lock_window(&conn, window);
                }
                continue;
            }
            Err(error) => {
                // Connection-level failure: the X session is gone, so
                // exiting cannot unlock anything still alive. Never spin.
                return Err(error.into());
            }
        };
        let handled = crate::util::catch_panic(|| {
            match &event {
                Event::MapNotify(e) if e.window != window => raise_lock_window(&conn, window),
                Event::CreateNotify(e) if e.window != window => raise_lock_window(&conn, window),
                _ => {}
            }
            match event {
                Event::KeyPress(e) if grabbed => {
                    let Some(map) = map.as_ref() else { return };
                    let sym = map.lookup(e.detail, 0).unwrap_or(0);
                    match sym {
                        XK_ESCAPE => {
                            password.clear();
                            failed = false;
                            flash_border = false;
                        }
                        XK_BACKSPACE => {
                            password.pop();
                            flash_border = false;
                        }
                        XK_RETURN | XK_KP_ENTER => {
                            if pam_verify(&user, password.as_str()) {
                                unlocked = true;
                            } else {
                                failed = true;
                            }
                            password.clear();
                            flash_border = false;
                        }
                        _ => {
                            // Character entry must honour Shift/Caps Lock
                            // (uppercase letters, shifted symbols); control
                            // keys above match at level 0.
                            let sym = map
                                .lookup_for_event(e.detail, u16::from(e.state))
                                .unwrap_or(0);
                            if let Some(c) = keysym_to_char(sym) {
                                flash_border = !password.push(c);
                                if !flash_border {
                                    failed = false;
                                }
                            }
                        }
                    }
                    draw(
                        &conn,
                        &mut image,
                        &mut pixels,
                        &password,
                        failed,
                        grabbed,
                        flash_border,
                        &shown_clock,
                        &shown_date,
                    );
                }
                Event::Expose(_) => {
                    draw(
                        &conn,
                        &mut image,
                        &mut pixels,
                        &password,
                        failed,
                        grabbed,
                        flash_border,
                        &shown_clock,
                        &shown_date,
                    );
                }
                Event::MappingNotify(_) => {
                    if let Ok(new_map) = keymap(&conn) {
                        map = Some(new_map);
                    }
                }
                Event::UnmapNotify(e) if e.window == window => {
                    // Nothing may unmap the lock window from under us; if it
                    // happens anyway, put it back before touching anything else.
                    conn.map_window(window).ok();
                    draw(
                        &conn,
                        &mut image,
                        &mut pixels,
                        &password,
                        failed,
                        grabbed,
                        flash_border,
                        &shown_clock,
                        &shown_date,
                    );
                }
                _ => {}
            }
        });
        if let Err(payload) = handled {
            // A panic in one event must not unlock the session: log it
            // and stay locked (the grabs are still held by this process).
            tracing::error!(panic = %crate::util::panic_message(&*payload), "caught panic in locker event handling; continuing locked");
        }
        if unlocked {
            break;
        }
    }

    conn.ungrab_keyboard(x11rb::CURRENT_TIME).ok();
    conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
    conn.destroy_window(window).ok();
    conn.flush().ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_home_uses_the_given_home() {
        assert_eq!(
            expand_home_with("~/pics/a.png", Some("/home/tester")),
            std::path::PathBuf::from("/home/tester/pics/a.png")
        );
        assert_eq!(
            expand_home_with("~", Some("/home/tester")),
            std::path::PathBuf::from("/home/tester")
        );
        assert_eq!(
            expand_home_with("/abs/a.png", Some("/home/tester")),
            std::path::PathBuf::from("/abs/a.png")
        );
        assert_eq!(
            expand_home_with("~/a.png", None),
            std::path::PathBuf::from("~/a.png")
        );
    }

    #[test]
    fn scale_cover_upscales_and_crops() {
        // 2x2 -> 4x4: each source pixel becomes a 2x2 block.
        let src = [1, 2, 3, 4];
        assert_eq!(
            scale_cover(&src, 2, 2, 4, 4),
            vec![1, 1, 2, 2, 1, 1, 2, 2, 3, 3, 4, 4, 3, 3, 4, 4]
        );
        // 4x1 -> 2x2 cover: scaled to 8x2, centre crop takes middle pixels.
        let src = [10, 20, 30, 40];
        assert_eq!(scale_cover(&src, 4, 1, 2, 2), vec![20, 30, 20, 30]);
        assert!(scale_cover(&src, 0, 1, 2, 2).is_empty());
    }

    #[test]
    fn dim_pixel_scales_each_channel() {
        assert_eq!(dim_pixel(0x00ff_ffff, 100), 0x00ff_ffff);
        assert_eq!(dim_pixel(0x00ff_ffff, 50), 0x007f_7f7f);
        assert_eq!(dim_pixel(0x0010_2030, 0), 0);
    }

    #[test]
    fn png_roundtrip_decodes_to_rgb_pixels() {
        let mut encoded: Vec<u8> = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, 2, 1);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer
                .write_image_data(&[255, 0, 0, 0, 255, 0])
                .expect("png data");
        }
        let (pixels, w, h) = decode_png(&encoded).expect("decode");
        assert_eq!((w, h), (2, 1));
        assert_eq!(pixels, vec![0x00ff_0000, 0x0000_ff00]);
        assert!(decode_png(b"not a png").is_none());
    }

    #[test]
    fn password_buffer_edits_by_char_and_caps_length() {
        let mut pw = PasswordBuffer::default();
        assert!(pw.is_empty());
        assert!(pw.push('a'));
        assert!(pw.push('é'));
        assert_eq!(pw.len_chars(), 2);
        pw.pop();
        assert_eq!(pw.as_str(), "a");
        let mut rejected = false;
        for _ in 0..(MAX_PASSWORD_CHARS + 10) {
            rejected = !pw.push('x') || rejected;
        }
        assert!(rejected, "input past the cap must be reported rejected");
        assert_eq!(pw.len_chars(), MAX_PASSWORD_CHARS);
        pw.clear();
        assert!(pw.is_empty());
    }

    #[test]
    fn username_resolution_finds_someone() {
        assert!(!current_username().is_empty());
    }

    #[test]
    fn pam_service_prefers_dedicated_when_installed() {
        assert_eq!(pam_primary_service(true), PAM_SERVICE_DEDICATED);
        assert_eq!(pam_primary_service(false), PAM_SERVICE_FALLBACK);
    }

    #[test]
    fn pam_accepts_correct_password_when_provided() {
        // The successful-unlock path, opt-in like the rejection test:
        // set RWM_LOCKER_SELFTEST_USER/PASSWORD for a throwaway
        // account with a known password (CI creates one; see
        // .github/workflows/ci.yml). Skipped silently without them.
        let (Ok(user), Ok(password)) = (
            std::env::var("RWM_LOCKER_SELFTEST_USER"),
            std::env::var("RWM_LOCKER_SELFTEST_PASSWORD"),
        ) else {
            return;
        };
        assert!(pam_verify(&user, &password), "correct password must verify");
    }

    #[test]
    fn pam_rejects_a_wrong_password() {
        // Exercises the real PAM path end to end: an incorrect password
        // must never verify. (A correct-password attempt cannot be tested
        // without knowing one; the failure path also covers the delay.)
        //
        // Opt-in only: every failed attempt counts toward the account's
        // pam_faillock tally on the machine running the test, so running
        // this unguarded on a developer machine can lock the developer
        // out (deny zone is typically 3 strikes). Set
        // RWM_RUN_PAM_SELFTEST=1 to run it deliberately.
        if std::env::var_os("RWM_RUN_PAM_SELFTEST").is_none() {
            return;
        }
        let user = current_username();
        if user.is_empty() {
            return;
        }
        assert!(!pam_verify(&user, "rwm-locker-selftest-wrong-password"));
    }
}
