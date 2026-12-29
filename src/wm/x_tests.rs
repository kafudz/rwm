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
