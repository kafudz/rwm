//! Key/button bindings and the keyboard map used to translate keycodes.

// X11 modifier masks (from X.h).
pub const SHIFT: u16 = 1 << 0;
pub const LOCK: u16 = 1 << 1; // Caps Lock
pub const CONTROL: u16 = 1 << 2;
/// `config.def.h` uses Mod1 (Alt) as MODKEY.
pub const MODKEY: u16 = 1 << 3;
pub const MOD2: u16 = 1 << 4; // Num Lock
pub const MOD3: u16 = 1 << 5;
pub const MOD4: u16 = 1 << 6;
pub const MOD5: u16 = 1 << 7;
/// Strip the lock modifiers before matching bindings.
pub const CLEANMASK: u16 = 0xff & !(LOCK | MOD2);

// Keysyms (from X11/keysymdef.h and X11/XF86keysym.h).
pub const XK_SPACE: u32 = 0x0020;
pub const XK_COMMA: u32 = 0x002c;
pub const XK_PERIOD: u32 = 0x002e;
pub const XK_0: u32 = 0x0030;
pub const XK_1: u32 = 0x0031;
pub const XK_2: u32 = 0x0032;
pub const XK_3: u32 = 0x0033;
pub const XK_4: u32 = 0x0034;
pub const XK_5: u32 = 0x0035;
pub const XK_6: u32 = 0x0036;
pub const XK_7: u32 = 0x0037;
pub const XK_8: u32 = 0x0038;
pub const XK_9: u32 = 0x0039;
pub const XK_GRAVE: u32 = 0x0060;
pub const XK_B: u32 = 0x0062;
pub const XK_C: u32 = 0x0063;
pub const XK_D: u32 = 0x0064;
pub const XK_F: u32 = 0x0066;
pub const XK_G: u32 = 0x0067;
pub const XK_H: u32 = 0x0068;
pub const XK_I: u32 = 0x0069;
pub const XK_J: u32 = 0x006a;
pub const XK_K: u32 = 0x006b;
pub const XK_L: u32 = 0x006c;
pub const XK_M: u32 = 0x006d;
pub const XK_O: u32 = 0x006f;
pub const XK_P: u32 = 0x0070;
pub const XK_Q: u32 = 0x0071;
pub const XK_R: u32 = 0x0072;
pub const XK_T: u32 = 0x0074;
pub const XK_V: u32 = 0x0076;
pub const XK_Z: u32 = 0x007a;
pub const XK_TAB: u32 = 0xff09;
pub const XK_RETURN: u32 = 0xff0d;
pub const XK_PRINT: u32 = 0xff61;
pub const XK_LEFT: u32 = 0xff51;
pub const XK_UP: u32 = 0xff52;
pub const XK_RIGHT: u32 = 0xff53;
pub const XK_DOWN: u32 = 0xff54;

pub const XF86_MON_BRIGHTNESS_DOWN: u32 = 0x1008_ff03;
pub const XF86_MON_BRIGHTNESS_UP: u32 = 0x1008_ff02;
pub const XF86_AUDIO_LOWER_VOLUME: u32 = 0x1008_ff11;
pub const XF86_AUDIO_MUTE: u32 = 0x1008_ff12;
pub const XF86_AUDIO_RAISE_VOLUME: u32 = 0x1008_ff13;

/// Dataset shown by the native menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuMode {
    /// Freedesktop `.desktop` applications.
    Apps,
    /// Executables found on `PATH`, replacing `dmenu_run`.
    Commands,
}

impl MenuMode {
    pub const fn as_arg(self) -> &'static str {
        match self {
            Self::Apps => "apps",
            Self::Commands => "commands",
        }
    }

    pub const fn parse(value: &str) -> Option<Self> {
        if str_eq(value, "apps") {
            Some(Self::Apps)
        } else if str_eq(value, "commands") {
            Some(Self::Commands)
        } else {
            None
        }
    }

    /// Label drawn in the menu input row.
    pub const fn prompt(self) -> &'static str {
        match self {
            Self::Apps => "Applications > ",
            Self::Commands => "Commands > ",
        }
    }
}

