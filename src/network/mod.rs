//! Network status for the bar and the network popup opened by clicking it.
//!
//! Status comes from NetworkManager's `nmcli`, with a `/sys/class/net`
//! fallback when it is missing. `nmcli` can block (for example while
//! NetworkManager restarts), so the bar never calls it from the event loop:
//! the clock/network ticker thread polls it and publishes the label on the
//! root window. Each textual status label opens the same popup as its former
//! icon, a short-lived child like the menu and the calendar: `rwm --network`
//! (status, Wi-Fi, connection editor, Bluetooth), `--volume`, `--system`
//! (brightness, battery and the power and session buttons) and `--power`
//! (power and session buttons only).

#![allow(clippy::cast_possible_truncation)]
use std::borrow::Cow;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Output as ProcessOutput, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use rustix::process::{kill_process_group, Pid, Signal};

use anyhow::{anyhow, Result};
use x11rb::connection::Connection;
use x11rb::image::Image;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
    PropMode, Screen, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::bar::write_pixels;
use crate::bluetooth::{self, BtDevice, BtState, PendingOp};
use crate::calendar::{parse_args, CalendarInvocation};
use crate::clock::scale_px;
use crate::config::DEFAULT_CONFIG;
use crate::font::{Canvas, FontSet, TextPlacement, POPUP_ICON_SIZE};
use crate::keys::{KeyMap, CLEANMASK, CONTROL, MOD4};
use crate::menu::{
    exit_when_orphaned, keymap, keysym_to_char, mix, relay_click_to_wm, round_corners,
    PopupSession, WorkspaceWatch,
};
use crate::present;
use crate::util::{wait_for_x_input, Rect};

const NET_WM_CLASS: &[u8] = b"rwm-network\0rwm-network\0";
const NET_TITLE: &[u8] = b"rwm network";

const XK_ESCAPE: u32 = 0xff1b;
const ASCII_Q: u32 = 0x0071;
const ASCII_U: u32 = 0x0075;
const XK_BACKSPACE: u32 = 0xff08;
const XK_RETURN: u32 = 0xff0d;
const XK_KP_ENTER: u32 = 0xff8d;

const PAD: u32 = 12;
/// Outer top and bottom padding; horizontal padding remains `PAD`.
const PAD_Y: u32 = 16;
/// Vertical breathing room inside ordinary text rows (above and below text).
const ROW_VERTICAL_PADDING: u32 = 6;
/// Vertical space inserted above every section after the first. The hairline
/// separator is centred in this gap, so sections breathe instead of touching.
const SECTION_GAP: u32 = 14;
/// Extra height for rows that draw a slider or the battery track, so the bar
/// is not cramped against the row above and below.
const TRACK_ROW_EXTRA: u32 = 6;
/// Inset of a slider track from the popup's horizontal padding.
const TRACK_INSET: u32 = 7;
/// Raise interactive volume and brightness tracks (and their handles) by one
/// pixel for optical alignment. The battery indicator remains row-centered.
const SLIDER_VERTICAL_OFFSET: i32 = 1;
/// Extra height for the standalone footer action, giving it a button-like feel.
const ACTION_ROW_EXTRA: u32 = 4;
/// Two-column power buttons at the bottom of the power popup.
const POWER_BUTTON_GAP: u32 = 10;
const POWER_BUTTON_VERTICAL_INSET: u32 = 8;
const POWER_BUTTON_HEIGHT_EXTRA: u32 = 18;
const POWER_BUTTON_TEXT_GAP: u32 = 8;
const POWER_BUTTON_COLS: u32 = 2;
const POWER_BUTTON_ROWS: u32 = 2;
/// Tint used while confirming a destructive session action.
const DANGER: u32 = 0x00d0_5050;
/// Size of the Bluetooth on/off switch drawn at the right of its heading.
const SWITCH_W: u32 = 38;
const SWITCH_H: u32 = 20;
/// Time for NetworkManager to publish scan results after the radio comes on.
const WIFI_TOGGLE_SETTLE: Duration = Duration::from_millis(600);
const BT_POLL_INTERVAL: Duration = Duration::from_millis(1500);
/// Width of the symbol column at the left of every popup row. It is wider than
/// the glyphs on purpose: the slack is the gap between symbol and text.
const ICON_COL: u32 = 34;
/// Space kept between the left-hand text and the right-aligned detail.
const DETAIL_GAP: u32 = 12;
const EDGE_GAP: u32 = 4;
/// Popup width follows its content, bounded so it stays visually compact.
const MIN_WIDTH: u32 = 240;
const MAX_WIDTH: u32 = 520;
const TRACK_MIN_WIDTH: u32 = 240;
const POWER_BUTTON_HORIZONTAL_INSET: u32 = 12;
const FONT_PX: f32 = 13.0;
const MAX_APS: usize = 8;
/// Volume change per mouse-wheel notch, in percent.
const WHEEL_STEP: i32 = 5;
/// How often the system popup re-reads sysfs so battery percentage stays live.
const BATTERY_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Hardware/service queries must not keep a just-opened popup waiting forever.
const READ_COMMAND_TIMEOUT: Duration = Duration::from_millis(1800);
/// A status helper should never be able to exhaust the WM's memory by writing
/// an unexpectedly large response (for example, a broken command wrapper).
const MAX_COMMAND_OUTPUT_BYTES: usize = 256 * 1024;
/// Do not wait indefinitely for stdout EOF if a child leaves a pipe inherited
/// by a helper process after the command itself has exited.
const COMMAND_OUTPUT_CLOSE_GRACE: Duration = Duration::from_millis(250);
/// Poll child stdout frequently enough to keep command timeouts responsive,
/// without a worker thread blocked in `read`.
const COMMAND_POLL_INTERVAL: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 10_000_000,
};
/// Explicit user-requested changes get a little longer, but still must finish.
pub(crate) const ACTION_COMMAND_TIMEOUT: Duration = Duration::from_secs(8);

