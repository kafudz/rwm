//! UI scale and monitor resolution, as chosen in the screen popup.

use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Root property a popup sets to ask the window manager to restart in place.
pub const RESTART_PROPERTY: &[u8] = b"_RWM_RESTART";

/// UI scale choices, in percent.
pub const SCALE_MIN: u32 = 100;
pub const SCALE_MAX: u32 = 200;
pub const SCALE_STEP: u32 = 25;

/// Most resolutions listed in the popup.
const MODE_LIMIT: usize = 6;

/// Text size choices, in percent of the normal size.
pub const TEXT_SCALES: [u32; 6] = [75, 100, 125, 150, 175, 200];

/// The nearest offered scale to `percent`.
pub fn snap_scale(percent: u32) -> u32 {
    let clamped = percent.clamp(SCALE_MIN, SCALE_MAX);
    (clamped + SCALE_STEP / 2) / SCALE_STEP * SCALE_STEP
}

fn config_file(name: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("rwm").join(name))
}

fn save(name: &str, contents: &str) -> std::io::Result<()> {
    let path = config_file(name).ok_or_else(|| std::io::Error::other("no HOME directory"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, contents)
}

fn load(name: &str) -> Option<String> {
    std::fs::read_to_string(config_file(name)?).ok()
}

/// The scale picked in the popup, if the user ever picked one.
pub fn saved_scale() -> Option<u32> {
    parse_scale(&load("ui-scale")?)
}

fn parse_scale(text: &str) -> Option<u32> {
    let percent = text.trim().parse().ok()?;
    (SCALE_MIN..=SCALE_MAX)
        .contains(&percent)
        .then(|| snap_scale(percent))
}

pub fn save_scale(percent: u32) -> std::io::Result<()> {
    save("ui-scale", &format!("{}\n", snap_scale(percent)))
}

/// The text size picked in the screen popup.
pub fn saved_text_scale() -> Option<u32> {
    let percent = load("text-scale")?.trim().parse().ok()?;
    TEXT_SCALES.contains(&percent).then_some(percent)
}

pub fn save_text_scale(percent: u32) -> std::io::Result<()> {
    save("text-scale", &format!("{percent}\n"))
}

/// A button-sized name for a resolution: `4K`, `1080p`, or the size itself.
pub fn short_mode(mode: &str) -> String {
    let size = mode.trim_end_matches('i').split_once('x');
    let Some((w, h)) =
        size.and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
    else {
        return mode.to_owned();
    };
    match (w, h) {
        (6016, 3384) => "6K".to_owned(),
        (5120, 2880) => "5K".to_owned(),
        (3840, 2160) => "4K".to_owned(),
        // Widescreen sizes are known by their height.
        _ if (u64::from(w) * 9).abs_diff(u64::from(h) * 16) < u64::from(h) / 4 => {
            format!("{h}p")
        }
        _ => format!("{w}\u{d7}{h}"),
    }
}

/// A connected monitor and the resolutions it reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub name: String,
    pub primary: bool,
    /// Position on the X screen; `None` while the output is switched off.
    pub origin: Option<(i32, i32)>,
    pub size: Option<(u32, u32)>,
    pub current: Option<String>,
    pub modes: Vec<String>,
}

/// Parse `xrandr --query`.
pub fn parse_outputs(text: &str) -> Vec<Output> {
    let mut outputs: Vec<Output> = Vec::new();
    let mut connected = false;
    for line in text.lines() {
        if !line.starts_with(char::is_whitespace) {
            let mut words = line.split_whitespace();
            let name = words.next().unwrap_or_default();
            connected = words.next() == Some("connected");
            if connected {
                let rest: Vec<&str> = words.collect();
                outputs.push(Output {
                    name: name.to_owned(),
                    primary: rest.first() == Some(&"primary"),
                    origin: rest
                        .iter()
                        .find_map(|word| parse_geometry(word))
                        .map(|g| g.0),
                    size: rest
                        .iter()
                        .find_map(|word| parse_geometry(word))
                        .map(|g| g.1),
                    current: None,
                    modes: Vec::new(),
                });
            }
            continue;
        }
        if !connected {
            continue;
        }
        let Some(output) = outputs.last_mut() else {
            continue;
        };
        let mut words = line.split_whitespace();
        let Some(mode) = words.next().filter(|mode| is_mode(mode)) else {
            continue;
        };
        if words.any(|rate| rate.contains('*')) {
            output.current = Some(mode.to_owned());
        }
        if !output.modes.iter().any(|known| known == mode) {
            output.modes.push(mode.to_owned());
        }
    }
    outputs
}

/// `1920x1080` or `1920x1080i`.
fn is_mode(word: &str) -> bool {
    word.strip_suffix('i')
        .unwrap_or(word)
        .split_once('x')
        .is_some_and(|(w, h)| w.parse::<u16>().is_ok() && h.parse::<u16>().is_ok())
}

/// Offset and size from a geometry such as `1920x1080+1920+0`.
fn parse_geometry(word: &str) -> Option<((i32, i32), (u32, u32))> {
    let (size, offset) = word.split_once('+')?;
    let (w, h) = size.split_once('x')?;
    let (x, y) = offset.split_once('+')?;
    Some((
        (x.parse().ok()?, y.parse().ok()?),
        (w.parse().ok()?, h.parse().ok()?),
    ))
}