const fn str_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut i = 0;
    while i < left.len() {
        if left[i] != right[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// What a key or button press does. Kept data-only so it is `Copy` and cheap
/// to store in the static configuration tables.
/// Cardinal direction for [`Action::FocusDirection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    /// Execute an external program (`argv[0]` is the program).
    Spawn(&'static [&'static str]),
    /// Open the built-in Rust application menu.
    Menu(MenuMode),
    /// Open the built-in month-calendar popup.
    Calendar,
    /// Open the network popup (status, Wi-Fi, connection editor).
    Network,
    /// Open the volume slider popup.
    Volume,
    /// Scroll wheel over the volume icon: one step up (1) or down (-1).
    VolumeStep(i8),
    /// Scroll wheel over the screen icon: brightness up (1) or down (-1).
    BrightnessStep(i8),
    /// Open the battery popup.
    Battery,
    /// Open the brightness and screen-on time popup.
    Screen,
    /// Open the power popup from the power button.
    Power,
    /// Open the Bluetooth section of the network popup.
    Bluetooth,
    ToggleBar,
    /// Toggle hiding tags with no windows in the bar.
    ToggleVacantTags,
    FocusStack(i32),
    /// Focus the nearest visible window in a cardinal direction.
    FocusDirection(Direction),
    /// View the next (`+1`) or previous (`-1`) workspace, cyclically.
    CycleWorkspace(i32),
    IncNmMaster(i32),
    SetMFact(f32),
    Zoom,
    MoveMouse,
    ResizeMouse,
    /// 0 means "all tags"; other values are tag bitmasks.
    ViewTag(u32),
    ToggleViewTag(u32),
    Tag(u32),
    ToggleTag(u32),
    KillClient,
    /// Disconnect the focused client without asking, for a hung application.
    ForceKillClient,
    /// Index into `Config::layouts`.
    SetLayout(usize),
    NextLayout,
    /// Switch between plain tiling and tiling with window gaps. From any other
    /// layout it selects the gapped one.
    ToggleGaps,
    ToggleFloating,
    /// Show or hide the scratchpad terminal, spawning it on first use.
    ToggleScratchpad,
    FocusMon(i32),
    TagMon(i32),
    Refresh,
    Restart,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyBinding {
    pub mods: u16,
    pub key: u32,
    pub action: Action,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Click {
    TagBar,
    LayoutSymbol,
    StatusText,
    /// The clock drawn in the centre of the bar.
    Clock,
    /// The application launcher button, right of the systray (when present)
    /// and the Caps Lock indicator.
    Launcher,
    /// The network status icon at the right of the bar.
    Network,
    /// The volume icon in the status cluster.
    Volume,
    /// The battery icon in the status cluster.
    Battery,
    /// The screen icon: brightness and screen-on time.
    Screen,
    /// The power button at the right edge of the status cluster.
    Power,
    /// The Bluetooth icon in the status cluster.
    Bluetooth,
    WinTitle,
    ClientWin,
    RootWin,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ButtonBinding {
    pub click: Click,
    pub mods: u16,
    pub button: u8,
    pub action: Action,
}

/// The keymap returned by `GetKeyboardMapping`, indexed as
/// `(keycode - min_keycode) * keysyms_per_code + level`.
#[derive(Debug, Clone)]
pub struct KeyMap {
    pub min_keycode: u8,
    pub keysyms_per_code: u8,
    pub keysyms: Vec<u32>,
}

impl KeyMap {
    pub fn new(min_keycode: u8, keysyms_per_code: u8, keysyms: Vec<u32>) -> Self {
        Self {
            min_keycode,
            keysyms_per_code,
            keysyms,
        }
    }

    /// Look up the keysym for a keycode and shift level (0 = unshifted).
    pub fn lookup(&self, keycode: u8, level: u8) -> Option<u32> {
        if keycode < self.min_keycode || level >= self.keysyms_per_code {
            return None;
        }
        let per = self.keysyms_per_code as usize;
        let offset = (keycode - self.min_keycode) as usize;
        let idx = offset.checked_mul(per)?.checked_add(level as usize)?;
        self.keysyms.get(idx).copied().filter(|&s| s != 0)
    }

    /// Effective keysym for a key event: shift level 1 when Shift is held
    /// or Caps Lock is on for an alphabetic key, falling back to level 0.
    /// Password and search input must use this — level 0 alone types
    /// uppercase letters and shifted symbols wrong.
    pub fn lookup_for_event(&self, keycode: u8, state: u16) -> Option<u32> {
        let caps_letter = state & LOCK != 0
            && self
                .lookup(keycode, 0)
                .and_then(char::from_u32)
                .is_some_and(char::is_alphabetic);
        let level = u8::from(state & SHIFT != 0 || caps_letter);
        self.lookup(keycode, level)
            .or_else(|| self.lookup(keycode, 0))
    }

    /// All keycodes producing `keysym` at any level. dwm grabs one keycode per
    /// binding and then matches against the keysym selected by the event state.
    pub fn codes_for(&self, keysym: u32) -> Vec<u8> {
        if keysym == 0 || self.keysyms_per_code == 0 {
            return Vec::new();
        }
        let per = self.keysyms_per_code as usize;
        let mut out = Vec::new();
        for (i, &sym) in self.keysyms.iter().enumerate() {
            if sym == keysym {
                let code_offset = i / per;
                if let Ok(offset_u8) = u8::try_from(code_offset) {
                    if let Some(code) = self.min_keycode.checked_add(offset_u8) {
                        if !out.contains(&code) {
                            out.push(code);
                        }
                    }
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keymap_lookup_and_reverse() {
        let map = KeyMap::new(8, 2, vec![XK_1, 0x21, XK_2, 0x40]);
        assert_eq!(map.lookup(8, 0), Some(XK_1));
        assert_eq!(map.lookup(8, 1), Some(0x21));
        assert_eq!(map.lookup(7, 0), None);
        assert_eq!(map.lookup(8, 2), None);
        assert_eq!(map.codes_for(XK_2), vec![9]);
        assert_eq!(map.codes_for(0x40), vec![9]);
    }

    #[test]
    fn cleanmask_drops_locks() {
        assert_eq!(CLEANMASK & LOCK, 0);
        assert_eq!(CLEANMASK & MOD2, 0);
        assert_eq!((MODKEY | SHIFT | LOCK) & CLEANMASK, MODKEY | SHIFT);
    }

    #[test]
    fn menu_modes_round_trip() {
        for mode in [MenuMode::Apps, MenuMode::Commands] {
            assert_eq!(MenuMode::parse(mode.as_arg()), Some(mode));
            assert!(!mode.prompt().is_empty());
        }
        assert_eq!(MenuMode::parse("dmenu"), None);
    }
}
