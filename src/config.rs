//! Compile-time configuration: keybindings, colours, fonts, rules and
//! layouts in one place. Edit and rebuild to change behaviour.

#![allow(clippy::cast_possible_truncation)]
use crate::keys::{
    Action, ButtonBinding, Click, Direction, KeyBinding, MenuMode, CONTROL, MODKEY, SHIFT,
    XF86_AUDIO_LOWER_VOLUME, XF86_AUDIO_MUTE, XF86_AUDIO_RAISE_VOLUME, XF86_MON_BRIGHTNESS_DOWN,
    XF86_MON_BRIGHTNESS_UP, XK_0, XK_1, XK_B, XK_COMMA, XK_DOWN, XK_F, XK_G, XK_GRAVE, XK_H, XK_J,
    XK_K, XK_L, XK_LEFT, XK_M, XK_O, XK_P, XK_PERIOD, XK_Q, XK_R, XK_RETURN, XK_RIGHT, XK_SPACE,
    XK_T, XK_TAB, XK_UP, XK_V, XK_Z,
};
use crate::layout::LayoutKind;
use crate::rules::Rule;
use crate::util::{ALL_TAGS, NUM_TAGS};

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) << 16 | (g as u32) << 8 | b as u32
}

/// Reference display DPI (1.0x UI scale).
pub const DEFAULT_DPI: f32 = 96.0;
/// Reference bar height for the default typography and spacing.
pub const BASE_BAR_HEIGHT: u32 = 34;
/// Visible gap between adjacent status icons at 96 DPI: horizontal label
/// padding on both sides plus the inter-label gap.
pub const STATUS_ICON_GAP: u32 = 18;

const GRAY1: u32 = rgb(0x1e, 0x1f, 0x22);
const GRAY2: u32 = rgb(0x44, 0x44, 0x44);
const GRAY4: u32 = rgb(0xee, 0xee, 0xee);
const CYAN: u32 = rgb(0x00, 0x55, 0x77);

pub const VOL_UP: &[&str] = &["pactl", "set-sink-volume", "@DEFAULT_SINK@", "+5%"];
pub const VOL_DOWN: &[&str] = &["pactl", "set-sink-volume", "@DEFAULT_SINK@", "-5%"];
const VOL_MUTE: &[&str] = &["pactl", "set-sink-mute", "@DEFAULT_SINK@", "toggle"];
pub const BRIGHTER: &[&str] = &["brightnessctl", "set", "10%+"];
pub const DIMMER: &[&str] = &["brightnessctl", "set", "10%-"];
pub const DEFAULT_TERMINAL: &str = "xterm";
/// Preferred terminal when installed; `DEFAULT_TERMINAL` is the guaranteed
/// fallback. Both xterm and vexterm accept the `-T` and `-e` flags used by
/// the terminal bindings, scratchpad and `Terminal=true` menu entries.
pub const OPTIONAL_TERMINAL: &str = "vexterm";
/// Terminals tried in preference order when launching a terminal window.
pub const TERMINALS: &[&str] = &[OPTIONAL_TERMINAL, DEFAULT_TERMINAL];
/// Window title identifying the scratchpad terminal (see `Action::ToggleScratchpad`).
pub const SCRATCHPAD_TITLE: &str = "scratchpad";
const TERM: &[&str] = &[DEFAULT_TERMINAL];

/// Pick the first installed terminal in [`TERMINALS`]. If neither is installed,
/// return the preferred name so the spawn error reports it.
pub fn terminal_program() -> &'static str {
    select_terminal(crate::util::executable_exists)
}

fn select_terminal(available: impl Fn(&str) -> bool) -> &'static str {
    TERMINALS
        .iter()
        .copied()
        .find(|terminal| available(terminal))
        .unwrap_or(DEFAULT_TERMINAL)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colors {
    pub norm_fg: u32,
    pub norm_bg: u32,
    pub norm_border: u32,
    pub sel_fg: u32,
    pub sel_bg: u32,
    pub sel_border: u32,
}