/// The output showing the monitor at `origin`, else the primary one.
pub fn output_at(outputs: &[Output], origin: (i32, i32)) -> Option<&Output> {
    outputs
        .iter()
        .find(|output| output.origin == Some(origin))
        .or_else(|| outputs.iter().find(|output| output.primary))
        .or_else(|| outputs.first())
}

impl Output {
    /// The resolutions to offer: the largest few, always with the current one.
    pub fn offered_modes(&self) -> Vec<&str> {
        let mut modes: Vec<&str> = self
            .modes
            .iter()
            .take(MODE_LIMIT)
            .map(String::as_str)
            .collect();
        if let Some(current) = self.current.as_deref() {
            if !modes.contains(&current) {
                modes.pop();
                modes.push(current);
            }
        }
        modes
    }
}

pub fn read_outputs() -> Vec<Output> {
    Command::new("xrandr")
        .arg("--query")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| parse_outputs(&String::from_utf8_lossy(&out.stdout)))
        .unwrap_or_default()
}

pub fn set_mode(output: &str, mode: &str) -> bool {
    Command::new("xrandr")
        .args(["--output", output, "--mode", mode])
        .stdin(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Remember a resolution the user confirmed, one line per output.
pub fn save_mode(output: &str, mode: &str) -> std::io::Result<()> {
    let old = load("resolutions").unwrap_or_default();
    save("resolutions", &with_mode(&old, output, mode))
}

fn with_mode(saved: &str, output: &str, mode: &str) -> String {
    let mut lines: String = saved
        .lines()
        .filter(|line| line.split_whitespace().next() != Some(output))
        .map(|line| format!("{line}\n"))
        .collect();
    lines.push_str(&format!("{output} {mode}\n"));
    lines
}

/// Restore confirmed resolutions at startup. An output that is gone, or that no
/// longer offers the saved mode, is left alone.
pub fn apply_saved_modes() {
    let Some(saved) = load("resolutions") else {
        return;
    };
    let outputs = read_outputs();
    for (name, mode) in saved.lines().filter_map(|line| line.split_once(' ')) {
        let wanted = outputs.iter().any(|output| {
            output.name == name
                && output.current.as_deref() != Some(mode)
                && output.modes.iter().any(|known| known == mode)
        });
        if wanted && !set_mode(name, mode) {
            tracing::warn!(name, mode, "could not restore the saved resolution");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUERY: &str = "Screen 0: minimum 320 x 200, current 3200 x 1080
eDP-1 connected primary 1920x1080+0+0 (normal left inverted) 309mm x 174mm
   1920x1080     60.01*+  48.00
   1680x1050     59.95
   1280x720      60.00    59.94
DP-1 disconnected (normal left inverted right x axis y axis)
   640x480       60.00
HDMI-1 connected 1280x1024+1920+0 (normal) 376mm x 301mm
   1280x1024     60.02*+
";

    #[test]
    fn xrandr_output_lists_connected_monitors_and_modes() {
        let outputs = parse_outputs(QUERY);
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].modes, ["1920x1080", "1680x1050", "1280x720"]);
        assert_eq!(outputs[0].current.as_deref(), Some("1920x1080"));
        assert_eq!(outputs[1].origin, Some((1920, 0)));
        assert_eq!(output_at(&outputs, (1920, 0)).unwrap().name, "HDMI-1");
        assert_eq!(output_at(&outputs, (5, 5)).unwrap().name, "eDP-1");
    }

    #[test]
    fn current_mode_is_always_offered() {
        let output = Output {
            name: "a".into(),
            primary: true,
            origin: None,
            size: None,
            current: Some("640x480".into()),
            modes: (0..12).map(|i| format!("{}x100", 2000 - i)).collect(),
        };
        let offered = output.offered_modes();
        assert_eq!(offered.len(), MODE_LIMIT);
        assert_eq!(offered.last(), Some(&"640x480"));
    }

    #[test]
    fn modes_get_short_names() {
        assert_eq!(short_mode("3840x2160"), "4K");
        assert_eq!(short_mode("1920x1080"), "1080p");
        assert_eq!(short_mode("1366x768"), "768p");
        assert_eq!(short_mode("1024x768"), "1024\u{d7}768");
        assert_eq!(short_mode("odd"), "odd");
    }

    #[test]
    fn scale_snaps_to_the_offered_steps() {
        assert_eq!(snap_scale(0), 100);
        assert_eq!(snap_scale(112), 100);
        assert_eq!(snap_scale(113), 125);
        assert_eq!(snap_scale(999), 200);
        assert_eq!(parse_scale("150\n"), Some(150));
        assert_eq!(parse_scale("900"), None);
        assert_eq!(parse_scale("big"), None);
    }

    #[test]
    fn saving_a_mode_replaces_only_that_output() {
        let saved = with_mode("a 800x600\nb 640x480\n", "a", "1024x768");
        assert_eq!(saved, "b 640x480\na 1024x768\n");
    }
}
