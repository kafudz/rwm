//! Tear-free frame presentation through the X11 Present extension.
//!
//! Frames used to be uploaded straight into the visible window with
//! `PutImage`. A wide bar is larger than one X request, so the upload is split
//! into several requests and the server may scan out a half-updated frame;
//! that is the tearing (and, together with the lack of backing store, the
//! flicker) seen without a compositor.
//!
//! This module stages each finished frame in an off-screen pixmap and hands it
//! to the Present extension, which copies or flips it at the next vertical
//! blank. Present keeps its own reference to the pixmap until the frame is on
//! screen, so the client can free its reference immediately; every frame gets
//! a fresh pixmap, which also avoids the "pixmap still in use" hazards of a
//! hand-rolled double buffer.
//!
//! Nothing here needs a compositor. Present is provided by the X server itself
//! and works both on a bare Xorg screen and under a compositor such as picom.
//! When the extension is unavailable the caller silently keeps the old
//! `PutImage` path, so minimal X servers still work.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use anyhow::Result;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::image::Image;
use x11rb::protocol::present::ConnectionExt as PresentConnectionExt;
use x11rb::protocol::xproto::{ConnectionExt as XprotoConnectionExt, Gcontext, Pixmap, Window};
use x11rb::rust_connection::RustConnection;

/// Upload `image` to `window`, synchronized to the vertical blank when the
/// server supports Present.
///
/// `depth` must be the depth of `window` (the image was allocated with it).
/// Falls back to `PutImage` if Present is missing or rejects the request.
pub fn put_image(
    conn: &RustConnection,
    window: Window,
    gc: Gcontext,
    depth: u8,
    image: &Image<'_>,
) -> Result<()> {
    // A compositor (ours or picom) reads the window's offscreen pixmap and
    // presents the whole screen itself. Presenting into that same window
    // would bypass the compositor, so use the plain upload path there.
    if compositor_running(conn) || !available(conn) {
        image.put(conn, window, gc, 0, 0)?;
        return Ok(());
    }

    let pixmap = conn.generate_id()?;
    conn.create_pixmap(depth, pixmap, window, image.width(), image.height())?;
    if let Err(err) = image.put(conn, pixmap, gc, 0, 0) {
        let _ = conn.free_pixmap(pixmap);
        return Err(err.into());
    }

    // `valid`/`update` of None mean "the whole pixmap", `target_crtc` None
    // lets the server pick the CRTC, and empty options means "wait for the
    // next vertical blank" rather than the tearing async modes.
    let presented = conn.present_pixmap(window, pixmap, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, &[]);
    // Present holds a reference until the frame is displayed, so dropping the
    // client's reference here is safe and keeps at most one pixmap alive.
    let _ = conn.free_pixmap(pixmap);

    if let Err(err) = presented {
        // Remember the failure: retrying Present on every frame would only
        // spam the log and add a round trip to an already broken path.
        PRESENT_FAILED.store(true, Ordering::Relaxed);
        tracing::warn!("Present unavailable, falling back to PutImage: {err}");
        image.put(conn, window, gc, 0, 0)?;
    }
    Ok(())
}

/// Present an already-rendered pixmap to `window` at the next vertical blank.
///
/// The compositor uses this for its full-screen back buffer. Present keeps its
/// own reference until the frame is displayed, so the caller must not modify
/// `pixmap` again until the matching `PresentIdleNotify` arrives.
pub fn present_pixmap(
    conn: &RustConnection,
    window: Window,
    pixmap: Pixmap,
    serial: u32,
    options: u32,
    target_msc: u64,
) -> Result<()> {
    conn.present_pixmap(
        window,
        pixmap,
        serial,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        options,
        target_msc,
        0,
        0,
        &[],
    )?;
    Ok(())
}

/// Like [`present_pixmap`], but only `update` (an XFixes region, or `NONE` for
/// the whole pixmap) is copied to the window. A partial update can never be a
/// page flip, so callers pass `PresentOption::Copy` with it.
pub fn present_pixmap_region(
    conn: &RustConnection,
    window: Window,
    pixmap: Pixmap,
    serial: u32,
    update: u32,
    options: u32,
    target_msc: u64,
) -> Result<()> {
    conn.present_pixmap(
        window,
        pixmap,
        serial,
        0,
        update,
        0,
        0,
        0,
        0,
        0,
        options,
        target_msc,
        0,
        0,
        &[],
    )?;
    Ok(())
}