/// Compile-time bar theming, Polybar-inspired. All fields have
/// current-look defaults in `DEFAULT_CONFIG.theme`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BarTheme {
    // Per-module visibility toggles (hide a module entirely when false).
    pub show_tags: bool,
    pub show_layout: bool,
    pub show_title: bool,
    pub show_clock: bool,
    pub show_caps: bool,
    pub show_launcher: bool,
    pub show_network: bool,
    pub show_status: bool,
    pub show_modules: bool,
    // Per-module fonts (empty = inherit `font`).
    pub clock_font: &'static str,
    pub title_font: &'static str,
    pub status_font: &'static str,
    // Per-module horizontal padding overrides (0 = auto from lrpad).
    pub tags_padding: u32,
    pub clock_padding: u32,
    pub title_padding: u32,
    pub status_padding: u32,
    // Horizontal background gradient: `grad_from` at the left edge to
    // `grad_to` at the right. `None` (default) = flat `norm_bg`.
    pub gradient: Option<(u32, u32)>,
    // Decorations drawn under text boxes (selected tag / modules).
    pub underline_color: Option<u32>,
    pub underline_height: u32,
    // Decorations drawn over the bar top edge (popup anchor overline
    // stays; this adds a permanent top accent when set).
    pub overline_color: Option<u32>,
    pub overline_height: u32,
    // Per-module color overrides (None = inherit the global palette).
    pub tags_fg: Option<u32>,
    pub tags_bg: Option<u32>,
    pub clock_fg: Option<u32>,
    pub clock_bg: Option<u32>,
    pub title_fg: Option<u32>,
    pub title_bg: Option<u32>,
    pub status_fg: Option<u32>,
    pub status_bg: Option<u32>,
}

