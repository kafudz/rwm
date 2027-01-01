//! Popup event loops: network/system popups and the Wi-Fi password prompt.

#![allow(clippy::cast_possible_truncation)]
use super::*;
use crate::util::clamp_u16;

/// Everything `popup_loop` needs beyond the surface and its window.
pub(super) struct PopupLoopArgs<'a> {
    pub(super) map: &'a KeyMap,
    pub(super) m: &'a Metrics,
    pub(super) mode: PopupMode,
    pub(super) lines: &'a [Line],
    pub(super) access_points: &'a [AccessPoint],
    pub(super) devices: Option<&'a [Device]>,
    pub(super) panel: &'a mut Panel,
    pub(super) watch: Option<WorkspaceWatch>,
    pub(super) refresh_check: Option<&'a dyn Fn() -> bool>,
}

pub(super) fn popup_loop(
    surface: PopupSurface,
    window: Window,
    args: PopupLoopArgs,
) -> Result<Option<PopupAction>> {
    let PopupSurface {
        conn,
        gc,
        font,
        root_depth,
    } = surface;
    let PopupLoopArgs {
        map,
        m,
        mode,
        lines,
        access_points,
        devices,
        panel,
        mut watch,
        refresh_check,
    } = args;
    let (tx0, tx1) = track_bounds(m);
    let icon_edge = (ui_px(PAD) + ui_px(ICON_COL)) as i32;
    let mut dragging: Option<Target> = None;
    let mut pending_power: Option<Power> = None;
    let start_scale = panel.scale;
    let mut last_battery_poll = Instant::now();
    let mut last_bt_poll = Instant::now();
    loop {
        draw(
            PopupSurface {
                conn,
                gc,
                font,
                root_depth,
            },
            window,
            m,
            lines,
            *panel,
            pending_power,
        )?;
        conn.flush()?;
        let event = if refresh_check.is_some() {
            loop {
                if let Some(event) = conn.poll_for_event()? {
                    break Some(event);
                }
                let due = BT_POLL_INTERVAL.saturating_sub(last_bt_poll.elapsed());
                if due.is_zero() {
                    last_bt_poll = Instant::now();
                    if refresh_check.is_some_and(|changed| changed()) {
                        return Ok(Some(PopupAction::Refresh));
                    }
                    continue;
                }
                wait_for_x_input(conn, due)?;
            }
        } else if mode == PopupMode::System {
            loop {
                if let Some(event) = conn.poll_for_event()? {
                    break Some(event);
                }
                let due = BATTERY_POLL_INTERVAL.saturating_sub(last_battery_poll.elapsed());
                if due.is_zero() {
                    if let Some(battery) = read_battery() {
                        panel.battery = Some(battery);
                    }
                    last_battery_poll = Instant::now();
                    break None;
                }
                wait_for_x_input(conn, due)?;
            }
        } else {
            Some(conn.wait_for_event()?)
        };
        let Some(event) = event else {
            continue;
        };
        if watch
            .as_mut()
            .is_some_and(|watch| watch.changed(conn, &event))
        {
            return Ok(None);
        }
        match event {
            Event::MotionNotify(e) => {
                if let Some(target) = dragging {
                    apply_target(
                        panel,
                        target,
                        slider_percent(i32::from(e.event_x), tx0, tx1),
                    );
                }
            }
            Event::ButtonRelease(_) => {
                if dragging.take() == Some(Target::Scale) && panel.scale != start_scale {
                    return Ok(panel.scale.map(PopupAction::SetScale));
                }
            }
            Event::KeyPress(e) => {
                if matches!(map.lookup(e.detail, 0), Some(XK_ESCAPE | ASCII_Q)) {
                    return Ok(None);
                }
            }
            Event::ButtonPress(e) => {
                let (x, y) = (i32::from(e.event_x), i32::from(e.event_y));
                if e.event != window || !m.contains(x, y) {
                    relay_click_to_wm(conn, window, &e);
                    return Ok(None);
                }
                let row_index = m.row_at(y).filter(|&row| row < lines.len());
                let kind = row_index.and_then(|row| lines.get(row)).map(|l| l.kind);
                match e.detail {
                    1 => match kind {
                        Some(Kind::BluetoothScan) => return Ok(Some(PopupAction::BluetoothScan)),
                        Some(Kind::Action) => return Ok(Some(PopupAction::EditConnections)),
                        Some(Kind::WifiHeader) => {
                            if let Some(enabled) = panel.wifi_enabled {
                                return Ok(Some(PopupAction::ToggleWifi(!enabled)));
                            }
                        }
                        Some(Kind::WifiAccessPoint | Kind::Active) => {
                            if let Some(action) = row_index
                                .and_then(|row| lines.get(row))
                                .and_then(|line| wifi_action_for_row(line, access_points, devices))
                            {
                                return Ok(Some(action));
                            }
                        }
                        Some(Kind::BluetoothHeader) => {
                            let on = row_index
                                .and_then(|row| lines.get(row))
                                .is_some_and(|line| line.detail == "On");
                            return Ok(Some(PopupAction::BluetoothToggle(!on)));
                        }
                        Some(Kind::BtDevice | Kind::BtDeviceActive | Kind::BtDeviceLowBattery) => {
                            if let Some(line) = row_index.and_then(|row| lines.get(row)) {
                                return Ok(Some(PopupAction::BluetoothDevice(line.id.clone())));
                            }
                        }
                        Some(Kind::Output) => {
                            if let Some(line) = row_index.and_then(|row| lines.get(row)) {
                                return Ok(Some(PopupAction::SetOutput(line.id.clone())));
                            }
                        }
                        Some(Kind::Mode) => {
                            if let Some(action) = row_index
                                .and_then(|row| lines.get(row))
                                .and_then(|row| mode_action(row, lines))
                            {
                                return Ok(Some(action));
                            }
                        }
                        Some(Kind::KeepMode) => return Ok(Some(PopupAction::KeepMode)),
                        Some(Kind::RevertMode) => return Ok(None),
                        Some(Kind::PowerButtons) => {
                            if let Some(action) =
                                row_index.and_then(|row| power_action_at(m, row, x, y, font.height))
                            {
                                if !action.destructive() || pending_power == Some(action) {
                                    return Ok(Some(PopupAction::Power(action)));
                                }
                                pending_power = Some(action);
                            } else {
                                pending_power = None;
                            }
                        }
                        Some(Kind::VolumeHeader) if x < icon_edge => {
                            pending_power = None;
                            if let Some(v) = panel.vol.as_mut() {
                                if toggle_mute() {
                                    v.muted = !v.muted;
                                } else if let Some(actual) = read_volume() {
                                    *v = actual;
                                }
                            }
                        }
                        Some(Kind::MicrophoneHeader) if x < icon_edge => {
                            pending_power = None;
                            if let Some(v) = panel.mic.as_mut() {
                                if toggle_microphone_mute() {
                                    v.muted = !v.muted;
                                } else if let Some(actual) = read_microphone() {
                                    *v = actual;
                                }
                            }
                        }
                        Some(
                            k @ (Kind::VolumeSlider
                            | Kind::MicrophoneSlider
                            | Kind::BrightnessSlider
                            | Kind::ScaleSlider),
                        ) => {
                            pending_power = None;
                            if let Some(target) = slider_target(k) {
                                dragging = Some(target);
                                apply_target(panel, target, slider_percent(x, tx0, tx1));
                            }
                        }
                        _ => pending_power = None,
                    },
                    3 => {
                        pending_power = None;
                        if matches!(
                            kind,
                            Some(Kind::BtDevice | Kind::BtDeviceActive | Kind::BtDeviceLowBattery)
                        ) {
                            if let Some(line) = row_index.and_then(|row| lines.get(row)) {
                                return Ok(Some(PopupAction::BluetoothForget(line.id.clone())));
                            }
                        }
                    }
                    4 | 5 => {
                        pending_power = None;
                        if kind.and_then(slider_target) == Some(Target::Scale) {
                            if let Some(scale) = panel.scale {
                                let step = crate::display::SCALE_STEP;
                                let next = crate::display::snap_scale(if e.detail == 4 {
                                    scale + step
                                } else {
                                    scale.saturating_sub(step)
                                });
                                if next != scale {
                                    return Ok(Some(PopupAction::SetScale(next)));
                                }
                            }
                        } else if let Some(target) = kind.and_then(slider_target) {
                            if let Some(now) = current_percent(panel, target) {
                                let delta = if e.detail == 4 {
                                    WHEEL_STEP
                                } else {
                                    -WHEEL_STEP
                                };
                                let next = (now as i32 + delta).clamp(0, 100) as u32;
                                apply_target(panel, target, next);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::UnmapNotify(e) if e.window == window => return Ok(None),
            Event::DestroyNotify(e) if e.window == window => return Ok(None),
            _ => {}
        }
    }
}

/// Switching to the resolution in `row`, remembering the current one.
fn mode_action(row: &Line, lines: &[Line]) -> Option<PopupAction> {
    let (output, mode) = row.id.split_once('\t')?;
    let current = lines.iter().find(|l| l.kind == Kind::ModeActive)?;
    let (_, previous) = current.id.split_once('\t')?;
    Some(PopupAction::SetMode(
        output.to_owned(),
        mode.to_owned(),
        previous.to_owned(),
    ))
}

/// Wi-Fi password entered in the prompt. Kept as bytes and wiped on drop
/// (and on Ctrl+U clear) so the secret does not linger in freed heap; it
/// reaches nmcli over stdin, never argv.
pub(crate) struct SecretText(Vec<u8>);

impl SecretText {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn push_char(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.0.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }

    fn pop_char(&mut self) {
        while matches!(self.0.last(), Some(b) if b & 0b1100_0000 == 0b1000_0000) {
            self.0.pop();
        }
        self.0.pop();
    }

    fn clear(&mut self) {
        self.zeroize();
        self.0.clear();
    }

    fn zeroize(&mut self) {
        self.0.fill(0);
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn char_count(&self) -> usize {
        self.as_str().chars().count()
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("")
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for SecretText {
    fn drop(&mut self) {
        self.zeroize();
    }
}

pub(super) fn prompt_loop(
    surface: PopupSurface,
    window: Window,
    map: &KeyMap,
    layout: &PromptLayout,
    ssid: &str,
) -> Result<Option<SecretText>> {
    let PopupSurface {
        conn,
        gc,
        font,
        root_depth,
    } = surface;
    let mut text = SecretText::new();
    loop {
        draw_prompt(
            PopupSurface {
                conn,
                gc,
                font,
                root_depth,
            },
            window,
            layout,
            ssid,
            text.as_str(),
        )?;
        conn.flush()?;
        match conn.wait_for_event()? {
            Event::KeyPress(e) => {
                let key_state = u16::from(e.state);
                let clean = key_state & CLEANMASK;
                let sym = map.lookup_for_event(e.detail, key_state).unwrap_or(0);
                if clean & CONTROL != 0 {
                    match sym {
                        ASCII_U | 0x0055 => text.clear(),
                        0x0063 | 0x0043 => return Ok(None),
                        _ => {}
                    }
                    continue;
                }
                match sym {
                    XK_ESCAPE => return Ok(None),
                    XK_RETURN | XK_KP_ENTER => {
                        if !text.is_empty() {
                            return Ok(Some(text));
                        }
                    }
                    XK_BACKSPACE => {
                        text.pop_char();
                    }
                    _ => {
                        if clean & MOD4 == 0 {
                            if let Some(c) = keysym_to_char(sym) {
                                if !c.is_control() && text.char_count() < MAX_PASSWORD_LEN {
                                    text.push_char(c);
                                }
                            }
                        }
                    }
                }
            }
            Event::ButtonPress(e) => {
                let (x, y) = (i32::from(e.event_x), i32::from(e.event_y));
                if e.event != window || !layout.contains(x, y) {
                    relay_click_to_wm(conn, window, &e);
                    return Ok(None);
                }
                match layout.hit(x, y) {
                    PromptHit::Connect => {
                        if !text.is_empty() {
                            return Ok(Some(text));
                        }
                    }
                    PromptHit::Cancel => return Ok(None),
                    PromptHit::Nothing => {}
                }
            }
            Event::UnmapNotify(e) if e.window == window => return Ok(None),
            Event::DestroyNotify(e) if e.window == window => return Ok(None),
            _ => {}
        }
    }
}

pub(super) fn prompt_wifi_password(
    surface: PopupSurface,
    screen: &Screen,
    map: &KeyMap,
    area: Rect,
    invocation: &CalendarInvocation,
    ssid: &str,
) -> Result<Option<SecretText>> {
    let PopupSurface {
        conn,
        gc,
        font,
        root_depth: _,
    } = surface;
    let (screen_w, screen_h) = (
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    );
    let available_width = area.w.saturating_sub(ui_px(EDGE_GAP).saturating_mul(2));
    let layout = PromptLayout::new(font.height, available_width);
    let m = Metrics {
        width: layout.width,
        height: layout.height,
        rows: Vec::new(),
    };
    let (x, y) = popup_origin(
        area,
        invocation.bottom,
        invocation.anchor_center,
        &m,
        screen_w,
        screen_h,
    );
    let window = open_popup_window(conn, screen, x, y, layout.width, layout.height)?;
    let result = {
        let _session = PopupSession::acquire(
            conn,
            window,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
        )?;
        prompt_loop(
            PopupSurface {
                conn,
                gc,
                font,
                root_depth: screen.root_depth,
            },
            window,
            map,
            &layout,
            ssid,
        )
    };
    let _ = conn.destroy_window(window);
    let _ = conn.flush();
    result
}

pub(super) fn open_popup_window(
    conn: &RustConnection,
    screen: &Screen,
    x: i16,
    y: i16,
    width: u32,
    height: u32,
) -> Result<Window> {
    let window = conn.generate_id()?;
    conn.create_window(
        screen.root_depth,
        window,
        screen.root,
        x,
        y,
        clamp_u16(width as i64),
        clamp_u16(height as i64),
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
    Ok(window)
}

pub(super) fn bt_device_icon(d: &BtDevice) -> &'static str {
    let i = d.icon.as_str();
    if i.contains("headset") || i.contains("headphone") {
        ICON_HEADPHONES
    } else if i.contains("speaker") || i == "audio-card" {
        ICON_SPEAKER
    } else if i.contains("keyboard") {
        "\u{f030c}"
    } else if i.contains("mouse") {
        "\u{f037d}"
    } else if i.contains("phone") {
        "\u{f10b}"
    } else if i.contains("computer") || i.contains("laptop") {
        "\u{f108}"
    } else {
        bluetooth::ICON_BT
    }
}

const BT_LOW_BATTERY_PERCENT: u8 = 20;

pub(crate) fn bt_battery_is_low(battery: Option<u8>) -> bool {
    battery.is_some_and(|percent| percent <= BT_LOW_BATTERY_PERCENT)
}

pub(super) fn push_bt_device(lines: &mut Vec<Line>, d: &BtDevice, pending: Option<&PendingOp>) {
    let action = if let Some(op) = pending.filter(|op| op.addr == d.addr) {
        op.label.to_owned()
    } else if d.connected {
        "Disconnect".to_owned()
    } else if d.paired {
        "Connect".to_owned()
    } else {
        "Pair".to_owned()
    };
    let detail = match d.battery {
        Some(b) if bt_battery_is_low(Some(b)) => format!("LOW \u{b7} {b}% \u{b7} {action}"),
        Some(b) if d.connected => format!("{action} \u{b7} {b}%"),
        _ => action,
    };
    let kind = if bt_battery_is_low(d.battery) {
        Kind::BtDeviceLowBattery
    } else if d.connected {
        Kind::BtDeviceActive
    } else {
        Kind::BtDevice
    };
    let mut row = line_detail(kind, bt_device_icon(d), d.name.clone(), detail);
    row.id = d.addr.clone();
    lines.push(row);
}

pub(super) fn build_bluetooth_lines(
    state: Option<&BtState>,
    pending: Option<&PendingOp>,
) -> Vec<Line> {
    // No adapter: the network popup simply has no Bluetooth section.
    let Some(state) = state else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    let icon = if !state.powered {
        bluetooth::ICON_BT_OFF
    } else if state.devices.iter().any(|d| d.connected) {
        bluetooth::ICON_BT_CONNECTED
    } else {
        bluetooth::ICON_BT
    };
    lines.push(line_detail(
        Kind::BluetoothHeader,
        icon,
        "Bluetooth",
        if state.powered { "On" } else { "Off" },
    ));
    if !state.powered {
        lines.push(line(Kind::Dim, "", "Bluetooth is off"));
        return lines;
    }
    let paired: Vec<&BtDevice> = state.devices.iter().filter(|d| d.paired).collect();
    let nearby: Vec<&BtDevice> = state.devices.iter().filter(|d| !d.paired).collect();
    if !paired.is_empty() {
        lines.push(line(Kind::Header, bluetooth::ICON_BT, "Paired devices"));
        for d in &paired {
            push_bt_device(&mut lines, d, pending);
        }
    }
    if !nearby.is_empty() {
        lines.push(line(Kind::Header, ICON_SEARCH, "Nearby devices"));
        for d in &nearby {
            push_bt_device(&mut lines, d, pending);
        }
    }
    if paired.is_empty() && nearby.is_empty() {
        lines.push(line(Kind::Dim, "", "No devices found"));
    }
    if state.discovering {
        lines.push(line(Kind::Dim, ICON_SEARCH, "Scanning for devices..."));
    } else {
        lines.push(line(Kind::BluetoothScan, "", "Scan for devices"));
    }
    if !paired.is_empty() {
        lines.push(line(Kind::Dim, "", "Right-click a device to forget it"));
    }
    lines
}

pub(super) fn stop_scan(scan: &mut Option<Child>) {
    if let Some(mut child) = scan.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::SecretText;

    #[test]
    pub(super) fn secret_text_edits_by_char_and_clears() {
        let mut secret = SecretText::new();
        assert!(secret.is_empty());
        secret.push_char('a');
        secret.push_char('é');
        assert_eq!(secret.as_str(), "aé");
        assert_eq!(secret.char_count(), 2);
        secret.pop_char();
        assert_eq!(secret.as_str(), "a");
        secret.push_char('🔑');
        secret.pop_char();
        assert_eq!(secret.as_str(), "a");
        secret.clear();
        assert!(secret.is_empty());
        assert_eq!(secret.as_bytes(), b"");
    }
}
