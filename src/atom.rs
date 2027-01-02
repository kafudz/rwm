//! Atom interning and typed property access on top of `x11rb`.

#![allow(clippy::cast_possible_truncation)]
use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, PropMode, Window};
use x11rb::rust_connection::RustConnection;

#[derive(Debug, Clone, Copy)]
pub struct Atoms {
    pub wm_name: Atom,
    pub wm_class: Atom,
    pub wm_hints: Atom,
    pub wm_normal_hints: Atom,
    pub wm_transient_for: Atom,
    pub wm_protocols: Atom,
    pub wm_delete_window: Atom,
    pub wm_take_focus: Atom,
    pub wm_state: Atom,
    pub wm_change_state: Atom,
    pub net_supported: Atom,
    pub net_client_list: Atom,
    pub net_client_list_stacking: Atom,
    pub net_active_window: Atom,
    pub net_current_desktop: Atom,
    /// Root property: the tag set selected on each monitor, so a restart can
    /// show the same workspaces again.
    pub dwm_selected_tags: Atom,
    pub net_number_of_desktops: Atom,
    pub net_desktop_names: Atom,
    pub net_workarea: Atom,
    pub net_wm_name: Atom,
    pub net_wm_state: Atom,
    pub net_wm_state_fullscreen: Atom,
    pub net_wm_state_hidden: Atom,
    pub net_wm_state_demands_attention: Atom,
    pub net_wm_window_type: Atom,
    pub net_wm_window_type_normal: Atom,
    pub net_wm_window_type_dock: Atom,
    pub net_wm_window_type_dialog: Atom,
    /// Types whose windows choose their own position: menus, tooltips and the
    /// like.
    pub self_placed_types: [Atom; 8],
    pub screen_on_secs: Atom,
    pub restart: Atom,
    pub net_wm_desktop: Atom,
    pub net_close_window: Atom,
    pub net_supporting_wm_check: Atom,
    pub net_system_tray_s0: Atom,
    pub net_system_tray_opcode: Atom,
    pub net_system_tray_orientation: Atom,
    pub manager: Atom,
    pub xembed: Atom,
    pub xembed_info: Atom,
    /// Internal: a built-in popup relays its dismissing outside click
    /// (root x/y, button, state, time) so the WM can retarget bar clicks.
    pub popup_click: Atom,
    pub utf8_string: Atom,
    pub cardinal: Atom,
    pub window: Atom,
    pub atom: Atom,
    pub string: Atom,
    /// Private property the clock ticker thread touches on the root window
    /// once a minute to wake the event loop for a clock redraw.
    pub clock_tick: Atom,
    /// Root-window property carrying the network label published by the
    /// ticker thread.
    pub network_status: Atom,
    /// Root property carrying the latest Polybar-inspired system module text.
    pub system_status: Atom,
    /// Root property listing docked tray icon windows, so a restarted WM
    /// can re-adopt icons whose apps clear `_XEMBED_INFO` when their tray
    /// host window dies.
    pub rwm_tray_icons: Atom,
}

