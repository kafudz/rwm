//! Compositor supervision as whole sequences on a real X server: start-up
//! failure, run-time failure, retries and resume. Ignored by default; run like
//! the compositor's `x_tests`.

use super::*;
use x11rb::protocol::xproto::{CreateWindowAux, WindowClass};
use x11rb::rust_connection::RustConnection;

fn wm() -> Wm {
    let mut wm = Wm::new(&crate::config::DEFAULT_CONFIG).expect("window manager");
    wm.stop_compositor();
    wm.compositor_retry = None;
    wm.compositor_attempts = 0;
    wm.compositor_backoff = COMPOSITOR_RETRY_MIN;
    sync(&wm);
    wm
}

/// Wait until the server has seen everything this window manager sent, so that
/// a buffered selection release cannot land after another client's claim.
fn sync(wm: &Wm) {
    wm.conn.get_input_focus().unwrap().reply().unwrap();
}

/// Another client owning the compositing selection, so that start-up fails.
/// Dropping the connection releases it.
fn other_compositor() -> RustConnection {
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let window = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new(),
    )
    .unwrap();
    let name = format!("_NET_WM_CM_S{screen}");
    let atom = conn
        .intern_atom(false, name.as_bytes())
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    conn.set_selection_owner(window, atom, x11rb::CURRENT_TIME)
        .unwrap();
    conn.get_input_focus().unwrap().reply().unwrap();
    conn
}

/// Make the scheduled retry due now and run supervision, as the loop would.
fn retry(wm: &mut Wm) {
    assert!(wm.compositor_retry.is_some(), "no retry scheduled");
    wm.compositor_retry = Some(Instant::now());
    wm.supervise_compositor();
}

/// Release the selection and wait for the server to notice.
fn release(wm: &Wm, other: RustConnection) {
    drop(other);
    std::thread::sleep(Duration::from_millis(200));
    wm.conn.get_input_focus().unwrap().reply().unwrap();
}

#[test]
#[ignore = "needs an X server"]
fn startup_failure_retries_with_backoff_then_recovers() {
    let mut wm = wm();
    let other = other_compositor();
    wm.start_compositor();
    assert!(wm.compositor.is_none());
    assert_eq!(wm.compositor_backoff, COMPOSITOR_RETRY_MIN * 2);
    wm.supervise_compositor();
    assert_eq!(wm.compositor_attempts, 1, "retried before it was due");
    retry(&mut wm);
    assert!(wm.compositor.is_none());
    assert_eq!(wm.compositor_backoff, COMPOSITOR_RETRY_MIN * 4);
    // It never gives up, however long the failure lasts.
    for _ in 0..u32::from(COMPOSITOR_MAX_ATTEMPTS) * 2 {
        retry(&mut wm);
    }
    assert!(wm.compositor_retry.is_some());
    assert_eq!(wm.compositor_backoff, COMPOSITOR_RETRY_MAX);
    release(&wm, other);
    retry(&mut wm);
    assert!(wm.compositor.is_some(), "did not recover");
    wm.stop_compositor();
}

#[test]
#[ignore = "needs an X server"]
fn runtime_failure_is_torn_down_and_rebuilt() {
    let mut wm = wm();
    wm.start_compositor();
    wm.compositor
        .as_mut()
        .expect("compositor")
        .fail(&wm.conn, "test");
    wm.supervise_compositor();
    assert!(wm.compositor.is_none());
    retry(&mut wm);
    assert!(wm.compositor.is_some());
    wm.stop_compositor();
}

#[test]
#[ignore = "needs an X server"]
fn resume_rebuilds_and_retries_when_the_rebuild_fails() {
    let mut wm = wm();
    wm.start_compositor();
    wm.recover_after_resume().expect("clean resume");
    assert!(wm.compositor.is_some());

    wm.stop_compositor();
    sync(&wm);
    let other = other_compositor();
    assert!(wm.recover_after_resume().is_err());
    assert!(wm.compositor.is_none());
    release(&wm, other);
    retry(&mut wm);
    assert!(wm.compositor.is_some(), "did not recover after resume");
    wm.stop_compositor();
}