pub struct Config {
    pub border_px: u16,
    /// Redirect windows through the built-in compositor and present complete
    /// frames at the vertical blank. Disable to fall back to direct rendering.
    pub compositor: bool,
    /// Drop shadows around windows (compositor only).
    pub shadows: bool,
    /// Fade newly opened windows in (compositor only).
    pub animations: bool,
    /// Centre newly spawned floating windows on their monitor, including
    /// windows spawned while the monitor uses the floating layout. Tiling
    /// layouts are not overridden; `Mod+Shift+space` toggles floating for the
    /// focused window.
    pub center_new_windows: bool,
    /// Keep the Caps Lock indicator directly left of the network icon instead
    /// of grouping it with the clock.
    pub caps_before_network: bool,
    pub show_bar: bool,
    /// Hide tags with no windows in the bar (the selected tag always shows).
    /// Seeds the runtime toggle (`Action::ToggleVacantTags`).
    pub hide_vacant_tags: bool,
    pub top_bar: bool,
    /// Bar background opacity, 0 (transparent) to 255 (opaque). Values
    /// below 255 blend the bar surface with whatever is behind it; the
    /// compositor composites the bar window with OVER, so a translucent
    /// bar needs depth 32 visuals on the bar window (handled in Bar).
    pub bar_opacity: u8,
    /// Show the focused window's title in the free bar area (Polybar-style
    /// window-title module). Off by default to preserve the classic
    /// empty-title-strip look.
    pub show_window_title: bool,
    /// Maximum title width in pixels (0 = use all free space). Longer
    /// titles are ellipsized to fit.
    pub title_max_width: u32,
    /// Title format string; `{title}`/`{class}` placeholders are
    /// substituted at draw time.
    pub title_format: &'static str,
    /// Bar theming (Polybar-style, compile-time): per-module toggles,
    /// fonts, padding, and decorations. Defaults preserve the classic look.
    pub theme: BarTheme,
    /// Display DPI used for bar geometry. Bar-relative text and spacing scale
    /// separately from `bar_height / BASE_BAR_HEIGHT`.
    pub dpi: f32,
    /// 0 means "font height + 2".
    pub bar_height: u32,
    /// Gap between the status area and the tag/layout area.
    pub status_gap: u32,
    /// Fontconfig pattern, parsed like the Xft font string.
    pub font: &'static str,
    /// Fontconfig pattern for workspace/tag numbers. Empty inherits `font`.
    pub workspace_font: &'static str,
    /// Pixel size for the workspace/tag labels. `None` uses the size in
    /// `workspace_font` (or `font` when `workspace_font` is empty).
    pub workspace_font_size: Option<f32>,
    /// Fontconfig pattern for the tile/float/monocle layout icons in the bar.
    /// Empty inherits `font`.
    pub layout_font: &'static str,
    pub colors: Colors,
    pub tags: [&'static str; NUM_TAGS],
    pub rules: &'static [Rule],
    /// `WM_CLASS` instance or class names of popup windows that close on a
    /// click outside them, such as a menu window of your own. Empty by default.
    pub dismiss_classes: &'static [&'static str],
    /// Command spawned by the scratchpad toggle when no scratchpad window
    /// exists yet. It must produce a window titled `SCRATCHPAD_TITLE`.
    pub scratchpad_cmd: &'static [&'static str],
    /// External tools the built-in popups and power actions shell out to.
    /// Point these at wrappers or alternative implementations as needed.
    /// A missing tool only disables its own popup section/status icon; the
    /// WM itself keeps running.
    pub nmcli_cmd: &'static str,
    pub pactl_cmd: &'static str,
    pub brightness_cmd: &'static str,
    pub bluetooth_cmd: &'static str,
    pub rfkill_cmd: &'static str,
    /// Screen locker program for the power popup's Lock action. Empty (the
    /// default) means the built-in rwm locker (`rwm --lock`, PAM
    /// verified) — set a program name such as `"i3lock"` to use an
    /// external locker instead.
    pub lock_cmd: &'static str,
    /// Wallpaper image (PNG) behind the built-in lock screen, cover-scaled
    /// and dimmed. A leading `~/` expands to `$HOME`. Empty, missing, or
    /// undecodable files fall back to the plain bar background colour.
    pub lock_wallpaper: &'static str,
    pub loginctl_cmd: &'static str,
    pub systemctl_cmd: &'static str,
    pub notify_cmd: &'static str,
    pub connection_editor: &'static str,
    pub layouts: &'static [LayoutKind],
    /// Share of the width taken by the left column of the clockwise layout
    /// (0.50 gives equal columns).
    pub master_factor: f32,
    /// Kept for per-tag state and `IncNmMaster`; the clockwise layout ignores it.
    pub master_count: usize,
    pub resize_hints: bool,
    pub lock_fullscreen: bool,
    pub focus_follows_mouse: bool,
    /// Maximum interactive move/resize update rate, in frames per second.
    /// Values above 240 are capped; zero falls back to 60 Hz.
    pub refresh_rate: u32,
    pub show_systray: bool,
    /// `None` means "follow the selected monitor"; `Some(n)` pins to monitor n.
    pub systray_pinning: Option<usize>,
    /// Legacy placement: place the system tray immediately to the right of
    /// Caps Lock, before the launcher. Disabled by default so the tray sits
    /// before the network status cluster instead.
    pub systray_after_caps_lock: bool,
    /// Place the tray after the clock as part of the dynamic centre group.
    /// Disabled by default so the tray sits immediately left of the network
    /// status cluster (`systray_before_network`). Dynamic centering still
    /// balances Caps Lock and the clock on the monitor midpoint.
    pub systray_centered: bool,
    /// Dynamically balance center-aligned status modules and keep the Caps
    /// Lock + clock group on the monitor midpoint (adding the tray to that
    /// group when `systray_centered` is active). The group shifts left when
    /// right-side controls need room; the workspace/layout prefix remains a
    /// hard left boundary. When false, the clock uses its legacy fixed midpoint.
    pub dynamic_center_module: bool,
    /// Put the clock at the far right, after the status icons, like the
    /// macOS menu bar. Takes precedence over centring it.
    pub clock_right: bool,
    /// Place the tray immediately before the right-side network status
    /// cluster (and before the external status/modules). Takes effect when
    /// neither `systray_after_caps_lock` nor `systray_centered` is active.
    pub systray_before_network: bool,
    /// Spacing between adjacent tray icons. After-Caps and centered-clock
    /// modes remove the legacy leading inset so the outer gap reaches the
    /// first icon directly.
    pub systray_spacing: u32,
    /// Outer gap used between Caps Lock and clock, clock and tray, and tray and
    /// the launcher/status controls in dynamic-centre mode. Legacy placements
    /// reuse it for their corresponding adjacent controls. The tray hides rather
    /// than overlapping neighbours when the available space is too narrow.
    pub systray_network_gap: u32,
    pub systray_icon_size: u32,
    pub systray_pinning_fail_first: bool,
    pub keys: &'static [KeyBinding],
    pub buttons: &'static [ButtonBinding],
}

impl Config {
    /// Whether the after-Caps layout is available. The placement relies on
    /// the Caps Lock/launcher controls in the bar.
    pub fn systray_after_caps_lock_active(&self) -> bool {
        self.systray_after_caps_lock
    }

    /// Whether Caps Lock is part of the same dynamically centred group as the
    /// clock. The legacy after-Caps mode remains available as an override.
    pub fn caps_lock_centered_with_clock(&self) -> bool {
        self.dynamic_center_module
            && !self.clock_right
            && !self.caps_before_network
            && !self.systray_after_caps_lock_active()
    }