impl Atoms {
    pub fn new(conn: &RustConnection) -> Result<Self> {
        Ok(Self {
            wm_name: intern(conn, b"WM_NAME")?,
            wm_class: intern(conn, b"WM_CLASS")?,
            wm_hints: intern(conn, b"WM_HINTS")?,
            wm_normal_hints: intern(conn, b"WM_NORMAL_HINTS")?,
            wm_transient_for: intern(conn, b"WM_TRANSIENT_FOR")?,
            wm_protocols: intern(conn, b"WM_PROTOCOLS")?,
            wm_delete_window: intern(conn, b"WM_DELETE_WINDOW")?,
            wm_take_focus: intern(conn, b"WM_TAKE_FOCUS")?,
            wm_state: intern(conn, b"WM_STATE")?,
            wm_change_state: intern(conn, b"WM_CHANGE_STATE")?,
            net_supported: intern(conn, b"_NET_SUPPORTED")?,
            net_client_list: intern(conn, b"_NET_CLIENT_LIST")?,
            net_client_list_stacking: intern(conn, b"_NET_CLIENT_LIST_STACKING")?,
            net_active_window: intern(conn, b"_NET_ACTIVE_WINDOW")?,
            net_current_desktop: intern(conn, b"_NET_CURRENT_DESKTOP")?,
            dwm_selected_tags: intern(conn, b"_RWM_SELECTED_TAGS")?,
            net_number_of_desktops: intern(conn, b"_NET_NUMBER_OF_DESKTOPS")?,
            net_desktop_names: intern(conn, b"_NET_DESKTOP_NAMES")?,
            net_workarea: intern(conn, b"_NET_WORKAREA")?,
            net_wm_name: intern(conn, b"_NET_WM_NAME")?,
            net_wm_state: intern(conn, b"_NET_WM_STATE")?,
            net_wm_state_fullscreen: intern(conn, b"_NET_WM_STATE_FULLSCREEN")?,
            net_wm_state_hidden: intern(conn, b"_NET_WM_STATE_HIDDEN")?,
            net_wm_state_demands_attention: intern(conn, b"_NET_WM_STATE_DEMANDS_ATTENTION")?,
            net_wm_window_type: intern(conn, b"_NET_WM_WINDOW_TYPE")?,
            net_wm_window_type_normal: intern(conn, b"_NET_WM_WINDOW_TYPE_NORMAL")?,
            net_wm_window_type_dock: intern(conn, b"_NET_WM_WINDOW_TYPE_DOCK")?,
            net_wm_window_type_dialog: intern(conn, b"_NET_WM_WINDOW_TYPE_DIALOG")?,
            screen_on_secs: intern(conn, crate::screen_time::PROPERTY)?,
            restart: intern(conn, crate::display::RESTART_PROPERTY)?,
            self_placed_types: [
                intern(conn, b"_NET_WM_WINDOW_TYPE_MENU")?,
                intern(conn, b"_NET_WM_WINDOW_TYPE_POPUP_MENU")?,
                intern(conn, b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU")?,
                intern(conn, b"_NET_WM_WINDOW_TYPE_TOOLTIP")?,
                intern(conn, b"_NET_WM_WINDOW_TYPE_NOTIFICATION")?,
                intern(conn, b"_NET_WM_WINDOW_TYPE_COMBO")?,
                intern(conn, b"_NET_WM_WINDOW_TYPE_UTILITY")?,
                intern(conn, b"_NET_WM_WINDOW_TYPE_TOOLBAR")?,
            ],
            net_wm_desktop: intern(conn, b"_NET_WM_DESKTOP")?,
            net_close_window: intern(conn, b"_NET_CLOSE_WINDOW")?,
            net_supporting_wm_check: intern(conn, b"_NET_SUPPORTING_WM_CHECK")?,
            net_system_tray_s0: intern(conn, b"_NET_SYSTEM_TRAY_S0")?,
            net_system_tray_opcode: intern(conn, b"_NET_SYSTEM_TRAY_OPCODE")?,
            net_system_tray_orientation: intern(conn, b"_NET_SYSTEM_TRAY_ORIENTATION")?,
            manager: intern(conn, b"MANAGER")?,
            xembed: intern(conn, b"_XEMBED")?,
            xembed_info: intern(conn, b"_XEMBED_INFO")?,
            popup_click: intern(conn, b"_RWM_POPUP_CLICK")?,
            utf8_string: intern(conn, b"UTF8_STRING")?,
            cardinal: AtomEnum::CARDINAL.into(),
            window: AtomEnum::WINDOW.into(),
            atom: AtomEnum::ATOM.into(),
            string: AtomEnum::STRING.into(),
            clock_tick: intern(conn, b"_RWM_CLOCK_TICK")?,
            network_status: intern(conn, b"_RWM_NETWORK")?,
            system_status: intern(conn, b"_RWM_SYSTEM_STATUS")?,
            rwm_tray_icons: intern(conn, b"_RWM_TRAY_ICONS")?,
        })
    }

    /// Write a format-32 property with an explicit type atom. X11 format-32
    /// values are serialised in the client's native byte order.
    pub(crate) fn set_u32_as<C: Connection>(
        &self,
        conn: &C,
        window: Window,
        property: Atom,
        type_: Atom,
        values: &[u32],
    ) -> Result<()> {
        let mut bytes = Vec::with_capacity(values.len() * 4);
        for v in values {
            bytes.extend_from_slice(&v.to_ne_bytes());
        }
        conn.change_property(
            PropMode::REPLACE,
            window,
            property,
            type_,
            32,
            values.len() as u32,
            &bytes,
        )?;
        Ok(())
    }

    /// CARDINAL properties: `_NET_CURRENT_DESKTOP`, work areas, etc.
    pub fn set_u32<C: Connection>(
        &self,
        conn: &C,
        window: Window,
        property: Atom,
        values: &[u32],
    ) -> Result<()> {
        self.set_u32_as(conn, window, property, self.cardinal, values)
    }

    /// ATOM properties: `_NET_SUPPORTED`, `_NET_WM_STATE`.
    pub fn set_atom<C: Connection>(
        &self,
        conn: &C,
        window: Window,
        property: Atom,
        values: &[Atom],
    ) -> Result<()> {
        self.set_u32_as(conn, window, property, self.atom, values)
    }

    /// WINDOW properties: `_NET_ACTIVE_WINDOW`, `_NET_SUPPORTING_WM_CHECK`.
    pub fn set_window<C: Connection>(
        &self,
        conn: &C,
        window: Window,
        property: Atom,
        values: &[Window],
    ) -> Result<()> {
        self.set_u32_as(conn, window, property, self.window, values)
    }

    /// Write an 8-bit string property with an explicit type atom.
    pub fn set_text<C: Connection>(
        &self,
        conn: &C,
        window: Window,
        property: Atom,
        type_: Atom,
        value: &[u8],
    ) -> Result<()> {
        conn.change_property(
            PropMode::REPLACE,
            window,
            property,
            type_,
            8,
            value.len() as u32,
            value,
        )?;
        Ok(())
    }

    pub fn set_utf8<C: Connection>(
        &self,
        conn: &C,
        window: Window,
        property: Atom,
        value: &str,
    ) -> Result<()> {
        self.set_text(conn, window, property, self.utf8_string, value.as_bytes())
    }

    pub fn delete<C: Connection>(&self, conn: &C, window: Window, property: Atom) -> Result<()> {
        conn.delete_property(window, property)?;
        Ok(())
    }

    /// Read a text property, preferring UTF8_STRING over legacy STRING.
    pub fn get_text<C: Connection>(&self, conn: &C, window: Window, property: Atom) -> String {
        self.get_text_opt(conn, window, property)
            .unwrap_or_default()
    }

    /// Like [`Self::get_text`], but distinguishes a missing property from one
    /// that is present with a blank value.
    pub fn get_text_opt<C: Connection>(
        &self,
        conn: &C,
        window: Window,
        property: Atom,
    ) -> Option<String> {
        for type_ in [self.utf8_string, self.string] {
            let reply = conn
                .get_property(false, window, property, type_, 0, 1024)
                .ok()
                .and_then(|c| c.reply().ok());
            if let Some(reply) = reply {
                if !reply.value.is_empty() {
                    let end = reply
                        .value
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(reply.value.len());
                    return Some(
                        String::from_utf8_lossy(&reply.value[..end])
                            .trim()
                            .to_string(),
                    );
                }
            }
        }
        None
    }

    /// Read a 32-bit property regardless of its declared atom type. X11
    /// properties such as `_NET_WM_STATE` use ATOM, `WM_NORMAL_HINTS` uses
    /// WM_SIZE_HINTS and `_NET_WM_DESKTOP` uses CARDINAL; requesting a fixed
    /// type would make all but one of those reads fail with BadMatch.
    pub fn get_u32<C: Connection>(&self, conn: &C, window: Window, property: Atom) -> Vec<u32> {
        conn.get_property(false, window, property, AtomEnum::ANY, 0, 1024)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    pub fn get_first_u32<C: Connection>(
        &self,
        conn: &C,
        window: Window,
        property: Atom,
    ) -> Option<u32> {
        self.get_u32(conn, window, property).into_iter().next()
    }

    /// `WM_CLASS` is a pair of NUL-separated strings: instance, class.
    ///
    /// Read the property exactly once. The previous implementation first ran
    /// the generic text reader (up to two round-trips) and then re-read the
    /// same property, tripling the round-trips for a lookup that happens for
    /// every window event.
    pub fn get_wm_class<C: Connection>(&self, conn: &C, window: Window) -> (String, String) {
        let bytes = conn
            .get_property(false, window, self.wm_class, AtomEnum::ANY, 0, 1024)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.value)
            .unwrap_or_default();
        parse_wm_class(&bytes)
    }
}

/// Split `WM_CLASS` into its two NUL-terminated fields without discarding
/// empty fields. Toolkits such as egui/Veytune set `("\0VeyTune\0")`, where
/// filtering empty parts would shift the class into the instance slot and
/// leave the class empty.
fn parse_wm_class(bytes: &[u8]) -> (String, String) {
    let mut parts = bytes.split(|&b| b == 0);
    let text = |part: Option<&[u8]>| {
        part.map(|part| String::from_utf8_lossy(part).into_owned())
            .unwrap_or_default()
    };
    let instance = text(parts.next());
    let class = text(parts.next());
    (instance, class)
}

fn intern(conn: &RustConnection, name: &[u8]) -> Result<Atom> {
    Ok(conn.intern_atom(false, name)?.reply()?.atom)
}

#[cfg(test)]
mod tests {
    use super::parse_wm_class;

    #[test]
    fn wm_class_keeps_an_empty_instance_field() {
        assert_eq!(
            parse_wm_class(b"\0VeyTune\0"),
            (String::new(), "VeyTune".to_string())
        );
    }

    #[test]
    fn wm_class_parses_the_normal_pair_and_short_values() {
        assert_eq!(
            parse_wm_class(b"firefox\0Firefox\0"),
            ("firefox".to_string(), "Firefox".to_string())
        );
        assert_eq!(
            parse_wm_class(b"only-instance\0"),
            ("only-instance".to_string(), String::new())
        );
        assert_eq!(parse_wm_class(b""), (String::new(), String::new()));
    }
}