const PROMPT_WIDTH: u32 = 340;
const PROMPT_MIN_WIDTH: u32 = 260;
const PROMPT_GAP: u32 = 6;
const FIELD_PAD: u32 = 10;
const MAX_PASSWORD_LEN: usize = 128;
const PASSWORD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

const CHIP_PAD: u32 = 8;
const CHIP_GAP: u32 = 6;
const SCREEN_MIN_WIDTH: u32 = 360;
const LAYOUT_HEIGHT: u32 = 110;
const KNOB_RADIUS: u32 = 7;
/// Size of popup text at 1x, as shown next to the text size slider.
const TEXT_BASE_PX: u32 = 13;
const TRACK_THICKNESS: u32 = 4;
const SLIDER_HANDLE_WIDTH: u32 = 1;
const SLIDER_HANDLE_HEIGHT: u32 = 11;

#[inline]
fn ui_px(base: u32) -> u32 {
    scale_px(base, crate::dpi::ui())
}

#[inline]
fn ui_font_px(base: f32) -> f32 {
    crate::dpi::font_px(base)
}

pub const ICON_WIFI: &str = "\u{f05a9}";
/// Wi-Fi signal strength, one to four bars.
const WIFI_LEVELS: [&str; 4] = ["\u{f091f}", "\u{f0922}", "\u{f0925}", "\u{f0928}"];
pub const ICON_WIRED: &str = "\u{f0200}";
pub const ICON_CONNECTING: &str = "\u{f16c0}";
pub const ICON_OFFLINE: &str = "\u{f05aa}";
pub const ICON_VOL_OFF: &str = "\u{f075f}";
pub const ICON_VOL_LOW: &str = "\u{f057f}";
pub const ICON_VOL_MID: &str = "\u{f0580}";
pub const ICON_VOL_HIGH: &str = "\u{f057e}";
pub const ICON_BRIGHT: &str = "\u{f05a8}";
/// nf-md-monitor.
pub const ICON_SCREEN: &str = "\u{f0379}";
/// nf-md-laptop.
const ICON_LAPTOP: &str = "\u{f0322}";
pub const ICON_POWER: &str = "\u{f0425}";
/// Separator between status items on the root-window status property. A
/// non-whitespace separator preserves spaces inside connection names while
/// keeping every composite item one click target.
pub const STATUS_LABEL_SEP: char = '\u{1f}';