/// xterm closes on any `WM_PROTOCOLS` message it did not ask for, so focusing
/// must send `WM_TAKE_FOCUS` only to clients that list it.
#[test]
#[ignore = "needs an X server"]
fn take_focus_is_sent_only_to_clients_that_ask_for_it() {
    use x11rb::protocol::xproto::{AtomEnum, PropMode};
    use x11rb::protocol::Event;

    let mut wm = wm();
    // Kept open, so the second client cannot reuse the first one's window id.
    let mut clients = Vec::new();
    for asks in [false, true] {
        let (conn, screen) = x11rb::connect(None).unwrap();
        let root = conn.setup().roots[screen].root;
        let window = conn.generate_id().unwrap();
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            100,
            100,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .unwrap();
        let mut protocols = wm.atoms.wm_delete_window.to_ne_bytes().to_vec();
        if asks {
            protocols.extend(wm.atoms.wm_take_focus.to_ne_bytes());
        }
        conn.change_property(
            PropMode::REPLACE,
            window,
            wm.atoms.wm_protocols,
            AtomEnum::ATOM,
            32,
            protocols.len() as u32 / 4,
            &protocols,
        )
        .unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();

        wm.manage(window).expect("manage");
        sync(&wm);
        conn.get_input_focus().unwrap().reply().unwrap();

        let mut messages = 0;
        while let Some(event) = conn.poll_for_event().unwrap() {
            if let Event::ClientMessage(message) = event {
                if message.type_ == wm.atoms.wm_protocols {
                    assert_eq!(message.data.as_data32()[0], wm.atoms.wm_take_focus);
                    messages += 1;
                }
            }
        }
        assert_eq!(messages > 0, asks, "WM_TAKE_FOCUS, client asks: {asks}");
        clients.push(conn);
    }
}

#[test]
#[ignore = "needs an X server"]
fn bar_hover_spans_match_tag_slots() {
    let wm = wm();
    let mon = wm.focused_monitor;
    let occupied = wm.occupied_tags(mon);
    let mut cursor = wm.bar.menu_button_width(wm.config) as i32;
    let mut checked = 0;
    for (i, label) in wm.config.tags.iter().enumerate() {
        if !wm.tag_is_drawn(mon, 1u32 << i, occupied) {
            continue;
        }
        let width = wm.bar.tag_width(label);
        for x in [cursor, cursor + width as i32 - 1] {
            assert_eq!(wm.hover_span(mon, x), Some((cursor, width)));
        }
        assert_ne!(
            wm.hover_span(mon, cursor + width as i32),
            Some((cursor, width)),
            "hover leaked past tag {i}"
        );
        cursor += width as i32;
        checked += 1;
    }
    assert!(checked > 0);
}

#[test]
#[ignore = "needs an X server"]
fn long_status_text_never_covers_the_fixed_controls() {
    let mut wm = wm();
    let mon = wm.focused_monitor;
    wm.clock_text = "Fri 01 Jan 10:00".into();
    wm.network_text = crate::network::ICON_POWER.into();
    for (bar_width, text) in [(1920, 40), (1024, 40), (800, 400), (640, 400)] {
        wm.monitors[mon].bar_width = bar_width;
        wm.monitors[mon].status_text = "load 12.33 ".repeat(text / 10);
        let clock = wm.center_module_layout_for_monitor(mon).expect("clock");
        let status_x = wm.status_x(mon).expect("status");
        let end = status_x + wm.external_status_width(mon) as i32;
        assert!(end <= clock.clock_span.0, "{bar_width}: text covers clock");
        assert!(
            status_x >= wm.prefix_width(mon),
            "{bar_width}: text covers tags"
        );
    }
}

/// A real asynchronous error for a Present request on the window manager's
/// own connection, as its event loop would receive it.
fn present_error(wm: &Wm, window: u32, update: u32) -> x11rb::x11_utils::X11Error {
    let root = wm.conn.setup().roots[0].root;
    let depth = wm.conn.setup().roots[0].root_depth;
    let pixmap = wm.conn.generate_id().unwrap();
    wm.conn.create_pixmap(depth, pixmap, root, 1, 1).unwrap();
    drain(wm);
    // Sending succeeds: the rejection only arrives later.
    crate::present::present_pixmap_region(&wm.conn, window, pixmap, 1, update, 0, 0).unwrap();
    wm.conn.free_pixmap(pixmap).unwrap();
    next_error(wm)
}

