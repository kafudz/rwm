//! Test helper for `contrib/smoke-test.sh`: a plain managed window named
//! `smokewin` that stays up until killed. Used when no real terminal is
//! available (xterm hangs silently in bare containers; vexterm is not
//! packaged). Not installed by the PKGBUILD; built only for the smoke test.

use std::time::Duration;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, EventMask, WindowClass};
use x11rb::rust_connection::RustConnection;

fn main() {
    let (conn, screen_num) = RustConnection::connect(None).expect("connect to X server");
    let screen = &conn.setup().roots[screen_num];
    let win = conn.generate_id().expect("generate window id");
    conn.create_window(
        screen.root_depth,
        win,
        screen.root,
        0,
        0,
        400,
        300,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new()
            .background_pixel(0x0020_40c0)
            .event_mask(EventMask::EXPOSURE),
    )
    .expect("create window")
    .check()
    .expect("create window checked");
    conn.change_property(
        x11rb::protocol::xproto::PropMode::REPLACE,
        win,
        x11rb::protocol::xproto::AtomEnum::WM_NAME,
        x11rb::protocol::xproto::AtomEnum::STRING,
        8,
        b"smokewin".len() as u32,
        b"smokewin",
    )
    .expect("set WM_NAME")
    .check()
    .expect("WM_NAME checked");
    conn.map_window(win)
        .expect("map window")
        .check()
        .expect("map checked");
    conn.flush().expect("flush");
    eprintln!("SMOKEWIN={win:#x}");
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}