/// Split a status string into its individual labels. The internal network
/// status uses [`STATUS_LABEL_SEP`] so labels may contain spaces (connection
/// names); legacy/textual status strings continue to split on whitespace.
pub fn status_labels(text: &str) -> impl Iterator<Item = &str> {
    let separated = text.contains(STATUS_LABEL_SEP);
    text.split(move |c: char| {
        if separated {
            c == STATUS_LABEL_SEP
        } else {
            c.is_whitespace()
        }
    })
    .filter(|label| !label.is_empty())
}
const BATTERY_LEVELS: [&str; 10] = [
    "\u{f008e}",
    "\u{f007a}",
    "\u{f007b}",
    "\u{f007c}",
    "\u{f007d}",
    "\u{f007e}",
    "\u{f007f}",
    "\u{f0080}",
    "\u{f0081}",
    "\u{f0082}",
];
const BATTERY_FULL: &str = "\u{f0079}";
const BATTERY_CHARGING: [&str; 10] = [
    "\u{f089f}",
    "\u{f089c}",
    "\u{f0086}",
    "\u{f0087}",
    "\u{f0088}",
    "\u{f089d}",
    "\u{f0089}",
    "\u{f089e}",
    "\u{f008a}",
    "\u{f008b}",
];
const BATTERY_CHARGING_FULL: &str = "\u{f0085}";
const ICON_GLOBE: &str = "\u{f0ac}";
const ICON_LOCK: &str = "\u{f023}";
const ICON_UNLOCK: &str = "\u{f09c}";
const ICON_CHECK: &str = "\u{f00c}";
const ICON_COG: &str = "\u{f013}";
const ICON_HEADPHONES: &str = "\u{f025}";
const ICON_SPEAKER: &str = "\u{f028}";
const ICON_SEARCH: &str = "\u{f002}";
const ICON_MIC: &str = "\u{f130}";
const ICON_MIC_OFF: &str = "\u{f131}";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub name: String,
    pub kind: String,
    pub state: String,
    pub connection: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessPoint {
    pub in_use: bool,
    pub ssid: String,
    pub signal: u32,
    pub security: String,
}

pub fn split_terse(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ':' => fields.push(std::mem::take(&mut current)),
            _ => current.push(c),
        }
    }
    fields.push(current);
    fields
}

pub fn parse_devices(text: &str) -> Vec<Device> {
    text.lines()
        .filter_map(|line| {
            let f = split_terse(line);
            if f.len() < 3 || f[0].is_empty() {
                return None;
            }
            let kind = f[1].clone();
            if kind == "loopback" || kind == "wifi-p2p" {
                return None;
            }
            Some(Device {
                name: f[0].clone(),
                kind,
                state: f[2].clone(),
                connection: f.get(3).cloned().unwrap_or_default(),
            })
        })
        .collect()
}

pub fn parse_access_points(text: &str) -> Vec<AccessPoint> {
    let mut aps: Vec<AccessPoint> = text
        .lines()
        .filter_map(|line| {
            let f = split_terse(line);
            if f.len() < 3 || f[1].is_empty() {
                return None;
            }
            Some(AccessPoint {
                in_use: f[0].trim() == "*",
                ssid: f[1].clone(),
                signal: f[2].trim().parse().unwrap_or(0),
                security: f.get(3).cloned().unwrap_or_default(),
            })
        })
        .collect();
    aps.sort_by(|a, b| b.in_use.cmp(&a.in_use).then(b.signal.cmp(&a.signal)));
    let mut seen = std::collections::HashSet::new();
    aps.retain(|ap| seen.insert(ap.ssid.clone()));
    aps.truncate(MAX_APS);
    aps
}

pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let keep = max.saturating_sub(3);
    let mut out: String = text.chars().take(keep).collect();
    out.push_str("...");
    out
}

fn display_connection_name(name: &str) -> Option<String> {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    (!cleaned.is_empty() && cleaned != "--").then(|| truncate(&cleaned, 32))
}

/// Icon plus the active connection's display name, when one is connected.
pub fn summarize_connection(devices: &[Device]) -> (&'static str, Option<String>) {
    let relevant = |d: &&Device| d.kind == "wifi" || d.kind == "ethernet";
    let connected = |d: &&Device| d.state.starts_with("connected");
    let mut wired = false;
    let mut wired_name = None;
    let mut connecting = false;
    for d in devices.iter().filter(relevant) {
        if connected(&d) {
            let name = display_connection_name(&d.connection);
            if d.kind == "wifi" {
                return (ICON_WIFI, name);
            }
            if !wired {
                wired = true;
                wired_name = name;
            }
        } else if d.state.starts_with("connecting") {
            connecting = true;
        }
    }
    if wired {
        (ICON_WIRED, wired_name)
    } else if connecting {
        (ICON_CONNECTING, None)
    } else {
        (ICON_OFFLINE, None)
    }
}

pub fn summarize(devices: &[Device]) -> &'static str {
    summarize_connection(devices).0
}

fn nmcli(args: &[&str]) -> Option<String> {
    output_with_timeout(
        Command::new(DEFAULT_CONFIG.nmcli_cmd).args(args),
        READ_COMMAND_TIMEOUT,
    )
    .ok()
    .filter(|out| out.status.success())
    .and_then(|out| String::from_utf8(out.stdout).ok())
}

