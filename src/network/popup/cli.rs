//! Popup process entry: CLI parsing and the top-level popup session
//! (window setup, snapshot polling and the first `popup_loop` call).

#![allow(clippy::cast_possible_truncation)]
use super::loops::*;
use super::*;
use crate::util::clamp_u16;

pub fn parse_cli(args: &[String]) -> Option<Result<(PopupMode, CalendarInvocation)>> {
    let mode = match args.first().map(String::as_str)? {
        "--network" => PopupMode::Network,
        "--volume" => PopupMode::Volume,
        "--system" => PopupMode::System,
        "--screen" => PopupMode::Screen,
        "--power" => PopupMode::Power,
        _ => return None,
    };
    Some(parse_args(&args[1..]).map(|invocation| (mode, invocation)))
}

/// Everything the status popups read from the system in one pass.
type PopupData = (
    Option<Vec<Device>>,
    Vec<AccessPoint>,
    Panel,
    Vec<Output>,
    Option<BtState>,
);

pub fn run(mode: PopupMode, invocation: CalendarInvocation) -> Result<()> {
    exit_when_orphaned();
    let read_data: Arc<dyn Fn() -> PopupData + Send + Sync> = Arc::new(move || {
        let want_network = mode == PopupMode::Network;
        let want_volume = mode == PopupMode::Volume;
        let want_brightness = mode == PopupMode::Screen;
        let want_battery = mode == PopupMode::System;
        let (devices, wifi_enabled, mut aps, vol, mic, bright, battery, outputs, bt) =
            thread::scope(|scope| {
                let devices_task = scope.spawn(move || {
                    if !want_network {
                        return None;
                    }
                    nmcli(&[
                        "-t",
                        "-f",
                        "DEVICE,TYPE,STATE,CONNECTION",
                        "device",
                        "status",
                    ])
                    .map(|text| parse_devices(&text))
                });
                let wifi_task = scope.spawn(move || {
                    if want_network {
                        read_wifi_enabled()
                    } else {
                        None
                    }
                });
                let aps_task = scope.spawn(move || {
                    if !want_network {
                        return Vec::new();
                    }
                    nmcli(&[
                        "-t",
                        "-f",
                        "IN-USE,SSID,SIGNAL,SECURITY",
                        "device",
                        "wifi",
                        "list",
                        "--rescan",
                        "no",
                    ])
                    .map(|text| parse_access_points(&text))
                    .unwrap_or_default()
                });
                let volume_task =
                    scope.spawn(move || if want_volume { read_volume() } else { None });
                let microphone_task =
                    scope.spawn(move || if want_volume { read_microphone() } else { None });
                let brightness_task = scope.spawn(move || {
                    if want_brightness {
                        read_brightness()
                    } else {
                        None
                    }
                });
                let battery_task =
                    scope.spawn(move || if want_battery { read_battery() } else { None });
                let bluetooth_task = scope.spawn(move || {
                    if want_network {
                        bluetooth::read_state()
                    } else {
                        None
                    }
                });
                let outputs_task = scope.spawn(move || {
                    if want_volume {
                        read_outputs()
                    } else {
                        Vec::new()
                    }
                });

                (
                    devices_task.join().ok().flatten(),
                    wifi_task.join().ok().flatten(),
                    aps_task.join().unwrap_or_default(),
                    volume_task.join().ok().flatten(),
                    microphone_task.join().ok().flatten(),
                    brightness_task.join().ok().flatten(),
                    battery_task.join().ok().flatten(),
                    outputs_task.join().unwrap_or_default(),
                    bluetooth_task.join().ok().flatten(),
                )
            });
        if wifi_enabled == Some(false) {
            aps.clear();
        }
        let panel = Panel {
            vol,
            mic,
            bright,
            battery,
            wifi_enabled,
            screen_on: want_brightness.then(read_screen_on).flatten(),
            scale: (want_brightness && std::env::var_os("RWM_DPI").is_none())
                .then(|| crate::display::saved_scale().unwrap_or(crate::display::SCALE_MIN)),
            text: crate::display::saved_text_scale().unwrap_or(100),
        };
        (devices, aps, panel, outputs, bt)
    });
    // Start the (sometimes slow) helper queries while the X connection and
    // font are being prepared. The popup window is mapped before joining this
    // thread, so a slow `nmcli`/`pactl` never hides the popup.
    let data_thread = {
        let read_data = Arc::clone(&read_data);
        thread::Builder::new()
            .name("rwm-popup-data".into())
            .spawn(move || read_data())
            .ok()
    };
    let (conn, screen_num) = RustConnection::connect(None)?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .cloned()
        .ok_or_else(|| anyhow!("X screen {screen_num} missing from connection setup"))?;
    let (screen_w, screen_h) = (
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    );
    let area = invocation
        .geometry
        .unwrap_or_else(|| Rect::new(0, 0, screen_w, screen_h));

    let font = FontSet::load_sized(DEFAULT_CONFIG.font, Some(ui_font_px(FONT_PX)))?;
    let available_width = area.w.saturating_sub(ui_px(EDGE_GAP).saturating_mul(2));
    // Show a small placeholder immediately. The real content replaces it as
    // soon as the background data read finishes.
    let mut lines = vec![line(Kind::Dim, "", "Loading...")];
    let mut m = Metrics::new(&font, &lines, available_width);
    let (x, y) = popup_origin(
        area,
        invocation.bottom,
        invocation.anchor_center,
        &m,
        screen_w,
        screen_h,
    );

    let gc = conn.generate_id()?;
    conn.create_gc(gc, screen.root, &CreateGCAux::new())?;

    let window = conn.generate_id()?;
    conn.create_window(
        screen.root_depth,
        window,
        screen.root,
        x,
        y,
        clamp_u16(m.width as i64),
        clamp_u16(m.height as i64),
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(DEFAULT_CONFIG.colors.norm_bg)
            .override_redirect(1)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::BUTTON1_MOTION
                    | EventMask::STRUCTURE_NOTIFY,
            ),
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        8,
        NET_WM_CLASS.len() as u32,
        NET_WM_CLASS,
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        8,
        NET_TITLE.len() as u32,
        NET_TITLE,
    )?;
    conn.map_window(window)?;
    conn.configure_window(
        window,
        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    )?;
    conn.flush()?;

    // The window is visible now. If the helper thread is still running, paint
    // the placeholder so the user gets immediate feedback instead of a blank
    // box while `nmcli` or `pactl` finishes.
    if data_thread
        .as_ref()
        .is_some_and(|handle| !handle.is_finished())
    {
        let placeholder = Panel {
            vol: None,
            mic: None,
            bright: None,
            battery: None,
            wifi_enabled: None,
            screen_on: None,
            scale: None,
            text: 100,
        };
        draw(
            PopupSurface {
                conn: &conn,
                gc,
                font: &font,
                root_depth: screen.root_depth,
            },
            window,
            &m,
            &lines,
            placeholder,
            None,
        )?;
        conn.flush()?;
    }

    let (mut devices, mut aps, mut panel, mut outputs, mut bt_state) = match data_thread {
        Some(handle) => handle.join().unwrap_or_else(|_| read_data()),
        None => read_data(),
    };
    if mode == PopupMode::Network && panel.wifi_enabled == Some(true) {
        start_wifi_rescan();
    }
    let bt_pending = bluetooth::Pending::default();
    let mut bt_scan: Option<Child> = None;
    lines = build_popup(
        mode,
        devices.as_deref(),
        &aps,
        panel,
        &outputs,
        bt_state.as_ref(),
        None,
    );
    let mut selected: Option<String> = None;
    let screen_popup = |panel: Panel, selected: Option<&str>| {
        let outputs = crate::display::read_outputs();
        let index = selected
            .and_then(|name| outputs.iter().position(|o| o.name == name))
            .or_else(|| {
                let name = &crate::display::output_at(&outputs, (area.x, area.y))?.name;
                outputs.iter().position(|o| &o.name == name)
            });
        screen_lines(panel, &outputs, index)
    };
    if mode == PopupMode::Screen {
        lines = screen_popup(panel, None);
    }
    m = Metrics::new(&font, &lines, available_width);
    let (x, y) = popup_origin(
        area,
        invocation.bottom,
        invocation.anchor_center,
        &m,
        screen_w,
        screen_h,
    );
    conn.configure_window(
        window,
        &ConfigureWindowAux::new()
            .x(i32::from(x))
            .y(i32::from(y))
            .width(m.width.min(u32::from(u16::MAX)))
            .height(m.height.min(u32::from(u16::MAX)))
            .stack_mode(StackMode::ABOVE),
    )?;
    conn.flush()?;

    // Input that arrived while the placeholder was visible was aimed at a
    // window without its real content. Drop it instead of applying it to the
    // buttons/rows that are about to appear under the pointer.
    for _ in 0..64 {
        if conn.poll_for_event()?.is_none() {
            break;
        }
    }

    let map = keymap(&conn)?;
    let session = PopupSession::acquire(
        &conn,
        window,
        EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::BUTTON1_MOTION,
    )?;
    let result = loop {
        let watch = WorkspaceWatch::new(&conn, screen.root);
        let changed = || {
            let (d, a, p, o, b) = read_data();
            let pending = bluetooth::pending_op(&bt_pending);
            build_popup(mode, d.as_deref(), &a, p, &o, b.as_ref(), pending.as_ref()) != lines
        };
        let outcome = popup_loop(
            PopupSurface {
                conn: &conn,
                gc,
                font: &font,
                root_depth: screen.root_depth,
            },
            window,
            PopupLoopArgs {
                map: &map,
                m: &m,
                mode,
                lines: &lines,
                access_points: &aps,
                devices: devices.as_deref(),
                panel: &mut panel,
                watch,
                refresh_check: (mode == PopupMode::Network)
                    .then_some(&changed as &dyn Fn() -> bool),
            },
        );
        // Everything below keeps the popup open and redraws the same window.
        let rebuild = matches!(
            &outcome,
            Ok(Some(
                PopupAction::ToggleWifi(_)
                    | PopupAction::Refresh
                    | PopupAction::SelectOutput(_)
                    | PopupAction::BluetoothToggle(_)
                    | PopupAction::BluetoothScan
                    | PopupAction::BluetoothDevice(_)
                    | PopupAction::BluetoothForget(_)
            ))
        );
        if rebuild {
            if let Ok(Some(action)) = &outcome {
                match action {
                    PopupAction::ToggleWifi(enabled) => {
                        if let Err(err) = run_wifi_toggle(*enabled) {
                            report_action_error("Wi-Fi", err);
                        }
                        if *enabled {
                            start_wifi_rescan();
                            thread::sleep(WIFI_TOGGLE_SETTLE);
                        }
                    }
                    PopupAction::BluetoothToggle(on) => {
                        stop_scan(&mut bt_scan);
                        if let Err(err) = bluetooth::set_power(*on) {
                            report_action_error("Bluetooth", err);
                        }
                    }
                    PopupAction::BluetoothScan => {
                        stop_scan(&mut bt_scan);
                        bt_scan = bluetooth::start_scan().ok();
                    }
                    PopupAction::BluetoothForget(addr) => {
                        if let Err(err) = bluetooth::forget(addr) {
                            report_action_error("Forget device", err);
                        }
                    }
                    PopupAction::BluetoothDevice(addr) => {
                        let device = bt_state
                            .as_ref()
                            .and_then(|s| s.devices.iter().find(|d| d.addr == *addr))
                            .cloned();
                        if let Some(device) = device {
                            // Connecting while a scan runs is unreliable on
                            // many adapters, so the scan stops first.
                            stop_scan(&mut bt_scan);
                            let addr = addr.clone();
                            if device.connected {
                                bluetooth::spawn_op(
                                    &bt_pending,
                                    addr,
                                    "Disconnecting...",
                                    "Bluetooth disconnect",
                                    bluetooth::disconnect,
                                );
                            } else if device.paired {
                                bluetooth::spawn_op(
                                    &bt_pending,
                                    addr,
                                    "Connecting...",
                                    "Bluetooth connect",
                                    bluetooth::connect,
                                );
                            } else {
                                bluetooth::spawn_op(
                                    &bt_pending,
                                    addr,
                                    "Pairing...",
                                    "Bluetooth pairing",
                                    bluetooth::pair_and_connect,
                                );
                            }
                        }
                    }
                    PopupAction::SelectOutput(name) => selected = Some(name.clone()),
                    _ => {}
                }
            }
            (devices, aps, panel, outputs, bt_state) = read_data();
            let pending = bluetooth::pending_op(&bt_pending);
            lines = build_popup(
                mode,
                devices.as_deref(),
                &aps,
                panel,
                &outputs,
                bt_state.as_ref(),
                pending.as_ref(),
            );
            if mode == PopupMode::Screen {
                lines = screen_popup(panel, selected.as_deref());
            }
            m = Metrics::new(&font, &lines, available_width);
            let (x, y) = popup_origin(
                area,
                invocation.bottom,
                invocation.anchor_center,
                &m,
                screen_w,
                screen_h,
            );
            conn.configure_window(
                window,
                &ConfigureWindowAux::new()
                    .x(i32::from(x))
                    .y(i32::from(y))
                    .width(m.width.min(u32::from(u16::MAX)))
                    .height(m.height.min(u32::from(u16::MAX))),
            )?;
            continue;
        }
        break outcome;
    };
    drop(session);
    stop_scan(&mut bt_scan);

    match result? {
        Some(PopupAction::EditConnections) => {
            match Command::new(DEFAULT_CONFIG.connection_editor)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => reap_in_background(child),
                Err(err) => report_action_error(
                    "Edit connections",
                    anyhow!(
                        "could not start {}: {err}",
                        DEFAULT_CONFIG.connection_editor
                    ),
                ),
            }
        }
        Some(PopupAction::ConnectWifi(ssid)) => {
            let _ = conn.destroy_window(window);
            let _ = conn.flush();
            match try_wifi_connect(&ssid) {
                Ok(true) => {}
                Ok(false) => {
                    let secured = aps.iter().any(|ap| {
                        ap.ssid == ssid && !(ap.security.is_empty() || ap.security == "--")
                    });
                    if secured {
                        match prompt_wifi_password(
                            PopupSurface {
                                conn: &conn,
                                gc,
                                font: &font,
                                root_depth: screen.root_depth,
                            },
                            &screen,
                            &map,
                            area,
                            &invocation,
                            &ssid,
                        ) {
                            Ok(Some(password)) => {
                                if let Err(err) = connect_with_password(&ssid, password.as_bytes())
                                {
                                    report_action_error("Connect to Wi-Fi", err);
                                }
                            }
                            Ok(None) => {}
                            Err(err) => report_action_error("Connect to Wi-Fi", err),
                        }
                    } else {
                        report_action_error(
                            "Connect to Wi-Fi",
                            anyhow!("could not connect to {ssid}"),
                        );
                    }
                }
                Err(err) => report_action_error("Connect to Wi-Fi", err),
            }
        }
        Some(PopupAction::DisconnectWifi { device, ssid }) => {
            if let Err(err) = run_wifi_disconnect(device.as_deref(), &ssid) {
                report_action_error("Disconnect Wi-Fi", err);
            }
        }
        Some(PopupAction::Power(action)) => {
            if let Err(err) = run_power(action) {
                report_action_error(action.label(), err);
            }
        }
        Some(PopupAction::SetScale(percent)) => match crate::display::save_scale(percent) {
            Ok(()) => request_restart(&conn, screen.root)?,
            Err(err) => report_action_error("UI scale", err.into()),
        },
        Some(PopupAction::SetTextScale(percent)) => {
            match crate::display::save_text_scale(percent) {
                Ok(()) => request_restart(&conn, screen.root)?,
                Err(err) => report_action_error("Text size", err.into()),
            }
        }
        Some(PopupAction::SetMode(output, mode, previous)) => {
            let _ = conn.destroy_window(window);
            let _ = conn.flush();
            if !crate::display::set_mode(&output, &mode) {
                report_action_error("Resolution", anyhow!("xrandr could not set {mode}"));
            } else if confirm_mode(&conn, gc, &font, &map, &mode)? {
                if let Err(err) = crate::display::save_mode(&output, &mode) {
                    report_action_error("Resolution", err.into());
                }
            } else if !crate::display::set_mode(&output, &previous) {
                report_action_error("Resolution", anyhow!("could not go back to {previous}"));
            }
        }
        Some(PopupAction::SetOutput(id)) => {
            if let Err(err) = run_set_output(&id) {
                report_action_error("Audio output", err);
            }
        }
        Some(
            PopupAction::BluetoothToggle(_)
            | PopupAction::BluetoothScan
            | PopupAction::BluetoothDevice(_)
            | PopupAction::BluetoothForget(_)
            | PopupAction::Refresh
            | PopupAction::ToggleWifi(_)
            | PopupAction::KeepMode
            | PopupAction::SelectOutput(_),
        )
        | None => {}
    }
    Ok(())
}