    /// UI scale derived from the configured bar height. Font sizes, icon cells,
    /// and bar spacing all use this same ratio so custom bar heights remain
    /// visually balanced. Extreme values are bounded to keep tiny or unusually
    /// tall bars from producing impractical raster sizes.
    pub fn bar_scale(&self) -> f32 {
        if self.bar_height == 0 {
            return 1.0;
        }
        (self.bar_height as f32 / BASE_BAR_HEIGHT as f32).clamp(0.5, 2.0)
    }
}

const BASE_KEYS: &[KeyBinding] = &[
    // Media keys.
    KeyBinding {
        mods: 0,
        key: XF86_MON_BRIGHTNESS_DOWN,
        action: Action::Spawn(DIMMER),
    },
    KeyBinding {
        mods: 0,
        key: XF86_MON_BRIGHTNESS_UP,
        action: Action::Spawn(BRIGHTER),
    },
    KeyBinding {
        mods: 0,
        key: XF86_AUDIO_RAISE_VOLUME,
        action: Action::Spawn(VOL_UP),
    },
    KeyBinding {
        mods: 0,
        key: XF86_AUDIO_LOWER_VOLUME,
        action: Action::Spawn(VOL_DOWN),
    },
    KeyBinding {
        mods: 0,
        key: XF86_AUDIO_MUTE,
        action: Action::Spawn(VOL_MUTE),
    },
    // Programs and window commands, in config order. The two
    // Mod+P and Mod+O open the built-in Rust menu; no dmenu binary is needed.
    KeyBinding {
        mods: MODKEY,
        key: XK_P,
        action: Action::Menu(MenuMode::Apps),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_O,
        action: Action::Menu(MenuMode::Commands),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_RETURN,
        action: Action::Spawn(TERM),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_GRAVE,
        action: Action::ToggleScratchpad,
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_B,
        action: Action::ToggleBar,
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_V,
        action: Action::ToggleVacantTags,
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_J,
        action: Action::FocusStack(1),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_K,
        action: Action::FocusStack(-1),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_LEFT,
        action: Action::FocusDirection(Direction::Left),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_RIGHT,
        action: Action::FocusDirection(Direction::Right),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_UP,
        action: Action::FocusDirection(Direction::Up),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_DOWN,
        action: Action::FocusDirection(Direction::Down),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_H,
        action: Action::SetMFact(-0.05),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_L,
        action: Action::SetMFact(0.05),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_Z,
        action: Action::Zoom,
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_TAB,
        action: Action::CycleWorkspace(1),
    },
    KeyBinding {
        mods: MODKEY | SHIFT,
        key: XK_TAB,
        action: Action::CycleWorkspace(-1),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_Q,
        action: Action::KillClient,
    },
    KeyBinding {
        mods: MODKEY | CONTROL,
        key: XK_Q,
        action: Action::ForceKillClient,
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_T,
        action: Action::SetLayout(0),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_F,
        action: Action::SetLayout(1),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_M,
        action: Action::SetLayout(2),
    },
    // `g` for gaps, right next to `t`ile and `f`loat: switches between plain
    // tiling and tiling with 12 px gaps.
    KeyBinding {
        mods: MODKEY,
        key: XK_G,
        action: Action::ToggleGaps,
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_SPACE,
        action: Action::NextLayout,
    },
    KeyBinding {
        mods: MODKEY | SHIFT,
        key: XK_SPACE,
        action: Action::ToggleFloating,
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_0,
        action: Action::ViewTag(ALL_TAGS),
    },
    KeyBinding {
        mods: MODKEY | SHIFT,
        key: XK_0,
        action: Action::Tag(ALL_TAGS),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_COMMA,
        action: Action::FocusMon(-1),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_PERIOD,
        action: Action::FocusMon(1),
    },
    KeyBinding {
        mods: MODKEY | SHIFT,
        key: XK_COMMA,
        action: Action::TagMon(-1),
    },
    KeyBinding {
        mods: MODKEY | SHIFT,
        key: XK_PERIOD,
        action: Action::TagMon(1),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_R,
        action: Action::Refresh,
    },
    KeyBinding {
        mods: MODKEY | SHIFT,
        key: XK_R,
        action: Action::Restart,
    },
    KeyBinding {
        mods: MODKEY | SHIFT,
        key: XK_Q,
        action: Action::Quit,
    },
];