fn parse_wifi_radio_state(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "enabled" | "yes" | "on" => Some(true),
        "disabled" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn read_wifi_enabled() -> Option<bool> {
    parse_wifi_radio_state(&nmcli(&["-t", "radio", "wifi"])?)
}

fn wifi_interface(devices: Option<&[Device]>) -> Option<&str> {
    let devices = devices?;
    devices
        .iter()
        .find(|device| device.kind == "wifi" && device.state.starts_with("connected"))
        .or_else(|| {
            devices
                .iter()
                .find(|device| device.kind == "wifi" && device.state != "unavailable")
        })
        .map(|device| device.name.as_str())
}

fn sysfs_summary() -> &'static str {
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return ICON_OFFLINE;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == "lo" {
            continue;
        }
        let path = entry.path();
        let up = fs::read_to_string(path.join("operstate"))
            .map(|s| s.trim() == "up")
            .unwrap_or(false);
        if up {
            return if path.join("wireless").exists() {
                ICON_WIFI
            } else {
                ICON_WIRED
            };
        }
    }
    ICON_OFFLINE
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Volume {
    pub percent: u32,
    pub muted: bool,
}

pub fn parse_volume(volume_out: &str, mute_out: &str) -> Option<Volume> {
    let percent = volume_out
        .split_whitespace()
        .find_map(|t| t.strip_suffix('%')?.parse::<u32>().ok())?;
    let muted = mute_out.split_whitespace().any(|t| t == "yes");
    Some(Volume { percent, muted })
}

pub fn volume_icon(v: Volume) -> &'static str {
    if v.muted || v.percent == 0 {
        ICON_VOL_OFF
    } else if v.percent < 34 {
        ICON_VOL_LOW
    } else if v.percent < 67 {
        ICON_VOL_MID
    } else {
        ICON_VOL_HIGH
    }
}

fn pactl(args: &[&str]) -> Option<String> {
    output_with_timeout(
        Command::new(DEFAULT_CONFIG.pactl_cmd)
            .args(args)
            .env("LC_ALL", "C"),
        READ_COMMAND_TIMEOUT,
    )
    .ok()
    .filter(|out| out.status.success())
    .and_then(|out| String::from_utf8(out.stdout).ok())
}

fn read_pactl_level(get_volume: &str, get_mute: &str, object: &str) -> Option<Volume> {
    let (volume, mute) = thread::scope(|scope| {
        let volume = scope.spawn(|| pactl(&[get_volume, object]));
        let mute = scope.spawn(|| pactl(&[get_mute, object]));
        (
            volume.join().ok().flatten(),
            mute.join().ok().flatten().unwrap_or_default(),
        )
    });
    let volume = volume?;
    parse_volume(&volume, &mute)
}

pub fn read_volume() -> Option<Volume> {
    read_pactl_level("get-sink-volume", "get-sink-mute", "@DEFAULT_SINK@")
}

pub fn read_microphone() -> Option<Volume> {
    read_pactl_level("get-source-volume", "get-source-mute", "@DEFAULT_SOURCE@")
}