/// Screen-on time published by the running window manager.
fn read_screen_on() -> Option<u64> {
    let (conn, screen) = RustConnection::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    crate::screen_time::read(&conn, root)
}

/// Ask the running window manager to restart in place.
fn request_restart(conn: &RustConnection, root: Window) -> Result<()> {
    let atom = conn
        .intern_atom(false, crate::display::RESTART_PROPERTY)?
        .reply()?
        .atom;
    conn.change_property(
        PropMode::REPLACE,
        root,
        atom,
        AtomEnum::CARDINAL,
        32,
        1,
        &1u32.to_ne_bytes(),
    )?;
    // Wait for the server: this process exits right away.
    conn.get_input_focus()?.reply()?;
    Ok(())
}

/// How long an unconfirmed resolution stays before it is undone.
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);

/// Ask whether to keep the new resolution. Anything but "Keep" means no, so a
/// screen that shows nothing recovers by itself.
fn confirm_mode(
    conn: &RustConnection,
    gc: Gcontext,
    font: &FontSet,
    map: &KeyMap,
    mode: &str,
) -> Result<bool> {
    // Let the window manager lay the screen out again first.
    thread::sleep(Duration::from_millis(700));
    let setup = conn.setup();
    let Some(root) = setup.roots.first().map(|screen| screen.root) else {
        return Ok(false);
    };
    let size = conn.get_geometry(root)?.reply()?;
    let screen = setup.roots[0].clone();
    let lines = vec![
        line_detail(Kind::OutputHeader, ICON_SCREEN, "Keep resolution?", mode),
        line(Kind::KeepMode, ICON_CHECK, "Keep it"),
        line(Kind::RevertMode, " ", "Go back"),
        line(Kind::Dim, " ", "Goes back by itself in 15 s"),
    ];
    let m = Metrics::new(font, &lines, u32::from(size.width));
    let x = clamp_u16((i64::from(size.width) - i64::from(m.width)) / 2);
    let window = open_popup_window(conn, &screen, x as i16, 60, m.width, m.height)?;
    let _session = PopupSession::acquire(
        conn,
        window,
        EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
    )?;
    let asked = Instant::now();
    let expired = || asked.elapsed() >= CONFIRM_TIMEOUT;
    let mut panel = Panel {
        vol: None,
        mic: None,
        bright: None,
        battery: None,
        wifi_enabled: None,
        screen_on: None,
        scale: None,
        text: 100,
    };
    let answer = popup_loop(
        PopupSurface {
            conn,
            gc,
            font,
            root_depth: screen.root_depth,
        },
        window,
        PopupLoopArgs {
            map,
            m: &m,
            mode: PopupMode::Screen,
            lines: &lines,
            access_points: &[],
            devices: None,
            panel: &mut panel,
            watch: None,
            refresh_check: Some(&expired),
        },
    );
    conn.destroy_window(window)?;
    conn.flush()?;
    Ok(matches!(answer?, Some(PopupAction::KeepMode)))
}
