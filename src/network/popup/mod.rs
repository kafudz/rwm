//! Popup UI for the network/volume/battery/bluetooth popups: panel
//! rendering, hit-testing and the modal event loops. Split from
//! `network.rs`; the data layer (nmcli/pactl/sysfs parsing) stays there.

use super::*;

fn push_volume(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(v) = panel.vol {
        lines.push(line_detail(
            Kind::VolumeHeader,
            volume_icon(v),
            "Volume",
            volume_detail(v),
        ));
        lines.push(line(Kind::VolumeSlider, "", ""));
    }
}

fn push_microphone(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(v) = panel.mic {
        lines.push(line_detail(
            Kind::MicrophoneHeader,
            microphone_icon(v),
            "Microphone",
            microphone_detail(v),
        ));
        lines.push(line(Kind::MicrophoneSlider, "", ""));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Output {
    id: String,
    label: String,
    headphones: bool,
    active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SinkPort {
    name: String,
    description: String,
    available: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SinkInfo {
    name: String,
    description: String,
    ports: Vec<SinkPort>,
    active_port: Option<String>,
}

fn parse_sinks(text: &str) -> Vec<SinkInfo> {
    let mut sinks: Vec<SinkInfo> = Vec::new();
    let mut in_ports = false;
    for raw in text.lines() {
        let l = raw.trim();
        if l.starts_with("Sink #") {
            sinks.push(SinkInfo::default());
            in_ports = false;
            continue;
        }
        let Some(sink) = sinks.last_mut() else {
            continue;
        };
        if let Some(v) = l.strip_prefix("Name: ") {
            sink.name = v.trim().to_owned();
        } else if let Some(v) = l.strip_prefix("Description: ") {
            sink.description = v.trim().to_owned();
        } else if l == "Ports:" {
            in_ports = true;
        } else if let Some(v) = l.strip_prefix("Active Port: ") {
            sink.active_port = Some(v.trim().to_owned());
            in_ports = false;
        } else if in_ports {
            if let Some((name, rest)) = l.split_once(": ") {
                let description = rest.split(" (type:").next().unwrap_or(rest).trim();
                sink.ports.push(SinkPort {
                    name: name.trim().to_owned(),
                    description: description.to_owned(),
                    available: !rest.contains("not available"),
                });
            } else {
                in_ports = false;
            }
        }
    }
    sinks.retain(|s| !s.name.is_empty());
    sinks
}

fn compact_words(text: &str, max_words: usize, max_chars: usize) -> String {
    let short: String = text
        .split_whitespace()
        .take(max_words)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect();
    let mut chars = short.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => short,
    }
}

fn compact_output_label(name: &str, description: &str) -> String {
    let description = description
        .trim()
        .trim_start_matches("[Out] ")
        .trim_start_matches("[In] ");
    if !description.is_empty() && description.chars().count() <= 16 {
        return description.to_owned();
    }
    let stem = name.strip_suffix("__sink").unwrap_or(name);
    let raw = stem
        .rsplit_once("__")
        .map_or(stem, |(_, value)| value)
        .rsplit('.')
        .next()
        .unwrap_or(stem)
        .replace(['_', '-'], " ");
    let mut words: Vec<&str> = raw.split_whitespace().collect();
    if words
        .first()
        .is_some_and(|w| w.eq_ignore_ascii_case("analog"))
    {
        words.remove(0);
    }
    let label = compact_words(&words.join(" "), 2, 14);
    if label.is_empty() || label.chars().all(|c| c.is_ascii_digit()) {
        let fallback = compact_words(description, 2, 14);
        if !fallback.is_empty() {
            return fallback;
        }
    }
    if label.is_empty() {
        "Output".to_owned()
    } else {
        label
    }
}

fn looks_like_headphones(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    [
        "headphone",
        "headset",
        "earphone",
        "earbud",
        "bluez",
        "a2dp",
    ]
    .iter()
    .any(|k| t.contains(k))
}

fn build_outputs(sinks: &[SinkInfo], default_sink: &str) -> Vec<Output> {
    if let Some(sink) = sinks.iter().find(|s| s.name == default_sink) {
        let usable: Vec<&SinkPort> = sink
            .ports
            .iter()
            .filter(|p| p.available || sink.active_port.as_deref() == Some(p.name.as_str()))
            .collect();
        if usable.len() >= 2 {
            return usable
                .into_iter()
                .map(|p| Output {
                    id: format!("port:{}\t{}", sink.name, p.name),
                    label: compact_output_label(&p.name, &p.description),
                    headphones: looks_like_headphones(&format!("{} {}", p.name, p.description)),
                    active: sink.active_port.as_deref() == Some(p.name.as_str()),
                })
                .collect();
        }
    }
    sinks
        .iter()
        .map(|s| Output {
            id: format!("sink:{}", s.name),
            label: compact_output_label(&s.name, &s.description),
            headphones: looks_like_headphones(&format!("{} {}", s.name, s.description)),
            active: s.name == default_sink,
        })
        .collect()
}

fn read_outputs() -> Vec<Output> {
    let Some(text) = pactl(&["list", "sinks"]) else {
        return Vec::new();
    };
    let default_sink = pactl(&["get-default-sink"]).unwrap_or_default();
    build_outputs(&parse_sinks(&text), default_sink.trim())
}

fn push_outputs(lines: &mut Vec<Line>, outputs: &[Output]) {
    if outputs.is_empty() {
        return;
    }
    let headphones_active = outputs.iter().any(|o| o.active && o.headphones);
    lines.push(line_detail(
        Kind::OutputHeader,
        if headphones_active {
            ICON_HEADPHONES
        } else {
            ICON_SPEAKER
        },
        "Output",
        if headphones_active { "Headphones" } else { "" },
    ));
    for o in outputs {
        let (kind, icon) = (
            if o.active {
                Kind::OutputActive
            } else {
                Kind::Output
            },
            if o.headphones {
                ICON_HEADPHONES
            } else {
                ICON_SPEAKER
            },
        );
        let mut l = line(kind, icon, o.label.clone());
        l.id = o.id.clone();
        lines.push(l);
    }
}

fn run_set_output(id: &str) -> Result<()> {
    if let Some(rest) = id.strip_prefix("port:") {
        let (sink, port) = rest
            .split_once('\t')
            .ok_or_else(|| anyhow!("malformed output id"))?;
        return checked_command(DEFAULT_CONFIG.pactl_cmd, &["set-sink-port", sink, port]);
    }
    let sink = id
        .strip_prefix("sink:")
        .ok_or_else(|| anyhow!("malformed output id"))?;
    checked_command(DEFAULT_CONFIG.pactl_cmd, &["set-default-sink", sink])?;
    if let Some(list) = pactl(&["list", "short", "sink-inputs"]) {
        for input in list.lines().filter_map(|l| l.split_whitespace().next()) {
            let _ = checked_command(DEFAULT_CONFIG.pactl_cmd, &["move-sink-input", input, sink]);
        }
    }
    Ok(())
}

fn push_brightness(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(p) = panel.bright {
        lines.push(line_detail(
            Kind::BrightnessHeader,
            ICON_BRIGHT,
            "Brightness",
            brightness_detail(p),
        ));
        lines.push(line(Kind::BrightnessSlider, "", ""));
    }
    if let Some(seconds) = panel.screen_on {
        lines.push(line_detail(
            Kind::ScreenTime,
            ICON_SCREEN,
            "Screen on",
            crate::screen_time::format(seconds),
        ));
    }
}

fn push_scale(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(percent) = panel.scale {
        lines.push(line_detail(
            Kind::ScaleHeader,
            ICON_SCREEN,
            "UI scale",
            format!("{percent}%"),
        ));
        lines.push(line(Kind::ScaleSlider, "", ""));
    }
}

/// The resolution list for `output`. Each row's id is `output\tmode`.
fn mode_lines(output: &crate::display::Output) -> Vec<Line> {
    let mut lines = vec![line_detail(
        Kind::OutputHeader,
        ICON_SCREEN,
        "Resolution",
        output.name.clone(),
    )];
    for mode in output.offered_modes() {
        let kind = if output.current.as_deref() == Some(mode) {
            Kind::ModeActive
        } else {
            Kind::Mode
        };
        let icon = if kind == Kind::ModeActive {
            ICON_CHECK
        } else {
            " " // keeps the text aligned with the ticked row
        };
        let mut row = line(kind, icon, mode);
        row.id = format!("{}\t{mode}", output.name);
        lines.push(row);
    }
    lines
}

fn push_battery(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(b) = panel.battery {
        lines.push(line_detail(
            Kind::BatteryHeader,
            battery_icon(b),
            "Battery",
            battery_detail(b),
        ));
        lines.push(line(Kind::BatteryBar, "", ""));
        lines.push(line(Kind::BatteryEstimate, "", battery_estimate(b)));
        lines.push(line(Kind::BatteryInfo, "", battery_size_text(b)));
        lines.push(line(Kind::BatteryInfo, "", battery_health_text(b)));
    }
}

fn push_power(lines: &mut Vec<Line>) {
    lines.push(line(Kind::PowerHeader, ICON_POWER, "Power"));
    lines.push(line(Kind::PowerButtons, "", ""));
}

fn push_network(
    lines: &mut Vec<Line>,
    devices: Option<&[Device]>,
    aps: &[AccessPoint],
    panel: Panel,
) {
    lines.push(line(Kind::Header, ICON_GLOBE, "Network"));
    match devices {
        None => lines.push(line(
            Kind::Dim,
            "",
            "nmcli (NetworkManager) is not available",
        )),
        Some(devices) => {
            let mut any = false;
            for d in devices {
                let connected = d.state.starts_with("connected");
                if !connected && !d.state.starts_with("connecting") {
                    continue;
                }
                let named = !d.connection.is_empty() && d.connection != "--";
                let what = if connected && named {
                    d.connection.clone()
                } else {
                    short_state(&d.state).to_owned()
                };
                lines.push(line(
                    Kind::Normal,
                    "",
                    format!("{} \u{b7} {}", d.name, what),
                ));
                any = true;
            }
            if !any {
                lines.push(line(Kind::Dim, "", "Not connected"));
            }
        }
    }

    let (wifi_icon, wifi_detail) = match panel.wifi_enabled {
        Some(true) => (
            ICON_WIFI,
            format!(
                "On \u{b7} {} {} \u{b7} click to disable",
                aps.len(),
                if aps.len() == 1 {
                    "network"
                } else {
                    "networks"
                }
            ),
        ),
        Some(false) => (ICON_OFFLINE, "Off \u{b7} click to enable".to_owned()),
        None => (ICON_WIFI, format!("{} networks", aps.len())),
    };
    lines.push(line_detail(
        Kind::WifiHeader,
        wifi_icon,
        "Wi-Fi",
        wifi_detail,
    ));
    if panel.wifi_enabled == Some(false) {
        lines.push(line(Kind::Dim, "", "Wi-Fi is disabled"));
    } else if aps.is_empty() {
        let message = if devices.is_some() {
            "No Wi-Fi networks found"
        } else {
            "Wi-Fi scan unavailable"
        };
        lines.push(line(Kind::Dim, "", message));
    } else {
        for ap in aps {
            let open = ap.security.is_empty() || ap.security == "--";
            let (kind, icon, action) = if ap.in_use {
                (Kind::Active, ICON_CHECK, "Disconnect")
            } else if open {
                (Kind::WifiAccessPoint, ICON_UNLOCK, "Connect")
            } else {
                (Kind::WifiAccessPoint, ICON_LOCK, "Connect")
            };
            lines.push(line_detail(
                kind,
                icon,
                ap.ssid.clone(),
                format!("{action} \u{b7} {}%", ap.signal),
            ));
        }
    }

    lines.push(line(Kind::Header, ICON_COG, "Options"));
    lines.push(line(Kind::Action, "", "Edit connections"));
}

fn build_popup(
    mode: PopupMode,
    devices: Option<&[Device]>,
    aps: &[AccessPoint],
    panel: Panel,
    outputs: &[Output],
    bluetooth: Option<&BtState>,
    pending: Option<&PendingOp>,
) -> Vec<Line> {
    let mut lines = Vec::new();
    match mode {
        PopupMode::Network => {
            push_network(&mut lines, devices, aps, panel);
            // Bluetooth sits below Wi-Fi and the connection options.
            lines.extend(build_bluetooth_lines(bluetooth, pending));
        }
        PopupMode::Volume => {
            push_volume(&mut lines, panel);
            push_microphone(&mut lines, panel);
            push_outputs(&mut lines, outputs);
            if lines.is_empty() {
                lines.push(line(Kind::Dim, "", "Volume control unavailable (pactl)"));
            }
        }
        PopupMode::System => {
            push_battery(&mut lines, panel);
            if lines.is_empty() {
                lines.push(line(Kind::Dim, "", "No battery found"));
            }
        }
        PopupMode::Screen => {
            push_brightness(&mut lines, panel);
            push_scale(&mut lines, panel);
            if lines.is_empty() {
                lines.push(line(Kind::Dim, "", "Brightness control unavailable"));
            }
        }
        PopupMode::Power => {
            push_power(&mut lines);
        }
    }
    lines
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusIcon {
    Network,
    Volume,
    Battery,
    Screen,
    Bluetooth,
    Power,
}

/// Accent labels that communicate network state without changing the label's
/// click target or measured geometry.
pub fn status_label_foreground(label: &str, default: u32) -> u32 {
    match label {
        "OFF" | crate::network::ICON_OFFLINE => 0xff5f5f,
        "WAIT" | crate::network::ICON_CONNECTING => 0xffd75f,
        "MUTE" => 0x808080,
        _ if label.starts_with(crate::network::ICON_OFFLINE) => 0xff5f5f,
        _ if label.starts_with(crate::network::ICON_CONNECTING) => 0xffd75f,
        _ if label.starts_with(crate::network::ICON_VOL_OFF) => 0x808080,
        _ => default,
    }
}

/// Map each textual status control to the same logical popup it opened when
/// represented by an icon. `BT` is retained for compatibility with the
/// keyboard-launched Bluetooth popup, although Bluetooth is not shown in the bar.
pub fn status_label_kind(label: &str) -> Option<StatusIcon> {
    match label {
        "NET" | "WIFI" | "LAN" | "WAIT" | "OFF" => Some(StatusIcon::Network),
        "VOL" | "MUTE" => Some(StatusIcon::Volume),
        "PWR" => Some(StatusIcon::Battery),
        "BT" => Some(StatusIcon::Bluetooth),
        _ => super::status_icon_kind(label),
    }
}

/// X surface shared by every popup draw/loop entry point: the connection,
/// its GC, the font and the root depth. The popup window itself is passed
/// separately (the password prompt creates its window after this).
pub(super) struct PopupSurface<'a> {
    pub(super) conn: &'a RustConnection,
    pub(super) gc: Gcontext,
    pub(super) font: &'a FontSet,
    pub(super) root_depth: u8,
}

mod cli;
mod loops;
mod render;

pub use self::cli::{parse_cli, run};
#[cfg(test)]
pub(crate) use self::loops::bt_battery_is_low;
use self::loops::build_bluetooth_lines;
#[cfg(test)]
pub(crate) use self::render::draw_bordered_box;
use self::render::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_sections_are_mode_scoped() {
        let panel = Panel {
            vol: None,
            mic: None,
            bright: Some(50),
            battery: parse_battery("73", "Discharging"),
            wifi_enabled: None,
            screen_on: Some(3600),
            scale: Some(125),
        };
        let power = build_popup(PopupMode::Power, None, &[], panel, &[], None, None);
        assert!(power.iter().all(|line| !matches!(
            line.kind,
            Kind::BrightnessHeader
                | Kind::BrightnessSlider
                | Kind::BatteryHeader
                | Kind::BatteryBar
                | Kind::BatteryEstimate
                | Kind::BatteryInfo
        )));
        assert!(power.iter().any(|line| line.kind == Kind::PowerHeader));
        assert!(power.iter().any(|line| line.kind == Kind::PowerButtons));

        let system = build_popup(PopupMode::System, None, &[], panel, &[], None, None);
        assert!(system.iter().all(|line| !matches!(
            line.kind,
            Kind::BrightnessHeader | Kind::BrightnessSlider | Kind::ScreenTime
        )));
        let screen = build_popup(PopupMode::Screen, None, &[], panel, &[], None, None);
        for kind in [
            Kind::BrightnessHeader,
            Kind::BrightnessSlider,
            Kind::ScreenTime,
            Kind::ScaleSlider,
        ] {
            assert!(screen.iter().any(|line| line.kind == kind));
        }
        assert!(screen.iter().all(|line| line.kind != Kind::BatteryHeader));
        assert!(system.iter().any(|line| line.kind == Kind::BatteryHeader));
        assert!(system
            .iter()
            .all(|line| !matches!(line.kind, Kind::PowerHeader | Kind::PowerButtons)));
    }
}