fn set_volume(percent: u32) -> bool {
    let arg = format!("{}%", percent.min(100));
    status_with_timeout(
        Command::new(DEFAULT_CONFIG.pactl_cmd).args(["set-sink-volume", "@DEFAULT_SINK@", &arg]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

fn set_microphone(percent: u32) -> bool {
    let arg = format!("{}%", percent.min(100));
    status_with_timeout(
        Command::new(DEFAULT_CONFIG.pactl_cmd).args([
            "set-source-volume",
            "@DEFAULT_SOURCE@",
            &arg,
        ]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

fn toggle_mute() -> bool {
    status_with_timeout(
        Command::new(DEFAULT_CONFIG.pactl_cmd).args(["set-sink-mute", "@DEFAULT_SINK@", "toggle"]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

fn toggle_microphone_mute() -> bool {
    status_with_timeout(
        Command::new(DEFAULT_CONFIG.pactl_cmd).args([
            "set-source-mute",
            "@DEFAULT_SOURCE@",
            "toggle",
        ]),
        ACTION_COMMAND_TIMEOUT,
    )
    .is_ok_and(|status| status.success())
}

fn slider_percent(x: i32, x0: i32, x1: i32) -> u32 {
    if x1 <= x0 {
        return 0;
    }
    let span = i64::from(x1 - x0);
    let pos = i64::from(x - x0).clamp(0, span);
    (pos * 100 / span) as u32
}

/// The Wi-Fi icon for the connected network's signal, 0 to 100.
fn wifi_strength_icon(signal: u32) -> &'static str {
    WIFI_LEVELS[(signal.min(100) / 26) as usize]
}

/// Signal of the network in use, from `nmcli -t -f IN-USE,SIGNAL`.
fn parse_active_signal(text: &str) -> Option<u32> {
    text.lines().find_map(|line| {
        let fields = split_terse(line);
        (fields.first()?.trim() == "*")
            .then(|| fields.get(1)?.trim().parse().ok())
            .flatten()
    })
}

fn active_wifi_signal() -> Option<u32> {
    parse_active_signal(&nmcli(&[
        "-t",
        "-f",
        "IN-USE,SIGNAL",
        "device",
        "wifi",
        "list",
        "--rescan",
        "no",
    ])?)
}

/// Which popup a status icon belongs to. Composite labels (icon glyph plus
/// text, for example `<volume icon> 50%` or `<wifi icon> Home Network`) keep
/// the same kind as their leading icon so the whole cell remains one click
/// target.
fn status_icon_kind(label: &str) -> Option<StatusIcon> {
    let network = [ICON_WIFI, ICON_WIRED, ICON_CONNECTING, ICON_OFFLINE];
    let volume = [ICON_VOL_OFF, ICON_VOL_LOW, ICON_VOL_MID, ICON_VOL_HIGH];
    if network.iter().any(|icon| label.starts_with(icon))
        || WIFI_LEVELS.iter().any(|icon| label.starts_with(icon))
    {
        Some(StatusIcon::Network)
    } else if volume.iter().any(|icon| label.starts_with(icon)) {
        Some(StatusIcon::Volume)
    } else if label.starts_with(BATTERY_FULL)
        || label.starts_with(BATTERY_CHARGING_FULL)
        || BATTERY_LEVELS.iter().any(|icon| label.starts_with(icon))
        || BATTERY_CHARGING.iter().any(|icon| label.starts_with(icon))
    {
        Some(StatusIcon::Battery)
    } else if label.starts_with(ICON_SCREEN) {
        Some(StatusIcon::Screen)
    } else if label.starts_with(ICON_POWER) {
        Some(StatusIcon::Power)
    } else {
        None
    }
}

/// The bar's network item: an icon only. The connection name is in the popup.
fn network_status_label() -> &'static str {
    let icon = match nmcli(&[
        "-t",
        "-f",
        "DEVICE,TYPE,STATE,CONNECTION",
        "device",
        "status",
    ]) {
        Some(text) => summarize_connection(&parse_devices(&text)).0,
        None => sysfs_summary(),
    };
    if icon == ICON_WIFI {
        active_wifi_signal().map_or(ICON_WIFI, wifi_strength_icon)
    } else {
        icon
    }
}

pub fn status_text() -> String {
    let mut text = network_status_label().to_owned();
    if let Some(volume) = read_volume() {
        text.push(STATUS_LABEL_SEP);
        text.push_str(volume_icon(volume));
    }
    // Brightness and screen-on time; present with or without a battery.
    text.push(STATUS_LABEL_SEP);
    text.push_str(ICON_SCREEN);
    if let Some(battery) = read_battery() {
        text.push(STATUS_LABEL_SEP);
        text.push_str(battery_icon(battery));
    }
    // The power button is last (the bar draws it right of the clock) and opens
    // (lock/reboot/shutdown) even without a battery.
    text.push(STATUS_LABEL_SEP);
    text.push_str(ICON_POWER);
    text
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Header,
    WifiHeader,
    PowerHeader,
    PowerButtons,
    VolumeHeader,
    MicrophoneHeader,
    BatteryHeader,
    /// Read-only screen-on time under the brightness slider.
    /// Monitor name at the top of the screen popup.
    ScreenHeader,
    /// Small capitals above a section of the screen popup.
    Label,
    /// Stepped text size slider.
    TextSlider,
    /// A row of buttons, one per choice.
    Chips,
    /// The monitors as they are arranged.
    Layout,
    KeepMode,
    RevertMode,
    Normal,
    Active,
    WifiAccessPoint,
    Dim,
    Action,
    VolumeSlider,
    MicrophoneSlider,
    BrightnessSlider,
    BatteryBar,
    BatteryEstimate,
    BatteryInfo,
    OutputHeader,
    Output,
    OutputActive,
    BluetoothHeader,
    BtDevice,
    BtDeviceActive,
    BtDeviceLowBattery,
    BluetoothScan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Power {
    Lock,
    Logout,
    Reboot,
    Shutdown,
}

impl Power {
    const ALL: [Power; 4] = [Power::Lock, Power::Logout, Power::Reboot, Power::Shutdown];

    fn label(self) -> &'static str {
        match self {
            Power::Lock => "Lock",
            Power::Logout => "Log out",
            Power::Reboot => "Reboot",
            Power::Shutdown => "Shut down",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Power::Lock => "\u{f023}",
            Power::Logout => "\u{f08b}",
            Power::Reboot => "\u{f021}",
            Power::Shutdown => "\u{f0425}",
        }
    }

    fn destructive(self) -> bool {
        !matches!(self, Power::Lock)
    }
}

/// Path to this executable for spawning the native locker. After a
/// package upgrade the running process may point at a replaced file
/// (`/proc/self/exe` ends in " (deleted)"); strip that suffix so the
/// installed path is exec'd instead (same trick as the WM restart path).
fn native_lock_exe() -> std::path::PathBuf {
    let exe =
        std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("/proc/self/exe"));
    match exe.to_string_lossy().strip_suffix(" (deleted)") {
        Some(path) => std::path::PathBuf::from(path),
        None => exe,
    }
}

fn run_power(action: Power) -> Result<()> {
    if action == Power::Lock {
        // Empty lock_cmd: the built-in locker (`rwm --lock`). A named
        // program replaces it (e.g. "i3lock"). Stderr stays inherited so a
        // locker that fails to start (missing binary, broken shim) leaves
        // a visible trace in the session log instead of failing silently.
        let mut cmd = if DEFAULT_CONFIG.lock_cmd.is_empty() {
            let mut cmd = Command::new(native_lock_exe());
            cmd.arg("--lock");
            cmd
        } else {
            Command::new(DEFAULT_CONFIG.lock_cmd)
        };
        return cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .map(reap_in_background)
            .map_err(|err| anyhow!("could not start locker: {err}"));
    }

    let mut cmd = match action {
        Power::Lock => return Err(anyhow!("lock is started before this point")),
        Power::Logout => {
            let mut cmd = Command::new(DEFAULT_CONFIG.loginctl_cmd);
            match std::env::var("XDG_SESSION_ID") {
                Ok(id) if !id.is_empty() => cmd.args(["terminate-session", &id]),
                _ => {
                    let user = std::env::var("USER").unwrap_or_default();
                    if user.is_empty() {
                        return Err(anyhow!(
                            "USER is not set; cannot determine which session to log out"
                        ));
                    }
                    cmd.args(["terminate-user", &user])
                }
            };
            cmd
        }
        Power::Reboot => {
            let mut cmd = Command::new(DEFAULT_CONFIG.systemctl_cmd);
            cmd.arg("reboot");
            cmd
        }
        Power::Shutdown => {
            let mut cmd = Command::new(DEFAULT_CONFIG.systemctl_cmd);
            cmd.arg("poweroff");
            cmd
        }
    };
    let status = status_with_timeout(&mut cmd, ACTION_COMMAND_TIMEOUT)
        .map_err(|err| anyhow!("{} did not complete: {err}", action.label()))?;
    if status.success() {
        Ok(())
    } else {
        Err(anyhow!("{} failed with status {status}", action.label()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PopupAction {
    EditConnections,
    ToggleWifi(bool),
    ConnectWifi(String),
    DisconnectWifi {
        device: Option<String>,
        ssid: String,
    },
    Power(Power),
    SetOutput(String),
    SetScale(u32),
    SetTextScale(u32),
    SelectOutput(String),
    /// `(output, mode, mode to go back to)`.
    SetMode(String, String, String),
    KeepMode,
    BluetoothToggle(bool),
    BluetoothScan,
    BluetoothDevice(String),
    BluetoothForget(String),
    Refresh,
}

fn wifi_action_for_row(
    row: &Line,
    access_points: &[AccessPoint],
    devices: Option<&[Device]>,
) -> Option<PopupAction> {
    if !matches!(row.kind, Kind::WifiAccessPoint | Kind::Active) {
        return None;
    }
    let ap = access_points.iter().find(|ap| ap.ssid == row.text)?;
    if ap.in_use {
        Some(PopupAction::DisconnectWifi {
            device: wifi_interface(devices).map(str::to_owned),
            ssid: ap.ssid.clone(),
        })
    } else {
        Some(PopupAction::ConnectWifi(ap.ssid.clone()))
    }
}

fn checked_command(program: &str, args: &[&str]) -> Result<()> {
    let status = status_with_timeout(Command::new(program).args(args), ACTION_COMMAND_TIMEOUT)
        .map_err(|err| anyhow!("{program} did not complete: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(anyhow!("{program} exited with status {status}"))
    }
}

/// Transfer a fire-and-forget child to the process-wide child reaper. A
/// dropped `Child` alone is not waited, so every detached helper must pass
/// through this function.
pub(crate) fn reap_in_background(child: Child) {
    crate::children::reap(child);
}

fn start_wifi_rescan() {
    if let Ok(child) = Command::new(DEFAULT_CONFIG.nmcli_cmd)
        .args(["device", "wifi", "rescan"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        reap_in_background(child);
    }
}

fn run_wifi_toggle(enabled: bool) -> Result<()> {
    checked_command(
        DEFAULT_CONFIG.nmcli_cmd,
        &["radio", "wifi", if enabled { "on" } else { "off" }],
    )
}

fn run_wifi_disconnect(device: Option<&str>, ssid: &str) -> Result<()> {
    if let Some(device) = device {
        checked_command(DEFAULT_CONFIG.nmcli_cmd, &["device", "disconnect", device])
    } else {
        checked_command(
            DEFAULT_CONFIG.nmcli_cmd,
            &["connection", "down", "id", ssid],
        )
    }
}

fn try_wifi_connect(ssid: &str) -> Result<bool> {
    match status_with_timeout(
        Command::new(DEFAULT_CONFIG.nmcli_cmd).args(["device", "wifi", "connect", ssid]),
        ACTION_COMMAND_TIMEOUT,
    ) {
        Ok(status) => Ok(status.success()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Err(anyhow!(
            "nmcli is not installed; Wi-Fi controls require NetworkManager"
        )),
        Err(err) if err.kind() == io::ErrorKind::TimedOut => Err(anyhow!(
            "NetworkManager did not respond before the Wi-Fi connection timed out"
        )),
        Err(err) => Err(anyhow!("could not run nmcli: {err}")),
    }
}

fn saved_profile_exists(ssid: &str) -> bool {
    nmcli(&["-t", "-f", "NAME", "connection", "show"]).is_some_and(|text| {
        text.lines()
            .any(|line| split_terse(line).first().map(String::as_str) == Some(ssid))
    })
}

fn connect_with_password(ssid: &str, password: &[u8]) -> Result<()> {
    let existed = saved_profile_exists(ssid);
    let mut child = Command::new(DEFAULT_CONFIG.nmcli_cmd)
        .args(["--ask", "device", "wifi", "connect", ssid])
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                anyhow!("nmcli is not installed; Wi-Fi controls require NetworkManager")
            } else {
                anyhow!("could not start nmcli: {err}")
            }
        })?;
    if let Some(mut stdin) = child.stdin.take() {
        crate::util::discard_logged(stdin.write_all(password), "write Wi-Fi password to nmcli");
        crate::util::discard_logged(stdin.write_all(b"\n"), "terminate Wi-Fi password write");
    }
    let deadline = Instant::now() + PASSWORD_CONNECT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                crate::util::discard_logged(stop_child(&mut child), "stop nmcli helper child");
                return Err(anyhow!("connecting to {ssid} timed out"));
            }
            Err(err) => {
                crate::util::discard_logged(stop_child(&mut child), "stop nmcli helper child");
                return Err(anyhow!("could not wait for nmcli: {err}"));
            }
        }
    };
    if status.success() {
        return Ok(());
    }
    if !existed {
        let _ = checked_command(
            DEFAULT_CONFIG.nmcli_cmd,
            &["connection", "delete", "id", ssid],
        );
    }
    Err(anyhow!("could not connect to {ssid}; check the password"))
}

pub(crate) fn report_action_error(action: &str, error: anyhow::Error) {
    let message = error.to_string();
    match Command::new(DEFAULT_CONFIG.notify_cmd)
        .args(["-a", "rwm", action, message.as_str()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => reap_in_background(child),
        Err(_) => eprintln!("rwm: {action}: {message}"),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Panel {
    vol: Option<Volume>,
    mic: Option<Volume>,
    bright: Option<u32>,
    battery: Option<Battery>,
    wifi_enabled: Option<bool>,
    screen_on: Option<u64>,
    /// UI scale in percent; `None` when `RWM_DPI` fixes it.
    scale: Option<u32>,
    /// Text size in percent.
    text: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Volume,
    Microphone,
    Brightness,
    Text,
}

fn slider_target(kind: Kind) -> Option<Target> {
    match kind {
        Kind::VolumeHeader | Kind::VolumeSlider => Some(Target::Volume),
        Kind::MicrophoneHeader | Kind::MicrophoneSlider => Some(Target::Microphone),
        Kind::BrightnessSlider => Some(Target::Brightness),
        Kind::TextSlider => Some(Target::Text),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    icon: &'static str,
    text: String,
    detail: String,
    kind: Kind,
    id: String,
    /// The buttons of a `Chips` row, laid out in `columns` equal cells.
    chips: Vec<Chip>,
    columns: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Chip {
    label: String,
    active: bool,
    action: PopupAction,
    /// Where a `Layout` box sits on the desktop.
    area: Option<(i32, i32, u32, u32)>,
}

fn line(kind: Kind, icon: &'static str, text: impl Into<String>) -> Line {
    Line {
        icon,
        text: text.into(),
        detail: String::new(),
        kind,
        id: String::new(),
        chips: Vec::new(),
        columns: 1,
    }
}

fn line_detail(
    kind: Kind,
    icon: &'static str,
    text: impl Into<String>,
    detail: impl Into<String>,
) -> Line {
    Line {
        detail: detail.into(),
        ..line(kind, icon, text)
    }
}

fn volume_detail(v: Volume) -> String {
    if v.muted {
        format!("{}% \u{b7} Muted", v.percent)
    } else {
        format!("{}%", v.percent)
    }
}

fn microphone_detail(v: Volume) -> String {
    if v.muted {
        format!("{}% \u{b7} Muted", v.percent)
    } else {
        format!("{}%", v.percent)
    }
}

fn brightness_detail(percent: u32) -> String {
    format!("{percent}%")
}

pub fn microphone_icon(v: Volume) -> &'static str {
    if v.muted || v.percent == 0 {
        ICON_MIC_OFF
    } else {
        ICON_MIC
    }
}

fn live_icon(l: &Line, panel: &Panel) -> &'static str {
    match l.kind {
        Kind::VolumeHeader => panel.vol.map_or(l.icon, volume_icon),
        Kind::MicrophoneHeader => panel.mic.map_or(l.icon, microphone_icon),
        Kind::BatteryHeader => panel.battery.map_or(l.icon, battery_icon),
        _ => l.icon,
    }
}

fn live_detail<'a>(l: &'a Line, panel: &Panel) -> Cow<'a, str> {
    match l.kind {
        Kind::VolumeHeader => panel
            .vol
            .map(volume_detail)
            .map_or(Cow::Borrowed(l.detail.as_str()), Cow::Owned),
        Kind::MicrophoneHeader => panel
            .mic
            .map(microphone_detail)
            .map_or(Cow::Borrowed(l.detail.as_str()), Cow::Owned),
        Kind::BatteryHeader => panel
            .battery
            .map(battery_detail)
            .map_or(Cow::Borrowed(l.detail.as_str()), Cow::Owned),
        _ => Cow::Borrowed(&l.detail),
    }
}

fn live_text<'a>(l: &'a Line, panel: &Panel) -> Cow<'a, str> {
    match l.kind {
        Kind::BatteryEstimate => panel
            .battery
            .map(battery_estimate)
            .map_or(Cow::Borrowed(l.text.as_str()), Cow::Owned),
        _ => Cow::Borrowed(l.text.as_str()),
    }
}

fn reserved_detail(l: &Line) -> &str {
    match l.kind {
        Kind::VolumeHeader | Kind::MicrophoneHeader => "100% \u{b7} Muted",
        Kind::BatteryHeader => "100% \u{b7} Not charging",
        _ => &l.detail,
    }
}

fn reserved_text(l: &Line) -> &str {
    match l.kind {
        Kind::BatteryEstimate => BATTERY_ESTIMATE_RESERVED,
        _ => &l.text,
    }
}

fn short_state(state: &str) -> &str {
    state.split(' ').next().unwrap_or(state)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopupMode {
    Network,
    Volume,
    /// Brightness, battery and the power/session buttons.
    System,
    /// Brightness and screen-on time.
    Screen,
    /// Power and session buttons only (opened by the power button).
    Power,
}

mod cmd;
mod popup;
mod query;

#[cfg(test)]
use self::query::battery_capacity_uwh;
use self::query::{battery_detail, set_brightness, BATTERY_ESTIMATE_RESERVED};
pub use self::query::{
    battery_estimate, battery_health_percent, battery_health_text, battery_icon, battery_size_text,
    parse_battery, parse_battery_with_estimates, parse_brightness, read_battery, read_brightness,
    Battery,
};

pub use self::cmd::output_with_timeout;
use self::cmd::{status_with_timeout, stop_child};

pub(crate) use self::popup::accent_frame;
#[cfg(test)]
pub(crate) use self::popup::{bt_battery_is_low, draw_bordered_box};
pub use self::popup::{parse_cli, run, status_label_foreground, status_label_kind, StatusIcon};

#[cfg(test)]
#[path = "process_tests.rs"]
mod process_tests;