/// Tag keys follow the `TAGKEYS` macro exactly.
pub const fn tag_keys(tag: usize) -> [KeyBinding; 4] {
    let bit = 1u32 << tag;
    let key = XK_1 + tag as u32;
    [
        KeyBinding {
            mods: MODKEY,
            key,
            action: Action::ViewTag(bit),
        },
        KeyBinding {
            mods: MODKEY | CONTROL,
            key,
            action: Action::ToggleViewTag(bit),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key,
            action: Action::Tag(bit),
        },
        KeyBinding {
            mods: MODKEY | CONTROL | SHIFT,
            key,
            action: Action::ToggleTag(bit),
        },
    ]
}

const fn build_all_keys() -> [KeyBinding; BASE_KEYS.len() + NUM_TAGS * 4] {
    let mut out = [KeyBinding {
        mods: 0,
        key: 0,
        action: Action::Quit,
    }; BASE_KEYS.len() + NUM_TAGS * 4];
    let mut i = 0;
    while i < BASE_KEYS.len() {
        out[i] = BASE_KEYS[i];
        i += 1;
    }
    let mut tag = 0;
    while tag < NUM_TAGS {
        let tk = tag_keys(tag);
        let mut j = 0;
        while j < 4 {
            out[i] = tk[j];
            i += 1;
            j += 1;
        }
        tag += 1;
    }
    out
}

const ALL_KEYS: [KeyBinding; BASE_KEYS.len() + NUM_TAGS * 4] = build_all_keys();

