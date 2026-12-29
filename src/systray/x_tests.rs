//! Tray adoption regressions against a real X server. Ignored by default;
//! run with the other `x_tests` under Xvfb.

use super::*;
use x11rb::protocol::xproto::{Atom, CreateWindowAux, WindowClass};
use x11rb::wrapper::ConnectionExt as _;

fn create_icon_window(
    conn: &RustConnection,
    root: Window,
    atoms: &Atoms,
    width: u16,
    height: u16,
    override_redirect: u32,
    window_type: Option<Atom>,
) -> Window {
    let window = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        root,
        0,
        0,
        width,
        height,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new()
            .background_pixel(0x0066_6666)
            .override_redirect(override_redirect),
    )
    .unwrap()
    .check()
    .unwrap();
    conn.change_property32(
        x11rb::protocol::xproto::PropMode::REPLACE,
        window,
        atoms.xembed_info,
        atoms.xembed_info,
        &[0, 1],
    )
    .unwrap();
    if let Some(window_type) = window_type {
        conn.change_property32(
            x11rb::protocol::xproto::PropMode::REPLACE,
            window,
            atoms.net_wm_window_type,
            atoms.atom,
            &[window_type],
        )
        .unwrap();
    }
    conn.map_window(window).unwrap();
    window
}

#[test]
#[ignore = "needs an X server"]
fn startup_adoption_ignores_qt_main_windows() {
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let atoms = Atoms::new(&conn).unwrap();
    let config = &crate::config::DEFAULT_CONFIG;

    // Qt marks every top-level window with _XEMBED_INFO; only the actual
    // override-redirect tray icon is a tray client, while its normal and
    // dialog windows must stay ordinary manageable windows.
    let main = create_icon_window(
        &conn,
        root,
        &atoms,
        800,
        600,
        0,
        Some(atoms.net_wm_window_type_normal),
    );
    let dialog = create_icon_window(
        &conn,
        root,
        &atoms,
        320,
        240,
        0,
        Some(atoms.net_wm_window_type_dialog),
    );
    let qt_icon = create_icon_window(
        &conn,
        root,
        &atoms,
        16,
        16,
        1,
        Some(atoms.net_wm_window_type_normal),
    );
    // GtkStatusIcon plugs are non-override-redirect but carry no normal or
    // dialog window type and stay icon-sized.
    let gtk_icon = create_icon_window(&conn, root, &atoms, 16, 16, 0, None);

    // Include a previously polluted saved list: adoption must reject the Qt
    // main window even though its id was recorded on the root property.
    atoms
        .set_u32_as(
            &conn,
            root,
            atoms.rwm_tray_icons,
            atoms.cardinal,
            &[main, qt_icon],
        )
        .unwrap();
    conn.flush().unwrap();

    let tray = Systray::start(&conn, &atoms, root, config)
        .unwrap()
        .expect("tray");
    assert!(!tray.failed);
    assert!(tray.is_icon(qt_icon), "override-redirect Qt icon adopted");
    assert!(tray.is_icon(gtk_icon), "GtkStatusIcon plug adopted");
    assert!(!tray.is_icon(main), "Qt main window not adopted");
    assert!(!tray.is_icon(dialog), "Qt dialog not adopted");

    assert_eq!(
        conn.query_tree(main).unwrap().reply().unwrap().parent,
        root,
        "main window stays a root child for normal management"
    );
    assert_eq!(
        conn.query_tree(qt_icon).unwrap().reply().unwrap().parent,
        tray.window,
        "real tray icon is reparented into the tray"
    );

    for window in [main, dialog, qt_icon, gtk_icon] {
        conn.destroy_window(window).ok();
    }
    conn.destroy_window(tray.window).ok();
    conn.delete_property(root, atoms.rwm_tray_icons).ok();
    conn.flush().unwrap();
}