/// Discard whatever is already queued, so that the next error is the one the
/// following request causes.
fn drain(wm: &Wm) {
    sync(wm);
    while wm.conn.poll_for_event().unwrap().is_some() {}
}

fn next_error(wm: &Wm) -> x11rb::x11_utils::X11Error {
    sync(wm);
    loop {
        match wm.conn.poll_for_event().unwrap() {
            Some(x11rb::protocol::Event::Error(error)) => return error,
            Some(_) => {}
            None => panic!("the error was lost"),
        }
    }
}

const MARKER: u32 = 0x00ff_00ff;

/// Paint over the bar, so that a later redraw is visible.
fn cover_bar(wm: &Wm) {
    let window = wm.monitors[0].bar_window;
    let gc = wm.conn.generate_id().unwrap();
    wm.conn
        .create_gc(
            gc,
            window,
            &x11rb::protocol::xproto::CreateGCAux::new().foreground(MARKER),
        )
        .unwrap();
    let all = x11rb::protocol::xproto::Rectangle {
        x: 0,
        y: 0,
        width: u16::MAX,
        height: u16::MAX,
    };
    wm.conn.poly_fill_rectangle(window, gc, &[all]).unwrap();
    wm.conn.free_gc(gc).unwrap();
    sync(wm);
}

fn bar_is_covered(wm: &Wm) -> bool {
    let image = wm
        .conn
        .get_image(
            x11rb::protocol::xproto::ImageFormat::Z_PIXMAP,
            wm.monitors[0].bar_window,
            1,
            1,
            1,
            1,
            u32::MAX,
        )
        .unwrap()
        .reply()
        .unwrap();
    let pixel = u32::from_ne_bytes(image.data[..4].try_into().unwrap());
    pixel & 0x00ff_ffff == MARKER
}

#[test]
#[ignore = "needs an X server"]
fn asynchronous_present_error_moves_the_bar_to_put_image_once() {
    crate::present::reset_failure();
    let mut wm = wm();
    let root = wm.conn.setup().roots[0].root;
    wm.draw_all_bars();
    cover_bar(&wm);
    assert!(bar_is_covered(&wm), "the marker is not readable");

    // An update region that does not exist is rejected by Present itself.
    let bogus = wm.conn.generate_id().unwrap();
    let error = present_error(&wm, root, bogus);
    assert_eq!(error.extension_name.as_deref(), Some("Present"));
    crate::event::dispatch(&mut wm, x11rb::protocol::Event::Error(error));
    sync(&wm);
    assert!(crate::present::has_failed());
    assert!(!crate::present::available(&wm.conn));
    assert!(!bar_is_covered(&wm), "the bar was not redrawn");

    // A second rejected frame must not start a redraw storm.
    cover_bar(&wm);
    let error = present_error(&wm, root, bogus);
    crate::event::dispatch(&mut wm, x11rb::protocol::Event::Error(error));
    sync(&wm);
    assert!(bar_is_covered(&wm), "redrawn again for a repeated error");

    // Later redraws, including after the bar window changes size, still
    // reach the screen through PutImage.
    wm.toggle_bar();
    wm.toggle_bar();
    cover_bar(&wm);
    wm.draw_all_bars();
    sync(&wm);
    assert!(!bar_is_covered(&wm), "no drawing after the fallback");
    crate::present::reset_failure();
}

#[test]
#[ignore = "needs an X server"]
fn unrelated_and_lifetime_errors_keep_present_enabled() {
    crate::present::reset_failure();
    let mut wm = wm();
    let missing = wm.conn.generate_id().unwrap();

    // A core request on a window that is gone.
    drain(&wm);
    wm.conn.map_window(missing).unwrap();
    let error = next_error(&wm);
    assert_eq!(error.extension_name, None);
    crate::event::dispatch(&mut wm, x11rb::protocol::Event::Error(error));

    // A Present request whose target was destroyed while it was in flight.
    let error = present_error(&wm, missing, x11rb::NONE);
    assert_eq!(error.extension_name.as_deref(), Some("Present"));
    crate::event::dispatch(&mut wm, x11rb::protocol::Event::Error(error));

    assert!(!crate::present::has_failed());
}
