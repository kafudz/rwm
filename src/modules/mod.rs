//! Configurable, Polybar-inspired status modules.
//!
//! The module list is compile-time configurable in `MODULES` below. Built-in
//! collectors read procfs/sysfs; script modules execute an argv vector (never a
//! shell command) with a bounded runtime. All sampling happens on the ticker
//! worker, not in the X11 event loop. No unsafe Rust is used.

#![allow(clippy::cast_possible_truncation)]
use std::fs;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use crate::keys::Action;
use rustix::process::{kill_process_group, Pid, Signal};

mod sampler;

pub use self::sampler::Sampler;
use self::sampler::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alignment {
    Left,
    Center,
    Right,
}

/// Built-in module presets. Select one with `RWM_BAR_PROFILE` at startup:
/// `compact`, `balanced` (default), or `dashboard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarProfile {
    Compact,
    Balanced,
    Dashboard,
}

impl BarProfile {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "compact" => Some(Self::Compact),
            "balanced" => Some(Self::Balanced),
            "dashboard" | "full" => Some(Self::Dashboard),
            _ => None,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Balanced => "balanced",
            Self::Dashboard => "dashboard",
        }
    }
}

static ACTIVE_PROFILE: OnceLock<BarProfile> = OnceLock::new();

/// Resolve the profile once per process so the sampler and X11 renderer use
/// exactly the same settings for the lifetime of DWM. Invalid values safely
/// fall back to the balanced preset.
pub fn active_profile() -> BarProfile {
    *ACTIVE_PROFILE.get_or_init(|| {
        std::env::var("RWM_BAR_PROFILE")
            .ok()
            .and_then(|value| BarProfile::parse(&value))
            .unwrap_or(BarProfile::Balanced)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectiveModuleSettings {
    pub enabled: bool,
    pub alignment: Alignment,
    pub order: u16,
    pub priority: u8,
    pub interval: Duration,
}

/// Apply a profile without duplicating the module collector or renderer
/// configuration. User-defined modules not named by a preset retain their
/// normal `ModuleSpec` settings.
pub fn settings_for_profile(profile: BarProfile, spec: &ModuleSpec) -> EffectiveModuleSettings {
    let mut settings = EffectiveModuleSettings {
        enabled: spec.enabled,
        alignment: spec.alignment,
        order: spec.order,
        priority: spec.priority,
        interval: spec.interval,
    };

    match (profile, spec.name) {
        (BarProfile::Compact, "cpu" | "memory" | "temperature") => settings.enabled = false,
        (BarProfile::Compact, "battery") => {
            settings.alignment = Alignment::Right;
            settings.order = 10;
            settings.priority = 100;
            settings.interval = Duration::from_secs(15);
        }
        (BarProfile::Compact, "network") => {
            settings.alignment = Alignment::Right;
            settings.order = 20;
            settings.priority = 90;
            settings.interval = Duration::from_secs(3);
        }
        (BarProfile::Dashboard, "cpu") => {
            settings.alignment = Alignment::Left;
            settings.order = 10;
            settings.priority = 80;
            settings.interval = Duration::from_secs(1);
        }
        (BarProfile::Dashboard, "memory") => {
            settings.alignment = Alignment::Center;
            settings.order = 10;
            settings.priority = 60;
            settings.interval = Duration::from_secs(2);
        }
        (BarProfile::Dashboard, "battery") => {
            settings.alignment = Alignment::Right;
            settings.order = 10;
            settings.priority = 100;
            settings.interval = Duration::from_secs(10);
        }
        (BarProfile::Dashboard, "network") => {
            settings.alignment = Alignment::Right;
            settings.order = 20;
            settings.priority = 90;
            settings.interval = Duration::from_secs(1);
        }
        _ => {}
    }

    settings.enabled &= spec.enabled;
    settings
}

fn effective_settings(spec: &ModuleSpec) -> EffectiveModuleSettings {
    settings_for_profile(active_profile(), spec)
}

#[derive(Debug, Clone, Copy)]
pub enum ModuleKind {
    Cpu,
    Memory,
    Battery,
    /// Highest thermal-zone temperature from sysfs, in whole °C
    /// (metric for thresholds is the temperature itself, clamped 0–100).
    Temperature,
    /// Read receive/transmit byte counters from /proc/net/dev. `None` aggregates
    /// all non-loopback interfaces; `Some(name)` selects one interface.
    Network {
        interface: Option<&'static str>,
    },
    /// Run a program without a shell. Arguments are passed literally.
    Script {
        argv: &'static [&'static str],
        timeout_ms: u64,
    },
}

#[derive(Debug, Clone, Copy)]
pub enum ThresholdDirection {
    HigherIsWorse,
    LowerIsWorse,
}

#[derive(Debug, Clone, Copy)]
pub struct ModuleSpec {
    /// Whether this module is active and published to the bar.
    pub enabled: bool,
    pub name: &'static str,
    pub icon: &'static str,
    /// Explicit order within the selected alignment group (lower comes first).
    pub order: u16,
    /// Retention priority when the bar is too narrow (higher is kept longer).
    pub priority: u8,
    /// Display template. Supported tokens: `{name}`, `{icon}`, and `{value}`.
    pub format: &'static str,
    /// If false, render `--` when the collector has no current value.
    pub hide_when_empty: bool,
    pub alignment: Alignment,
    pub interval: Duration,
    pub kind: ModuleKind,
    /// RGB foreground and background colors (0xRRGGBB).
    pub foreground: u32,
    pub background: u32,
    /// Optional metric thresholds for automatic foreground color changes.
    /// `warning_at` is evaluated before `critical_at`; set both to None to
    /// keep the static foreground color.
    pub warning_at: Option<u8>,
    pub critical_at: Option<u8>,
    pub warning_foreground: u32,
    pub critical_foreground: u32,
    pub threshold_direction: ThresholdDirection,
    /// Optional built-in or external action for this module's mouse binding.
    pub click: Option<ModuleClick>,
    /// Optional wheel-up (button 4) action. `None` = ignore wheel.
    pub scroll_up: Option<Action>,
    /// Optional wheel-down (button 5) action. `None` = ignore wheel.
    pub scroll_down: Option<Action>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModuleClick {
    /// X11 button number: 1=left, 2=middle, 3=right, 4=wheel up, 5=wheel down.
    pub button: u8,
    /// X11 modifier mask (for example ShiftMask=1, ControlMask=4).
    pub modifiers: u16,
    pub action: Action,
}

/// One independently styled status item produced by the sampler.
#[derive(Debug, Clone, PartialEq)]
pub struct ModuleValue {
    pub name: &'static str,
    pub text: String,
    /// Explicit ordering within the selected alignment group.
    pub order: u16,
    /// Retention priority used by responsive overflow layout.
    pub priority: u8,
    pub alignment: Alignment,
    pub foreground: u32,
    pub background: u32,
    pub click: Option<ModuleClick>,
    /// Wheel-up (button 4) action, if configured on the spec.
    pub scroll_up: Option<Action>,
    /// Wheel-down (button 5) action, if configured on the spec.
    pub scroll_down: Option<Action>,
}

/// Horizontal placement calculated from the exact text widths used by the
/// renderer. The caller can use these rectangles for drawing and hit testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModulePlacement {
    pub index: usize,
    pub x: i32,
    pub width: u32,
}

/// Return the index of the module occupying `x` using the same half-open
/// interval convention as X11 drawing (`[x, x + width)`). Gaps between modules
/// deliberately belong to no module.
pub fn hit_test_module(placements: &[ModulePlacement], x: i32) -> Option<usize> {
    placements.iter().find_map(|placement| {
        let end = placement
            .x
            .checked_add(i32::try_from(placement.width).ok()?)?;
        (x >= placement.x && x < end).then_some(placement.index)
    })
}

/// Resolve a module's configured mouse action at a pointer coordinate. The
/// placement indices refer to the corresponding `modules` slice; the same
/// placement list must be used by the renderer and event dispatcher.
pub fn module_click_at(
    modules: &[ModuleValue],
    placements: &[ModulePlacement],
    x: i32,
    button: u8,
    modifiers: u16,
) -> Option<ModuleClick> {
    let index = hit_test_module(placements, x)?;
    let module = modules.get(index)?;
    let click = module.click?;
    (click.button == button && click.modifiers == modifiers).then_some(click)
}

/// Return the module whose rendered rectangle contains `x`.
///
/// The caller must pass the same placements used by the renderer. Rectangles
/// are half-open (`[x, x + width)`), matching X11 pointer coordinates and
/// preventing adjacent modules from both claiming a boundary pixel.
pub fn module_at_x(placements: &[ModulePlacement], x: i32) -> Option<usize> {
    placements.iter().find_map(|placement| {
        let end = placement
            .x
            .saturating_add(placement.width.min(i32::MAX as u32) as i32);
        (x >= placement.x && x < end).then_some(placement.index)
    })
}

/// Resolve a module's built-in or external action for an X11 button and
/// modifier mask. External commands are represented as argv, never shell text.
pub fn module_click_action(module: &ModuleValue, button: u8, modifiers: u16) -> Option<Action> {
    // Wheel buttons resolve to the scroll actions (unmodified wheel only,
    // matching the bar's button table convention).
    if modifiers == 0 {
        match button {
            4 => return module.scroll_up,
            5 => return module.scroll_down,
            _ => {}
        }
    }
    module
        .click
        .filter(|binding| binding.button == button && binding.modifiers == modifiers)
        .map(|binding| binding.action)
}

/// Lay out three independent groups inside `[left, right)`. Center modules are
/// centred as a group in the *free corridor* between the occupied left and
/// right groups. This dynamically balances the two visible gaps when either
/// side changes width, while side groups retain their natural order. If the
/// groups cannot fit, return no placements rather than overlapping hitboxes.
pub fn layout_modules(
    widths: &[u32],
    alignments: &[Alignment],
    left: i32,
    right: i32,
    gap: u32,
) -> Option<Vec<ModulePlacement>> {
    layout_modules_with_centering(widths, alignments, left, right, gap, true)
}

/// Variant used by the bar renderer when dynamic center balancing is disabled.
/// The public `layout_modules` keeps the balanced behavior as its default.
pub fn layout_modules_with_centering(
    widths: &[u32],
    alignments: &[Alignment],
    left: i32,
    right: i32,
    gap: u32,
    dynamic_center: bool,
) -> Option<Vec<ModulePlacement>> {
    if widths.len() != alignments.len() || right < left {
        return None;
    }
    let mut groups: [Vec<usize>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    for (index, alignment) in alignments.iter().enumerate() {
        let group = match alignment {
            Alignment::Left => 0,
            Alignment::Center => 1,
            Alignment::Right => 2,
        };
        groups[group].push(index);
    }
    let group_width = |indices: &[usize]| -> u64 {
        indices
            .iter()
            .fold(0u64, |sum, &i| sum.saturating_add(widths[i] as u64))
            .saturating_add((indices.len().saturating_sub(1) as u64).saturating_mul(gap as u64))
    };
    let left_w = group_width(&groups[0]);
    let center_w = group_width(&groups[1]);
    let right_w = group_width(&groups[2]);
    let available = (right as i64 - left as i64) as u64;
    if left_w
        .saturating_add(center_w)
        .saturating_add(right_w)
        .saturating_add(if !groups[0].is_empty() && !groups[1].is_empty() {
            gap as u64
        } else {
            0
        })
        .saturating_add(if !groups[1].is_empty() && !groups[2].is_empty() {
            gap as u64
        } else {
            0
        })
        > available
    {
        return None;
    }
    let left_end = left as i64 + left_w as i64;
    let right_start = right as i64 - right_w as i64;
    let center_start = if groups[1].is_empty() {
        left_end
    } else if dynamic_center {
        // Centre the group between the *edges of the side groups*, not on the
        // absolute monitor midpoint. If one side grows, the center group moves
        // into the remaining free space so both surrounding gaps stay equal.
        let center_left = if groups[0].is_empty() {
            left as i64
        } else {
            left_end + gap as i64
        };
        let center_right = if groups[2].is_empty() {
            right as i64
        } else {
            right_start - gap as i64
        };
        let center_available = center_right.saturating_sub(center_left);
        if center_available < 0 || center_w as i64 > center_available {
            return None;
        }
        center_left + (center_available - center_w as i64) / 2
    } else {
        left as i64 + ((available as i64 - center_w as i64) / 2)
    };
    if dynamic_center {
        if groups[1].is_empty()
            && !groups[0].is_empty()
            && !groups[2].is_empty()
            && left_end + gap as i64 > right_start
        {
            return None;
        }
    } else {
        let center_end = center_start + center_w as i64;
        if (!groups[0].is_empty() && !groups[1].is_empty() && left_end + gap as i64 > center_start)
            || (!groups[1].is_empty()
                && !groups[2].is_empty()
                && center_end + gap as i64 > right_start)
            || (groups[1].is_empty()
                && !groups[0].is_empty()
                && !groups[2].is_empty()
                && left_end + gap as i64 > right_start)
        {
            return None;
        }
    }
    let mut result = Vec::with_capacity(widths.len());
    let mut x = left as i64;
    for &index in &groups[0] {
        result.push(ModulePlacement {
            index,
            x: x as i32,
            width: widths[index],
        });
        x += widths[index] as i64 + gap as i64;
    }
    x = center_start;
    for &index in &groups[1] {
        result.push(ModulePlacement {
            index,
            x: x as i32,
            width: widths[index],
        });
        x += widths[index] as i64 + gap as i64;
    }
    x = right as i64 - right_w as i64;
    for &index in &groups[2] {
        result.push(ModulePlacement {
            index,
            x: x as i32,
            width: widths[index],
        });
        x += widths[index] as i64 + gap as i64;
    }
    result.sort_by_key(|placement| placement.index);
    Some(result)
}

/// Lay out modules while dropping the lowest-priority entries until the
/// remaining groups fit. Higher priority values are retained. Equal-priority
/// ties drop later entries first, preserving the earlier configured modules.
/// Returned placement indices always refer to the original `widths`/module
/// slice, so rendering and hit-testing can use the same source collection.
pub fn layout_modules_with_priority(
    widths: &[u32],
    alignments: &[Alignment],
    priorities: &[u8],
    left: i32,
    right: i32,
    gap: u32,
) -> Option<Vec<ModulePlacement>> {
    layout_modules_with_priority_and_centering(
        widths, alignments, priorities, left, right, gap, true,
    )
}

/// Priority-based layout with an explicit center-placement policy. The same
/// option is passed by both drawing and hit-testing so module actions cannot
/// drift from their visible rectangles.
pub fn layout_modules_with_priority_and_centering(
    widths: &[u32],
    alignments: &[Alignment],
    priorities: &[u8],
    left: i32,
    right: i32,
    gap: u32,
    dynamic_center: bool,
) -> Option<Vec<ModulePlacement>> {
    if widths.len() != alignments.len() || widths.len() != priorities.len() || right < left {
        return None;
    }

    let mut retained: Vec<usize> = (0..widths.len()).collect();
    loop {
        let retained_widths: Vec<u32> = retained.iter().map(|&index| widths[index]).collect();
        let retained_alignments: Vec<Alignment> =
            retained.iter().map(|&index| alignments[index]).collect();
        if let Some(placements) = layout_modules_with_centering(
            &retained_widths,
            &retained_alignments,
            left,
            right,
            gap,
            dynamic_center,
        ) {
            let mut mapped: Vec<ModulePlacement> = placements
                .into_iter()
                .map(|placement| ModulePlacement {
                    index: retained[placement.index],
                    x: placement.x,
                    width: placement.width,
                })
                .collect();
            mapped.sort_by_key(|placement| placement.index);
            return Some(mapped);
        }

        if retained.is_empty() {
            return Some(Vec::new());
        }
        let mut drop_at = 0usize;
        for position in 1..retained.len() {
            let candidate = retained[position];
            let current = retained[drop_at];
            if priorities[candidate] < priorities[current]
                || (priorities[candidate] == priorities[current] && candidate > current)
            {
                drop_at = position;
            }
        }
        retained.remove(drop_at);
    }
}

/// Edit this list to configure the bar's modules, their icons, placement and
/// refresh intervals. Built-in CPU, memory, battery and network-throughput
/// indicators are disabled by default to keep the bar minimal and avoid
/// unnecessary sampling. Set `enabled: true` for any indicator you want back.
/// Script examples use absolute executable paths and argv.
pub const MODULES: &[ModuleSpec] = &[
    ModuleSpec {
        enabled: false,
        name: "cpu",
        icon: "CPU",
        order: 10,
        priority: 20,
        format: "{icon} {value}",
        hide_when_empty: true,
        alignment: Alignment::Right,
        interval: Duration::from_secs(2),
        kind: ModuleKind::Cpu,
        foreground: 0x00d7af,
        background: 0x202020,
        warning_at: Some(70),
        critical_at: Some(90),
        warning_foreground: 0xffd75f,
        critical_foreground: 0xff5f5f,
        threshold_direction: ThresholdDirection::HigherIsWorse,
        click: None,
        scroll_up: None,
        scroll_down: None,
    },
    ModuleSpec {
        enabled: false,
        name: "memory",
        icon: "MEM",
        order: 20,
        priority: 30,
        format: "{icon} {value}",
        hide_when_empty: true,
        alignment: Alignment::Right,
        interval: Duration::from_secs(2),
        kind: ModuleKind::Memory,
        foreground: 0x87afff,
        background: 0x202020,
        warning_at: Some(75),
        critical_at: Some(90),
        warning_foreground: 0xffd75f,
        critical_foreground: 0xff5f5f,
        threshold_direction: ThresholdDirection::HigherIsWorse,
        click: None,
        scroll_up: None,
        scroll_down: None,
    },
    ModuleSpec {
        enabled: false,
        name: "temperature",
        icon: "TEMP",
        order: 25,
        priority: 40,
        format: "{icon} {value}",
        hide_when_empty: true,
        alignment: Alignment::Right,
        interval: Duration::from_secs(5),
        kind: ModuleKind::Temperature,
        foreground: 0x5fd7ff,
        background: 0x202020,
        warning_at: Some(70),
        critical_at: Some(85),
        warning_foreground: 0xffd75f,
        critical_foreground: 0xff5f5f,
        threshold_direction: ThresholdDirection::HigherIsWorse,
        click: None,
        scroll_up: None,
        scroll_down: None,
    },
    ModuleSpec {
        enabled: false,
        name: "battery",
        icon: "BAT",
        order: 30,
        priority: 100,
        format: "{icon} {value}",
        hide_when_empty: true,
        alignment: Alignment::Right,
        interval: Duration::from_secs(10),
        kind: ModuleKind::Battery,
        foreground: 0xd7af5f,
        background: 0x202020,
        warning_at: Some(30),
        critical_at: Some(15),
        warning_foreground: 0xffd75f,
        critical_foreground: 0xff5f5f,
        threshold_direction: ThresholdDirection::LowerIsWorse,
        click: None,
        scroll_up: None,
        scroll_down: None,
    },
    ModuleSpec {
        enabled: false,
        name: "network",
        icon: "",
        order: 40,
        priority: 70,
        format: "{value}",
        hide_when_empty: true,
        alignment: Alignment::Right,
        interval: Duration::from_secs(2),
        kind: ModuleKind::Network { interface: None },
        foreground: 0x5fafff,
        background: 0x202020,
        warning_at: None,
        critical_at: None,
        warning_foreground: 0xffd75f,
        critical_foreground: 0xff5f5f,
        threshold_direction: ThresholdDirection::HigherIsWorse,
        click: None,
        scroll_up: None,
        scroll_down: None,
    },
    // Example script module with a custom click action (no shell):
    // ModuleSpec { enabled: true, name: "volume", icon: "VOL", order: 50, priority: 50, format: "{icon} {value}", hide_when_empty: true, alignment: Alignment::Right, interval: Duration::from_secs(3),
    //     kind: ModuleKind::Script { argv: &["/usr/bin/wpctl", "get-volume", "@DEFAULT_AUDIO_SINK@"], timeout_ms: 700 },
    //     foreground: 0xffffff, background: 0x303030,
    //     warning_at: None, critical_at: None, warning_foreground: 0xffd75f,
    //     critical_foreground: 0xff5f5f, threshold_direction: ThresholdDirection::HigherIsWorse,
    //     click: Some(ModuleClick { button: 1, modifiers: 0, action: Action::Volume }) },
    // Built-in actions include Calendar, Network, Volume, Battery, ToggleBar and Menu(...).
    // Use Action::Spawn(&["/path/to/program", "arg"]) for a custom command.
];

/// Whether the configured bar has any active metric/script modules. The clock
/// ticker uses this to avoid creating an idle sampler thread when all modules
/// are disabled.
pub fn has_enabled_modules() -> bool {
    MODULES
        .iter()
        .any(|module| effective_settings(module).enabled)
}

/// Encode a structured module snapshot for the existing root-window property
/// transport. Module names select immutable local configuration; only display
/// text crosses the X property boundary. Control characters are removed by
/// the sampler, so each record is one tab-delimited line.
pub fn encode_modules(modules: &[ModuleValue]) -> String {
    let mut wire = String::from("@dwm-modules-v1\n");
    for module in modules {
        wire.push_str(module.name);
        wire.push('\t');
        wire.push_str(&module.text);
        wire.push('\n');
    }
    wire
}

/// Decode a module snapshot using the local static configuration. Unknown
/// module names and malformed records are ignored rather than trusted.
pub fn decode_modules(wire: &str) -> Option<Vec<ModuleValue>> {
    let body = wire.strip_prefix("@dwm-modules-v1\n")?;
    let mut values = Vec::with_capacity(MODULES.len());
    // The root-window property is readable and writable by other X clients.
    // Treat it as untrusted input: accept each locally configured module at
    // most once, ignore unknown names, and never let the property redefine
    // colors, placement, or click actions.
    let mut seen = vec![false; MODULES.len()];
    for line in body.lines().take(MODULES.len().saturating_mul(2)) {
        let Some((name, text)) = line.split_once('\t') else {
            continue;
        };
        let Some((index, spec)) = MODULES
            .iter()
            .enumerate()
            .find(|(_, spec)| spec.name == name)
        else {
            continue;
        };
        let settings = effective_settings(spec);
        if !settings.enabled || seen[index] {
            continue;
        }
        let text = sanitize_display_value(text);
        if text.is_empty() {
            continue;
        }
        seen[index] = true;
        let metric = parse_percent_metric(&text);
        values.push(ModuleValue {
            name: spec.name,
            text,
            order: settings.order,
            priority: settings.priority,
            alignment: settings.alignment,
            foreground: module_foreground(spec, metric) & 0x00ff_ffff,
            background: spec.background & 0x00ff_ffff,
            click: spec.click,
            scroll_up: spec.scroll_up,
            scroll_down: spec.scroll_down,
        });
    }
    sort_configured_modules(&mut values);
    Some(values)
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