/// Mark whether this process owns an active compositor.
///
/// The WM sets this as soon as its compositor is running, so its own drawing
/// skips the per-window Present path and feeds the compositor instead.
pub fn set_compositor_active(active: bool) {
    COMPOSITOR_ACTIVE.store(active, Ordering::Relaxed);
}

/// True when some compositor (ours or another client such as picom) owns the
/// screen's `_NET_WM_CM_S0` selection.
fn compositor_running(conn: &RustConnection) -> bool {
    if COMPOSITOR_ACTIVE.load(Ordering::Relaxed) {
        return true;
    }
    // Popup processes are short-lived and have their own connection, so one
    // selection check per process is enough.
    static RUNNING: OnceLock<bool> = OnceLock::new();
    *RUNNING.get_or_init(|| {
        let atom = conn
            .intern_atom(false, b"_NET_WM_CM_S0")
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.atom);
        atom.is_some_and(|atom| {
            conn.get_selection_owner(atom)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|reply| reply.owner != x11rb::NONE)
        })
    })
}

/// Handle an asynchronous error from a Present request made by
/// [`put_image`], whose cookie is dropped to avoid a round trip per frame.
/// Returns true when Present has just been given up on, so the caller should
/// redraw with `PutImage`.
pub fn note_error(error: &x11rb::x11_utils::X11Error) -> bool {
    use x11rb::protocol::ErrorKind;

    if error.extension_name.as_deref() != Some("Present") {
        return false;
    }
    // A bar window or pixmap destroyed while its request was in flight says
    // nothing about Present itself.
    if matches!(
        error.error_kind,
        ErrorKind::Window | ErrorKind::Drawable | ErrorKind::Pixmap
    ) {
        tracing::debug!(?error, "Present request outlived its target");
        return false;
    }
    if PRESENT_FAILED.swap(true, Ordering::Relaxed) {
        return false;
    }
    tracing::warn!(
        ?error,
        "Present rejected a request, falling back to PutImage"
    );
    true
}

/// Whether Present has been given up on for the rest of this process.
#[cfg(test)]
pub(crate) fn has_failed() -> bool {
    PRESENT_FAILED.load(Ordering::Relaxed)
}

/// The failure flag is process-wide, so a test that sets it must clear it.
#[cfg(test)]
pub(crate) fn reset_failure() {
    PRESENT_FAILED.store(false, Ordering::Relaxed);
}

/// Set once a Present request has been rejected; later frames go straight to
/// `PutImage` instead of retrying a broken extension.
static PRESENT_FAILED: AtomicBool = AtomicBool::new(false);

/// Set while this process's compositor is presenting the screen.
static COMPOSITOR_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether the connected server advertises the Present extension.
///
/// `x11rb` caches the extension query process-wide for the connection, so
/// this is a cheap lookup after the first call.
pub fn available(conn: &RustConnection) -> bool {
    !PRESENT_FAILED.load(Ordering::Relaxed)
        && matches!(
            conn.extension_information(x11rb::protocol::present::X11_EXTENSION_NAME),
            Ok(Some(_))
        )
}

#[cfg(test)]
mod x_tests {
    use super::*;
    use x11rb::protocol::Event;

    #[test]
    #[ignore = "needs an X server"]
    fn a_dropped_present_cookie_still_reports_its_error() {
        let (conn, screen) = x11rb::connect(None).expect("an X server");
        let root = conn.setup().roots[screen].root;
        conn.extension_information(x11rb::protocol::present::X11_EXTENSION_NAME)
            .unwrap()
            .expect("Present");
        // An update region that does not exist: rejected by Present itself.
        let bogus = conn.generate_id().unwrap();
        let pixmap = conn.generate_id().unwrap();
        conn.create_pixmap(conn.setup().roots[screen].root_depth, pixmap, root, 1, 1)
            .unwrap();
        present_pixmap_region(&conn, root, pixmap, 1, bogus, 0, 0).unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        let error = loop {
            match conn.poll_for_event().unwrap() {
                Some(Event::Error(error)) => break error,
                Some(_) => {}
                None => panic!("the error was lost"),
            }
        };
        PRESENT_FAILED.store(false, Ordering::Relaxed);
        assert!(note_error(&error), "{error:?}");
        assert!(!note_error(&error), "reported twice");
        PRESENT_FAILED.store(false, Ordering::Relaxed);
    }
}