pub const DEFAULT_CONFIG: Config = Config {
    border_px: 1,
    compositor: true,
    shadows: true,
    animations: true,
    center_new_windows: true,
    caps_before_network: true,
    show_bar: true,
    hide_vacant_tags: false,
    top_bar: true,
    bar_opacity: 255,
    show_window_title: true,
    title_max_width: 240,
    title_format: "{class}",
    theme: BarTheme {
        show_tags: true,
        show_layout: true,
        show_title: true,
        show_clock: true,
        show_caps: true,
        show_launcher: true,
        show_network: true,
        show_status: true,
        show_modules: true,
        clock_font: "",
        title_font: "",
        status_font: "",
        tags_padding: 0,
        clock_padding: 0,
        title_padding: 0,
        status_padding: 0,
        gradient: None,
        underline_color: None,
        underline_height: 2,
        overline_color: None,
        overline_height: 2,
        tags_fg: None,
        tags_bg: None,
        clock_fg: None,
        clock_bg: None,
        title_fg: None,
        title_bg: None,
        status_fg: None,
        status_bg: None,
    },
    dpi: DEFAULT_DPI,
    bar_height: BASE_BAR_HEIGHT,
    status_gap: 7,
    font: "JetBrainsMono Nerd Font:size=14",
    workspace_font: "JetBrainsMono Nerd Font:size=14",
    workspace_font_size: Some(14.0),
    layout_font: "JetBrainsMono Nerd Font:size=14",
    colors: Colors {
        norm_fg: GRAY4,
        norm_bg: GRAY1,
        norm_border: GRAY2,
        sel_fg: GRAY4,
        sel_bg: CYAN,
        sel_border: CYAN,
    },
    tags: ["1", "2", "3", "4", "5", "6", "7", "8", "9"],
    rules: &[Rule {
        class: Some("Firefox"),
        instance: None,
        title: Some("Firefox Preferences"),
        tags: 0,
        floating: false,
        monitor: None,
    }],
    dismiss_classes: &[],
    scratchpad_cmd: &[DEFAULT_TERMINAL, "-T", SCRATCHPAD_TITLE],
    nmcli_cmd: "nmcli",
    pactl_cmd: "pactl",
    brightness_cmd: "brightnessctl",
    bluetooth_cmd: "bluetoothctl",
    rfkill_cmd: "rfkill",
    lock_cmd: "",
    lock_wallpaper: "~/.config/rwm/locker.png",
    loginctl_cmd: "loginctl",
    systemctl_cmd: "systemctl",
    notify_cmd: "notify-send",
    connection_editor: "nm-connection-editor",
    layouts: &[
        LayoutKind::Clockwise,
        LayoutKind::Floating,
        LayoutKind::Monocle,
        // Appended last so the indexes of the layouts above never change.
        LayoutKind::ClockwiseGaps,
    ],
    master_factor: 0.50,
    master_count: 1,
    resize_hints: false,
    lock_fullscreen: true,
    focus_follows_mouse: false,
    refresh_rate: 60,
    show_systray: true,
    systray_pinning: None,
    systray_after_caps_lock: true,
    systray_centered: false,
    dynamic_center_module: true,
    clock_right: true,
    systray_before_network: true,
    systray_spacing: STATUS_ICON_GAP,
    systray_network_gap: STATUS_ICON_GAP,
    systray_icon_size: 16,
    systray_pinning_fail_first: true,
    keys: &ALL_KEYS,
    buttons: &[
        ButtonBinding {
            click: Click::LayoutSymbol,
            mods: 0,
            button: 1,
            action: Action::NextLayout,
        },
        ButtonBinding {
            click: Click::LayoutSymbol,
            mods: 0,
            button: 3,
            action: Action::SetLayout(2),
        },
        ButtonBinding {
            click: Click::Launcher,
            mods: 0,
            button: 1,
            action: Action::Menu(MenuMode::Apps),
        },
        ButtonBinding {
            click: Click::Clock,
            mods: 0,
            button: 1,
            action: Action::Calendar,
        },
        ButtonBinding {
            click: Click::Network,
            mods: 0,
            button: 1,
            action: Action::Network,
        },
        ButtonBinding {
            click: Click::Volume,
            mods: 0,
            button: 1,
            action: Action::Volume,
        },
        ButtonBinding {
            click: Click::Battery,
            mods: 0,
            button: 1,
            action: Action::Battery,
        },
        ButtonBinding {
            click: Click::Screen,
            mods: 0,
            button: 1,
            action: Action::Screen,
        },
        ButtonBinding {
            click: Click::Power,
            mods: 0,
            button: 1,
            action: Action::Power,
        },
        ButtonBinding {
            click: Click::Bluetooth,
            mods: 0,
            button: 1,
            action: Action::Bluetooth,
        },
        ButtonBinding {
            click: Click::WinTitle,
            mods: 0,
            button: 2,
            action: Action::Zoom,
        },
        ButtonBinding {
            click: Click::ClientWin,
            mods: MODKEY,
            button: 1,
            action: Action::MoveMouse,
        },
        ButtonBinding {
            click: Click::ClientWin,
            mods: MODKEY,
            button: 2,
            action: Action::ToggleFloating,
        },
        ButtonBinding {
            click: Click::ClientWin,
            mods: MODKEY,
            button: 3,
            action: Action::ResizeMouse,
        },
        ButtonBinding {
            click: Click::TagBar,
            mods: 0,
            button: 1,
            action: Action::ViewTag(0),
        },
        ButtonBinding {
            click: Click::TagBar,
            mods: 0,
            button: 3,
            action: Action::ToggleViewTag(0),
        },
        ButtonBinding {
            click: Click::TagBar,
            mods: MODKEY,
            button: 1,
            action: Action::Tag(0),
        },
        ButtonBinding {
            click: Click::TagBar,
            mods: MODKEY,
            button: 3,
            action: Action::ToggleTag(0),
        },
        // Polybar-style scroll actions on the bar (wheel up/down = 4/5).
        ButtonBinding {
            click: Click::TagBar,
            mods: 0,
            button: 4,
            action: Action::CycleWorkspace(-1),
        },
        ButtonBinding {
            click: Click::TagBar,
            mods: 0,
            button: 5,
            action: Action::CycleWorkspace(1),
        },
        ButtonBinding {
            click: Click::Clock,
            mods: 0,
            button: 4,
            action: Action::Calendar,
        },
        ButtonBinding {
            click: Click::Clock,
            mods: 0,
            button: 5,
            action: Action::Calendar,
        },
        ButtonBinding {
            click: Click::Volume,
            mods: 0,
            button: 4,
            action: Action::VolumeStep(1),
        },
        ButtonBinding {
            click: Click::Screen,
            mods: 0,
            button: 4,
            action: Action::BrightnessStep(1),
        },
        ButtonBinding {
            click: Click::Volume,
            mods: 0,
            button: 5,
            action: Action::VolumeStep(-1),
        },
        ButtonBinding {
            click: Click::Screen,
            mods: 0,
            button: 5,
            action: Action::BrightnessStep(-1),
        },
    ],
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_structure_matches_defaults() {
        assert_eq!(DEFAULT_CONFIG.layouts.len(), 4);
        assert_eq!(DEFAULT_CONFIG.tags.len(), NUM_TAGS);
        assert_eq!(DEFAULT_CONFIG.border_px, 1);
        assert_eq!(DEFAULT_CONFIG.dpi, 96.0);
        assert_eq!(DEFAULT_CONFIG.bar_height, BASE_BAR_HEIGHT);
        assert_eq!(DEFAULT_CONFIG.master_factor, 0.50);
        assert_eq!(DEFAULT_CONFIG.refresh_rate, 60);
        assert_eq!(DEFAULT_CONFIG.font, "JetBrainsMono Nerd Font:size=14");
        assert_eq!(
            DEFAULT_CONFIG.workspace_font,
            "JetBrainsMono Nerd Font:size=14"
        );
        assert_eq!(DEFAULT_CONFIG.workspace_font_size, Some(14.0));
        assert_eq!(
            DEFAULT_CONFIG.layout_font,
            "JetBrainsMono Nerd Font:size=14"
        );
        assert_eq!(DEFAULT_CONFIG.systray_icon_size, 16);
        const {
            assert!(DEFAULT_CONFIG.systray_after_caps_lock);
            assert!(!DEFAULT_CONFIG.systray_centered);
            assert!(DEFAULT_CONFIG.dynamic_center_module);
            assert!(DEFAULT_CONFIG.systray_before_network);
        }
        assert!(!DEFAULT_CONFIG.caps_lock_centered_with_clock());
        assert_eq!(DEFAULT_CONFIG.systray_spacing, STATUS_ICON_GAP);
        assert_eq!(DEFAULT_CONFIG.systray_network_gap, STATUS_ICON_GAP);
        assert_eq!(DEFAULT_CONFIG.rules.len(), 1);
        assert!(!DEFAULT_CONFIG.keys.is_empty());
        assert!(!DEFAULT_CONFIG.buttons.is_empty());
    }

    #[test]
    fn caps_lock_joins_the_clock_only_in_dynamic_centred_mode() {
        let mut config = DEFAULT_CONFIG;
        config.clock_right = false;
        assert!(!config.caps_lock_centered_with_clock());
        config.caps_before_network = false;
        config.systray_after_caps_lock = false;
        assert!(config.caps_lock_centered_with_clock());

        config.dynamic_center_module = false;
        assert!(!config.caps_lock_centered_with_clock());

        config.dynamic_center_module = true;
        config.systray_after_caps_lock = true;
        assert!(!config.caps_lock_centered_with_clock());
    }

    #[test]
    fn bar_scale_tracks_height_and_handles_auto_height() {
        let mut config = DEFAULT_CONFIG;
        assert_eq!(config.bar_scale(), 1.0);
        config.bar_height = 17;
        assert_eq!(config.bar_scale(), 0.5);
        config.bar_height = 68;
        assert_eq!(config.bar_scale(), 2.0);
        config.bar_height = 0;
        assert_eq!(config.bar_scale(), 1.0);
    }

    #[test]
    fn terminal_choice_prefers_vexterm_and_falls_back_to_xterm() {
        assert_eq!(DEFAULT_TERMINAL, "xterm");
        assert_eq!(TERMINALS, &[OPTIONAL_TERMINAL, DEFAULT_TERMINAL][..]);
        assert_eq!(TERM, &[DEFAULT_TERMINAL][..]);
        assert_eq!(select_terminal(|name| name == "xterm"), "xterm");
        assert_eq!(select_terminal(|name| name == "vexterm"), "vexterm");
        assert_eq!(select_terminal(|_| true), "vexterm");
        assert_eq!(select_terminal(|_| false), DEFAULT_TERMINAL);
    }

    #[test]
    fn spawn_commands_have_no_stray_whitespace() {
        // A trailing space in argv[0] makes exec() fail to find the binary.
        for argv in [VOL_UP, VOL_DOWN, VOL_MUTE, BRIGHTER, DIMMER, TERM] {
            assert!(!argv.is_empty());
            assert!(!argv[0].starts_with(' ') && !argv[0].ends_with(' '));
        }
    }

    #[test]
    fn clicking_the_clock_opens_the_calendar() {
        assert!(DEFAULT_CONFIG.buttons.iter().any(|b| {
            b.click == Click::Clock && b.button == 1 && b.mods == 0 && b.action == Action::Calendar
        }));
    }

    #[test]
    fn clicking_the_network_label_opens_the_popup() {
        assert!(DEFAULT_CONFIG.buttons.iter().any(|b| {
            b.click == Click::Network && b.button == 1 && b.mods == 0 && b.action == Action::Network
        }));
    }

    #[test]
    fn each_status_icon_opens_its_own_popup() {
        for (click, action) in [
            (Click::Volume, Action::Volume),
            (Click::Battery, Action::Battery),
            (Click::Screen, Action::Screen),
            (Click::Power, Action::Power),
            (Click::Bluetooth, Action::Bluetooth),
        ] {
            assert!(DEFAULT_CONFIG
                .buttons
                .iter()
                .any(|b| b.click == click && b.button == 1 && b.mods == 0 && b.action == action));
        }
    }

    #[test]
    fn restart_is_alt_shift_r() {
        assert!(DEFAULT_CONFIG.keys.iter().any(|binding| {
            binding.mods == MODKEY | SHIFT
                && binding.key == XK_R
                && matches!(binding.action, Action::Restart)
        }));
    }

    #[test]
    fn launcher_button_opens_the_applications_menu() {
        assert!(DEFAULT_CONFIG.buttons.iter().any(|b| {
            b.click == Click::Launcher
                && b.button == 1
                && b.mods == 0
                && matches!(b.action, Action::Menu(MenuMode::Apps))
        }));
    }

    #[test]
    fn mod_g_toggles_the_gapped_tiling_layout() {
        assert!(DEFAULT_CONFIG
            .keys
            .iter()
            .any(|b| { b.mods == MODKEY && b.key == XK_G && b.action == Action::ToggleGaps }));
        // The gapped layout is configured, after the three original layouts so
        // their SetLayout indexes are unchanged.
        assert_eq!(DEFAULT_CONFIG.layouts[3], LayoutKind::ClockwiseGaps);
        assert_eq!(DEFAULT_CONFIG.layouts[0], LayoutKind::Clockwise);
        // No other binding uses Mod+g.
        assert_eq!(
            DEFAULT_CONFIG
                .keys
                .iter()
                .filter(|b| b.mods == MODKEY && b.key == XK_G)
                .count(),
            1
        );
    }

    #[test]
    fn dmenu_keys_open_the_native_menu() {
        assert!(DEFAULT_CONFIG.keys.iter().any(|binding| {
            binding.mods == MODKEY
                && binding.key == XK_P
                && matches!(binding.action, Action::Menu(MenuMode::Apps))
        }));
        assert!(DEFAULT_CONFIG.keys.iter().any(|binding| {
            binding.mods == MODKEY
                && binding.key == XK_O
                && matches!(binding.action, Action::Menu(MenuMode::Commands))
        }));
    }

    #[test]
    fn scratchpad_toggle_binding_and_command() {
        // The spawned command must produce the window the WM recognises.
        assert!(DEFAULT_CONFIG.scratchpad_cmd.contains(&SCRATCHPAD_TITLE));
        assert!(DEFAULT_CONFIG.keys.iter().any(|binding| {
            binding.mods == MODKEY
                && binding.key == XK_GRAVE
                && binding.action == Action::ToggleScratchpad
        }));
    }

    #[test]
    fn vacant_tag_toggle_binding() {
        const { assert!(!DEFAULT_CONFIG.hide_vacant_tags) }
        assert!(DEFAULT_CONFIG.keys.iter().any(|binding| {
            binding.mods == MODKEY
                && binding.key == XK_V
                && binding.action == Action::ToggleVacantTags
        }));
    }

    #[test]
    fn arrow_focus_and_workspace_cycle_bindings() {
        for (key, dir) in [
            (XK_LEFT, Direction::Left),
            (XK_RIGHT, Direction::Right),
            (XK_UP, Direction::Up),
            (XK_DOWN, Direction::Down),
        ] {
            assert!(
                DEFAULT_CONFIG.keys.iter().any(|binding| {
                    binding.mods == MODKEY
                        && binding.key == key
                        && binding.action == Action::FocusDirection(dir)
                }),
                "missing Alt+arrow binding for {dir:?}"
            );
        }
        assert!(DEFAULT_CONFIG.keys.iter().any(|binding| {
            binding.mods == MODKEY
                && binding.key == XK_TAB
                && binding.action == Action::CycleWorkspace(1)
        }));
        assert!(DEFAULT_CONFIG.keys.iter().any(|binding| {
            binding.mods == MODKEY | SHIFT
                && binding.key == XK_TAB
                && binding.action == Action::CycleWorkspace(-1)
        }));
    }

    #[test]
    fn tag_keys_are_complete() {
        for tag in 0..NUM_TAGS {
            let keys = tag_keys(tag);
            assert_eq!(keys[0].action, Action::ViewTag(1 << tag));
            assert_eq!(keys[1].action, Action::ToggleViewTag(1 << tag));
            assert_eq!(keys[2].action, Action::Tag(1 << tag));
            assert_eq!(keys[3].action, Action::ToggleTag(1 << tag));
            for k in keys {
                assert_eq!(k.key, XK_1 + tag as u32);
            }
        }
    }
}
