//! System tray / XEmbed support, implemented with `x11rb` (no unsafe FFI).
//!
//! Stability rules enforced here:
//! * A tray that failed to acquire the selection owns **no X resources** and
//!   never issues requests (the old code kept a destroyed window id and
//!   unmapped it on every refresh).
//! * Docking is transactional: a failure rolls the icon back out instead of
//!   leaving a half-docked entry that errors on every layout pass.
//! * Icons that fight the tray by repeatedly unmapping themselves are
//!   deactivated after a bounded number of retries, so a misbehaving app
//!   cannot pin the WM at 100% CPU.

#![allow(clippy::cast_possible_truncation)]
use std::time::{Duration, Instant};

use anyhow::Result;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask,
    PropMode, SetMode, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::atom::Atoms;
use crate::config::Config;
use crate::monitor::Monitor;
use crate::util::{clamp_u16, Rect};

pub const SYSTEM_TRAY_REQUEST_DOCK: u32 = 0;
pub const XEMBED_EMBEDDED_NOTIFY: u32 = 0;
pub const XEMBED_WINDOW_ACTIVATE: u32 = 1;
pub const XEMBED_WINDOW_DEACTIVATE: u32 = 2;
pub const XEMBED_FOCUS_IN: u32 = 4;
pub const XEMBED_VERSION: u32 = 0;
pub const XEMBED_MAPPED: u32 = 1;

/// Self-unmap retries before the tray stops re-mapping a fighting icon.
const UNMAP_STRIKE_LIMIT: u8 = 3;
/// Strikes older than this decay, so a legitimate hide much later still works.
const UNMAP_STRIKE_WINDOW: Duration = Duration::from_secs(2);

/// Scale tray metrics from 96-DPI units and the configured bar-height ratio.
fn tray_scaled_px(config: &Config, base: u32) -> u32 {
    if base == 0 {
        return 0;
    }
    let scale = crate::font::dpi_scale(config.dpi) * config.bar_scale();
    ((base as f32) * scale).round().max(1.0) as u32
}

/// Keep tray icons inside the bar's vertical content area. A zero `bar_height`
/// means the main bar derives its height from the font, so retain the preferred
/// icon size and let the final bar geometry constrain placement.
fn tray_icon_limit(config: &Config) -> u32 {
    let preferred = tray_scaled_px(config, config.systray_icon_size);
    if config.bar_height == 0 {
        return preferred;
    }
    let dpi = if config.dpi.is_finite() && config.dpi > 0.0 {
        config.dpi
    } else {
        crate::config::DEFAULT_DPI
    };
    let bar_height = ((config.bar_height as f32) * crate::font::dpi_scale(dpi))
        .round()
        .max(1.0) as u32;
    let inset = tray_scaled_px(config, 6);
    preferred.min(bar_height.saturating_sub(inset).max(1))
}

fn tray_spacing(config: &Config) -> u32 {
    tray_scaled_px(config, config.systray_spacing)
}

/// The after-Caps and legacy centered-clock modes measure their outer gap to
/// the first visible icon, so neither adds another leading inset. Far-right
/// legacy placement retains the original left-hand tray padding.
fn tray_leading_spacing(config: &Config) -> u32 {
    if config.systray_after_caps_lock_active() || config.systray_centered {
        0
    } else {
        tray_spacing(config)
    }
}

fn tray_network_gap(config: &Config) -> u32 {
    tray_scaled_px(config, config.systray_network_gap)
}
/// Left edge of the tray window in screen coordinates. In centred mode,
/// `network_left` is the first right-side control's left edge (normally MENU),
/// so the tray is kept clear of the whole control cluster. In legacy mode it
/// retains its historical meaning: the status-label cluster's left edge.
fn tray_x(
    mon: Rect,
    total: u32,
    status_width: u32,
    network_left: Option<i32>,
    caps_right: Option<i32>,
    clock_text_right: Option<i32>,
    config: &Config,
) -> Option<i32> {
    let total = total.min(mon.w);
    if config.systray_after_caps_lock_active() {
        let caps_right = caps_right?;
        let gap = tray_network_gap(config).min(i32::MAX as u32) as i32;
        // `caps_right` is relative to the bar, while the tray window is
        // configured in root-window coordinates. Convert only after checking
        // that the complete slot fits the target monitor.
        let local_x = caps_right.saturating_add(gap);
        let local_right = local_x.saturating_add(total.min(i32::MAX as u32) as i32);
        if local_x < 0 || local_right > mon.w.min(i32::MAX as u32) as i32 {
            return None;
        }
        return Some(mon.x.saturating_add(local_x));
    }
    if config.systray_centered {
        let monitor_width = mon.w.min(i32::MAX as u32) as i32;
        let tray_width = total.min(i32::MAX as u32) as i32;
        let gap = tray_network_gap(config).min(i32::MAX as u32) as i32;
        // A centred tray must have a valid clock anchor from the shared
        // Caps/clock/tray layout. `None` means the combined group did not fit;
        // hiding the tray is safer than guessing a midpoint and overlapping.
        let clock_right = clock_text_right?;
        let left = clock_right.saturating_add(gap);
        let controls_left = network_left
            .unwrap_or(monitor_width)
            .clamp(0, monitor_width);
        let right = controls_left.saturating_sub(gap);

        // Do not let the overlay tray cover the clock or clickable status
        // controls on narrower monitors. It is hidden until the full icon
        // strip fits in the interval to the clock's right.
        if left < 0 || left.saturating_add(tray_width) > right {
            return None;
        }
        return Some(mon.x.saturating_add(left));
    }
    let right = mon
        .x
        .saturating_add(mon.w.min(i32::MAX as u32) as i32)
        .saturating_sub(total.min(i32::MAX as u32) as i32);
    if !config.systray_before_network {
        return Some(right.max(mon.x));
    }
    let gap = tray_network_gap(config).min(i32::MAX as u32) as i32;
    let total = total.min(i32::MAX as u32) as i32;
    let status_width = status_width.min(mon.w) as i32;
    let status_gap = if status_width > 0 {
        tray_scaled_px(config, config.status_gap).min(mon.w) as i32
    } else {
        0
    };
    let fallback = right - status_width - status_gap - gap;
    let before_network = network_left
        .map(|left| mon.x + left - total - gap)
        .unwrap_or(fallback);
    Some(before_network.clamp(mon.x, right.max(mon.x)))
}

#[derive(Debug, Clone)]
pub struct Icon {
    pub window: Window,
    pub width: u32,
    pub height: u32,
    /// XEmbed's mapped flag: an inactive icon is kept in the tray window but
    /// is unmapped and excluded from the reserved bar width.
    pub active: bool,
    /// Consecutive self-unmaps inside `UNMAP_STRIKE_WINDOW`. Bounds the
    /// map/unmap ping-pong some apps produce instead of updating `_XEMBED_INFO`.
    unmap_strikes: u8,
    last_unmap: Option<Instant>,
}

type AppliedLayout = (
    usize,
    Rect,
    u32,
    Option<i32>,
    Option<i32>,
    Option<i32>,
    i32,
    Vec<(Window, u32, u32, bool)>,
);

/// Everything `Systray::refresh` needs besides the tray itself: the
/// connection, monitors, bar metrics and the layout anchors (status
/// cluster left edge, Caps right edge, clock text right edge).
pub struct TrayRefresh<'a> {
    pub conn: &'a RustConnection,
    pub monitors: &'a [Monitor],
    pub focused: usize,
    pub config: &'a Config,
    pub bar_height: u32,
    pub text_center_y: i32,
    pub status_width: u32,
    pub controls_left: Option<i32>,
    pub caps_right: Option<i32>,
    pub clock_text_right: Option<i32>,
}

#[derive(Debug)]
pub struct Systray {
    pub window: Window,
    pub icons: Vec<Icon>,
    pub failed: bool,
    /// Set when a dock request arrives and icons need re-laying out.
    pub dirty: bool,
    /// Last geometry/icon set applied to X, so refresh after a layout or tag
    /// change does not generate another Configure/MapNotify storm.
    applied: Option<AppliedLayout>,
    /// Icon windows last written to the `_RWM_TRAY_ICONS` root property.
    published_icons: Vec<Window>,
}

/// Serialise a 32-bit `ClientMessage` event for `x11rb::send_event`.
pub fn client_message_bytes(window: Window, message_type: u32, data: [u32; 5]) -> [u8; 32] {
    let mut event = [0u8; 32];
    event[0] = 33; // ClientMessage
    event[1] = 32; // 32-bit format
    event[4..8].copy_from_slice(&window.to_ne_bytes());
    event[8..12].copy_from_slice(&message_type.to_ne_bytes());
    for (i, value) in data.iter().enumerate() {
        event[12 + i * 4..16 + i * 4].copy_from_slice(&value.to_ne_bytes());
    }
    event
}

fn send_xembed(
    conn: &RustConnection,
    atoms: &Atoms,
    icon: Window,
    code: u32,
    tray: Window,
) -> Result<()> {
    let event = client_message_bytes(
        icon,
        atoms.xembed,
        [x11rb::CURRENT_TIME, code, 0, tray, XEMBED_VERSION],
    );
    conn.send_event(false, icon, EventMask::NO_EVENT, event)?;
    Ok(())
}

fn set_icon_state(conn: &RustConnection, atoms: &Atoms, icon: Window, active: bool) -> Result<()> {
    // WM_STATE: NormalState (1) or WithdrawnState (0), icon window None.
    atoms.set_u32_as(
        conn,
        icon,
        atoms.wm_state,
        atoms.wm_state,
        &[u32::from(active), 0],
    )
}

pub(crate) fn xembed_flags(atoms: &Atoms, conn: &RustConnection, window: Window) -> Option<u32> {
    let values = atoms.get_u32(conn, window, atoms.xembed_info);
    if values.len() >= 2 {
        Some(values[1])
    } else {
        None
    }
}

/// Scale an icon to fit `max_size` height, preserving aspect ratio.
/// Pure integer math in `u64`: no floating point, no overflow, deterministic.
/// Scale an icon to exactly `max_size` pixels high (preserving aspect),
/// whether that means shrinking a large source or growing a tiny one.
/// Growing matters: GtkStatusIcon plugs (e.g. LocalSend's) start life at
/// 1x1 and send resize requests for that size; capping at the initial
/// geometry would pin such icons at 1x1 — a dot in the bar.
fn compute_icon_size(geom_w: u16, geom_h: u16, max_size: u32) -> (u32, u32) {
    let gw = u64::from(geom_w).max(1);
    let gh = u64::from(geom_h).max(1);
    let h = max_size.max(1);
    // Cap the width at 8× the height: degenerate sources (e.g. 65535×1)
    // must not reserve a screen-wide slot in the bar.
    let max_w = u64::from(h).saturating_mul(8).min(u64::from(u16::MAX));
    let w = ((u64::from(h) * gw + gh / 2) / gh).clamp(1, max_w) as u32;
    (w, h)
}

/// Position an embedded tray icon around the main font's visible cap-height
/// centre. This aligns image-based tray symbols with the actual text ink rather
/// than the larger font line box.
fn tray_icon_y(bar_height: u32, icon_height: u32, text_center_y: i32) -> i32 {
    let max_y = bar_height.saturating_sub(icon_height) as i64;
    let desired = text_center_y as i64 - (icon_height as i64 / 2);
    desired.clamp(0, max_y).min(i32::MAX as i64) as i32
}

/// Upper bound on docked tray icons. Any X client can send dock requests, so
/// an unbounded list would let a misbehaving program grow memory and make
/// every tray refresh issue more X requests.
const MAX_TRAY_ICONS: usize = 64;

/// The bar colour with full alpha. A 32-bit icon (Qt applications such as
/// ZapZap) is blended over the tray; without alpha its background adds the
/// colour a second time and shows as a lighter square. 24-bit windows ignore
/// the top byte.
fn icon_background(rgb: u32) -> u32 {
    rgb | 0xff00_0000
}

/// Whether an icon window's current geometry differs from the refresh
/// target, i.e. whether a `ConfigureWindow` is needed. Comparing the
/// geometry first avoids no-op configure requests: those still emit
/// ConfigureNotify, and the resulting compositor redraw left the client
/// background visible as a square on every systray refresh.
fn icon_geometry_stale(
    current: Option<(i16, i16, u16, u16)>,
    target_x: i32,
    target_y: i32,
    target_w: u32,
    target_h: u32,
) -> bool {
    match current {
        Some((x, y, w, h)) => {
            i32::from(x) != target_x
                || i32::from(y) != target_y
                || u32::from(w) != target_w
                || u32::from(h) != target_h
        }
        None => true,
    }
}

/// Whether a root child with `_XEMBED_INFO` is plausibly a tray icon rather
/// than an ordinary application window. Qt sets `_XEMBED_INFO` on every
/// top-level window, including normal windows and dialogs, so the property
/// alone is not enough: adopting ZapZap's main windows on WM restart shrank
/// them into the bar as square tray entries. Real Qt tray icons are
/// override-redirect; GtkStatusIcon plugs have no normal/dialog window type
/// and stay icon-sized.
fn adoptable_icon_shape(
    override_redirect: bool,
    has_normal_or_dialog_type: bool,
    width: u16,
    height: u16,
    icon_limit: u32,
) -> bool {
    if override_redirect {
        return true;
    }
    if has_normal_or_dialog_type {
        return false;
    }
    let max_size = icon_limit.saturating_mul(8).max(64);
    u32::from(width) <= max_size && u32::from(height) <= max_size
}

/// Query the server for [`adoptable_icon_shape`] on a candidate window.
pub(crate) fn is_adoptable_tray_icon(
    atoms: &Atoms,
    conn: &RustConnection,
    window: Window,
    config: &Config,
) -> bool {
    let Some(attrs) = conn
        .get_window_attributes(window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        return false;
    };
    if attrs.class == WindowClass::INPUT_ONLY {
        return false;
    }
    if attrs.override_redirect {
        return true;
    }
    let types = atoms.get_u32(conn, window, atoms.net_wm_window_type);
    let app_type = types
        .iter()
        .any(|&t| t == atoms.net_wm_window_type_normal || t == atoms.net_wm_window_type_dialog);
    if app_type {
        return false;
    }
    let Some(geom) = conn
        .get_geometry(window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        return false;
    };
    adoptable_icon_shape(
        false,
        false,
        geom.width,
        geom.height,
        tray_icon_limit(config),
    )
}

impl Systray {
    /// A tray that owns nothing and will never touch the X server.
    fn failed() -> Self {
        Self {
            window: 0,
            icons: Vec::new(),
            failed: true,
            dirty: false,
            applied: None,
            published_icons: Vec::new(),
        }
    }

    /// Acquire `_NET_SYSTEM_TRAY_S0`. Returns `None` if disabled, or a
    /// `failed` tray (owning no X resources) if the selection is taken.
    pub fn start(
        conn: &RustConnection,
        atoms: &Atoms,
        root: Window,
        config: &Config,
    ) -> Result<Option<Self>> {
        if !config.show_systray {
            return Ok(None);
        }

        // Fail fast before creating anything when another tray owns the
        // selection; avoids a create/map/destroy flicker on every startup.
        let owner = conn
            .get_selection_owner(atoms.net_system_tray_s0)?
            .reply()?
            .owner;
        if owner != x11rb::NONE {
            return Ok(Some(Self::failed()));
        }

        let window = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .background_pixel(icon_background(config.colors.norm_bg))
                .override_redirect(1)
                .event_mask(EventMask::BUTTON_PRESS | EventMask::EXPOSURE),
        )?;
        conn.change_property(
            PropMode::REPLACE,
            window,
            atoms.net_system_tray_orientation,
            atoms.cardinal,
            32,
            1,
            &0u32.to_ne_bytes(),
        )?;

        // x11rb's generated signature is (owner, selection, time). Reversing
        // owner and selection makes X reply BadWindow and silently disables
        // the tray.
        conn.set_selection_owner(window, atoms.net_system_tray_s0, x11rb::CURRENT_TIME)?;
        conn.flush()?;
        let owner = conn
            .get_selection_owner(atoms.net_system_tray_s0)?
            .reply()?
            .owner;
        if owner != window {
            // Lost the race. Destroy the window and keep NO handle to it:
            // the old code stored the destroyed id and unmapped it forever.
            conn.destroy_window(window)?;
            conn.flush()?;
            return Ok(Some(Self::failed()));
        }

        // Announce the manager, as the freedesktop systray spec requires.
        let event = client_message_bytes(
            root,
            atoms.manager,
            [x11rb::CURRENT_TIME, atoms.net_system_tray_s0, window, 0, 0],
        );
        conn.send_event(false, root, EventMask::STRUCTURE_NOTIFY, event)?;
        conn.flush()?;

        // Deliberately not mapped here: `refresh` maps it at its real
        // geometry, so no 1x1 artifact flashes at (0,0) during startup.
        let mut tray = Self {
            window,
            icons: Vec::new(),
            failed: false,
            dirty: true,
            applied: None,
            published_icons: Vec::new(),
        };
        // Adopt icons left behind by a previous WM image (exec restart):
        // when the old tray window died with its connection, its icons were
        // reparented to the root; reclaim them before the WM scan would
        // manage them as ordinary windows. First the ids the previous
        // image published (real GtkStatusIcon clients often clear
        // _XEMBED_INFO when their host window dies, which would hide them
        // from the property scan below), then any remaining root children
        // still carrying _XEMBED_INFO.
        for icon in atoms.get_u32(conn, root, atoms.rwm_tray_icons) {
            if icon != window && is_adoptable_tray_icon(atoms, conn, icon, config) {
                if let Err(err) = tray.handle_dock_request(conn, atoms, icon, root, config) {
                    tracing::debug!(window = icon, %err, "could not re-adopt saved tray icon");
                }
            }
        }
        if let Some(children) = conn
            .query_tree(root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|tree| tree.children)
        {
            for child in children {
                if child != window
                    && xembed_flags(atoms, conn, child).is_some()
                    && is_adoptable_tray_icon(atoms, conn, child, config)
                {
                    if let Err(err) = tray.handle_dock_request(conn, atoms, child, root, config) {
                        tracing::debug!(window = child, %err, "could not adopt leftover tray icon");
                    }
                }
            }
        }
        Ok(Some(tray))
    }

    pub fn is_icon(&self, window: Window) -> bool {
        self.icons.iter().any(|i| i.window == window)
    }

    /// X requests needed to embed an already-validated icon.
    fn dock_icon(
        &self,
        conn: &RustConnection,
        atoms: &Atoms,
        window: Window,
        config: &Config,
        active: bool,
    ) -> Result<()> {
        conn.change_save_set(SetMode::INSERT, window)?;
        conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new()
                .background_pixel(icon_background(config.colors.norm_bg))
                .event_mask(
                    EventMask::STRUCTURE_NOTIFY
                        | EventMask::PROPERTY_CHANGE
                        | EventMask::RESIZE_REDIRECT,
                ),
        )?;
        conn.reparent_window(window, self.window, 0, 0)?;
        send_xembed(conn, atoms, window, XEMBED_EMBEDDED_NOTIFY, self.window)?;
        if active {
            send_xembed(conn, atoms, window, XEMBED_FOCUS_IN, self.window)?;
            send_xembed(conn, atoms, window, XEMBED_WINDOW_ACTIVATE, self.window)?;
        }
        conn.flush()?;
        set_icon_state(conn, atoms, window, active)?;
        Ok(())
    }

    pub fn handle_dock_request(
        &mut self,
        conn: &RustConnection,
        atoms: &Atoms,
        window: Window,
        root: Window,
        config: &Config,
    ) -> Result<()> {
        if self.failed
            || window == 0
            || window == root
            || window == self.window
            || self.is_icon(window)
            || self.icons.len() >= MAX_TRAY_ICONS
        {
            return Ok(());
        }

        // Only same-screen InputOutput windows can be safely reparented.
        // x11rb's `GetWindowAttributesReply` omits `root`, so ask the server
        // for the window's top-level ancestor instead. A window that died
        // between the dock message and these queries is simply ignored.
        let Some(attrs) = conn
            .get_window_attributes(window)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return Ok(());
        };
        let Some(tree) = conn.query_tree(window).ok().and_then(|c| c.reply().ok()) else {
            return Ok(());
        };
        if tree.root != root || attrs.class == WindowClass::INPUT_ONLY {
            return Ok(());
        }
        let Some(geom) = conn.get_geometry(window).ok().and_then(|c| c.reply().ok()) else {
            return Ok(());
        };

        let (w, h) = compute_icon_size(geom.width, geom.height, tray_icon_limit(config));
        let active =
            xembed_flags(atoms, conn, window).is_none_or(|flags| flags & XEMBED_MAPPED != 0);

        self.icons.insert(
            0,
            Icon {
                window,
                width: w,
                height: h,
                active,
                unmap_strikes: 0,
                last_unmap: None,
            },
        );

        if let Err(err) = self.dock_icon(conn, atoms, window, config, active) {
            // Roll back. A half-docked entry would be configured on every
            // refresh, producing a protocol-error storm for a dead window.
            self.icons.retain(|i| i.window != window);
            conn.change_save_set(SetMode::DELETE, window).ok();
            conn.reparent_window(window, root, 0, 0).ok();
            conn.flush().ok();
            tracing::warn!("failed to dock tray icon {window:#x}: {err}");
            return Ok(());
        }

        self.dirty = true;
        Ok(())
    }

    /// `updatesystrayiconstate()`.
    pub fn update_icon_state(
        &mut self,
        conn: &RustConnection,
        atoms: &Atoms,
        window: Window,
    ) -> Result<bool> {
        let Some(flags) = xembed_flags(atoms, conn, window) else {
            return Ok(false);
        };
        let Some(icon) = self.icons.iter_mut().find(|i| i.window == window) else {
            return Ok(false);
        };
        let mapped = flags & XEMBED_MAPPED != 0;
        let (code, active) = if mapped && !icon.active {
            (XEMBED_WINDOW_ACTIVATE, true)
        } else if !mapped && icon.active {
            (XEMBED_WINDOW_DEACTIVATE, false)
        } else {
            return Ok(false);
        };
        icon.active = active;
        if active {
            // An explicit `_XEMBED_INFO` change is the app cooperating again:
            // forgive previous self-unmap strikes.
            icon.unmap_strikes = 0;
            icon.last_unmap = None;
            conn.map_window(window)?;
        } else {
            conn.unmap_window(window)?;
        }
        set_icon_state(conn, atoms, window, active)?;
        send_xembed(conn, atoms, window, code, self.window)?;
        self.dirty = true;
        conn.flush()?;
        Ok(true)
    }

    /// A docked icon re-mapped itself: respect `_XEMBED_INFO` if present and
    /// re-send activation when active. Strikes are *not* cleared here — our
    /// own refresh also produces MapNotify, and clearing would defeat the
    /// ping-pong guard in `on_icon_unmap`.
    pub fn on_icon_map(
        &mut self,
        conn: &RustConnection,
        atoms: &Atoms,
        window: Window,
    ) -> Result<()> {
        let should_activate =
            xembed_flags(atoms, conn, window).is_none_or(|flags| flags & XEMBED_MAPPED != 0);
        let Some(icon) = self.icons.iter_mut().find(|i| i.window == window) else {
            return Ok(());
        };
        icon.active = should_activate;
        set_icon_state(conn, atoms, window, should_activate)?;
        if should_activate {
            send_xembed(conn, atoms, window, XEMBED_WINDOW_ACTIVATE, self.window)?;
        } else {
            // The app mapped itself while _XEMBED_INFO says "hidden".
            // Honor the flag so it is not painted without reserved space.
            conn.unmap_window(window)?;
        }
        self.dirty = true;
        conn.flush()?;
        Ok(())
    }

    /// `resizerequest()`/`updatesystrayicongeom()`: icons are
    /// selected with `ResizeRedirect`, so their own resize requests never take
    /// effect unless the tray applies them. Returns true when `window` is a
    /// docked icon whose size was updated.
    pub fn handle_resize_request(
        &mut self,
        window: Window,
        width: u16,
        height: u16,
        config: &Config,
    ) -> bool {
        let Some(icon) = self.icons.iter_mut().find(|i| i.window == window) else {
            return false;
        };
        let (w, h) = compute_icon_size(width, height, tray_icon_limit(config));
        icon.width = w;
        icon.height = h;
        self.dirty = true;
        true
    }

    /// The `unmapnotify()` kludge, made CPU-safe: icons sometimes unmap
    /// themselves without being destroyed, and the tray maps them again. An
    /// app that keeps doing this is deactivated after `UNMAP_STRIKE_LIMIT`
    /// retries inside `UNMAP_STRIKE_WINDOW` instead of spinning forever.
    /// Returns true when a re-layout (which re-maps the icon) was scheduled.
    pub fn on_icon_unmap(&mut self, window: Window) -> bool {
        let Some(icon) = self.icons.iter_mut().find(|i| i.window == window) else {
            return false;
        };
        if !icon.active {
            return false;
        }
        let now = Instant::now();
        let decayed = icon
            .last_unmap
            .is_none_or(|t| now.duration_since(t) > UNMAP_STRIKE_WINDOW);
        icon.last_unmap = Some(now);
        icon.unmap_strikes = if decayed {
            1
        } else {
            icon.unmap_strikes.saturating_add(1)
        };
        if icon.unmap_strikes > UNMAP_STRIKE_LIMIT {
            tracing::warn!("tray icon {window:#x} keeps unmapping itself; deactivating it");
            icon.active = false;
            self.dirty = true;
            return false;
        }
        self.dirty = true;
        true
    }

    pub fn undock(&mut self, window: Window) {
        self.icons.retain(|i| i.window != window);
        self.dirty = true;
    }

    /// Width reserved in the bar for the tray, including surrounding spacing.
    pub fn width(&self, config: &Config) -> u32 {
        if self.failed || !self.icons.iter().any(|i| i.active) {
            return 1;
        }
        let mut icon_width = 0u32;
        let mut active_count = 0u32;
        for icon in &self.icons {
            if icon.active {
                icon_width = icon_width.saturating_add(icon.width);
                active_count = active_count.saturating_add(1);
            }
        }
        if active_count == 0 {
            return 1;
        }

        let spacing = tray_spacing(config);
        let internal_gaps = spacing.saturating_mul(active_count.saturating_sub(1));
        let leading = tray_leading_spacing(config);
        icon_width
            .saturating_add(internal_gaps)
            .saturating_add(leading)
            .saturating_add(spacing)
    }

    /// Pick the monitor index the tray belongs to (pinning or selected).
    pub fn target_monitor_index(
        &self,
        monitors: &[Monitor],
        focused: usize,
        config: &Config,
    ) -> Option<usize> {
        if self.failed || !config.show_systray || monitors.is_empty() {
            return None;
        }
        Some(match config.systray_pinning {
            // The systraypinning is one-based.
            Some(pinned) if pinned > 0 && pinned <= monitors.len() => pinned - 1,
            Some(_) => {
                if config.systray_pinning_fail_first {
                    0
                } else {
                    monitors.len() - 1
                }
            }
            None => focused.min(monitors.len() - 1),
        })
    }

    /// Re-position the tray and every icon after a geometry or icon change.
    pub fn refresh(&mut self, ctx: TrayRefresh) -> Result<()> {
        let TrayRefresh {
            conn,
            monitors,
            focused,
            config,
            bar_height,
            text_center_y,
            status_width,
            controls_left,
            caps_right,
            clock_text_right,
        } = ctx;
        if self.failed {
            // Owns no X resources; issuing requests here would target a
            // destroyed (or zero) window on every single refresh.
            self.applied = None;
            return Ok(());
        }
        if !config.show_systray {
            conn.unmap_window(self.window)?;
            conn.flush()?;
            self.applied = None;
            return Ok(());
        }

        let target_idx = self.target_monitor_index(monitors, focused, config);
        let Some((bar_window, showbar, mon)) = target_idx.and_then(|idx| {
            monitors.get(idx).map(|m| {
                (
                    m.bar_window,
                    m.showbar,
                    Rect::new(m.full_geometry.x, m.bar_y, m.bar_width, bar_height),
                )
            })
        }) else {
            conn.unmap_window(self.window)?;
            conn.flush()?;
            self.applied = None;
            return Ok(());
        };
        if !showbar {
            conn.unmap_window(self.window)?;
            conn.flush()?;
            self.applied = None;
            return Ok(());
        }

        let placement_status_width =
            if config.systray_centered || config.systray_after_caps_lock_active() {
                0
            } else {
                status_width
            };
        // In centred mode the right edge of the available tray slot depends on
        // the launcher/status controls; in legacy modes it depends on Caps Lock
        // or the status cluster. Keep the anchor in the signature so changes
        // trigger a layout refresh.
        let placement_controls_left = controls_left;
        // Normalize icon sizes to the tray height before measuring: icons
        // docked (or resize-requested) at a degenerate size like 1x1 are
        // scaled up here instead of staying a dot until they re-dock.
        let limit = tray_icon_limit(config);
        for icon in &mut self.icons {
            let (w, h) = compute_icon_size(
                clamp_u16(icon.width as i64),
                clamp_u16(icon.height as i64),
                limit,
            );
            icon.width = w;
            icon.height = h;
        }
        let total = self.width(config).min(mon.w.max(1)).max(1);
        let x = tray_x(
            mon,
            total,
            status_width,
            controls_left,
            caps_right,
            clock_text_right,
            config,
        );
        let signature = (
            target_idx.unwrap_or(usize::MAX),
            mon,
            placement_status_width,
            placement_controls_left,
            caps_right,
            clock_text_right,
            text_center_y,
            self.icons
                .iter()
                .map(|i| (i.window, i.width, i.height, i.active))
                .collect::<Vec<_>>(),
        );
        if !self.dirty && self.applied.as_ref() == Some(&signature) {
            return Ok(());
        }

        let Some(x) = x else {
            // On a narrow monitor there may be no room between the requested
            // tray anchor and adjacent controls. Keep X resources docked but
            // hide the tray instead of obscuring the clock or launcher.
            conn.unmap_window(self.window)?;
            conn.flush()?;
            self.dirty = false;
            self.applied = Some(signature);
            return Ok(());
        };

        let tray_geom = conn
            .get_geometry(self.window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|geom| (geom.x, geom.y, geom.width, geom.height));
        let tray_attrs = conn
            .get_window_attributes(self.window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|attrs| attrs.map_state);
        let tray_stale = icon_geometry_stale(tray_geom, x, mon.y, total, mon.h);
        let tray_viewable = tray_attrs == Some(x11rb::protocol::xproto::MapState::VIEWABLE);
        if tray_stale {
            conn.configure_window(
                self.window,
                &ConfigureWindowAux::new()
                    .x(x)
                    .y(mon.y)
                    .width(total)
                    .height(mon.h)
                    .stack_mode(StackMode::ABOVE)
                    .sibling(bar_window),
            )?;
        }
        if tray_stale || !tray_viewable {
            conn.map_window(self.window)?;
        }

        let spacing = tray_spacing(config).min(i32::MAX as u32) as i32;
        let leading_spacing = tray_leading_spacing(config).min(i32::MAX as u32) as i32;
        let mut cursor = x.saturating_add(leading_spacing);
        for icon in self.icons.iter().filter(|i| i.active) {
            let h = icon.height.min(mon.h).max(1);
            let w = icon.width.min(mon.w).max(1);
            let target_x = cursor.saturating_sub(x);
            let target_y = tray_icon_y(mon.h, h, text_center_y);
            // Skip ConfigureWindow when the icon is already at the target
            // geometry: a no-op configure still emits ConfigureNotify, and the
            // resulting compositor redraw left the client background visible as
            // a square on every systray refresh (notably ZapZap/Qt icons).
            // Also skip the background/map poke when the icon is already
            // viewable at the right place, to avoid unnecessary X traffic that
            // can make some clients repaint badly.
            let geom_cookie = conn.get_geometry(icon.window).ok();
            let attr_cookie = conn.get_window_attributes(icon.window).ok();
            let current_geom = geom_cookie
                .and_then(|cookie| cookie.reply().ok())
                .map(|geom| (geom.x, geom.y, geom.width, geom.height));
            let map_state = attr_cookie
                .and_then(|cookie| cookie.reply().ok())
                .map(|attrs| attrs.map_state);
            let stale = icon_geometry_stale(current_geom, target_x, target_y, w, h);
            let viewable = map_state == Some(x11rb::protocol::xproto::MapState::VIEWABLE);
            if stale {
                // One dead icon (DestroyNotify still in flight) must not
                // abort the whole layout pass and force a retry on every
                // event.
                if let Err(err) = conn.configure_window(
                    icon.window,
                    &ConfigureWindowAux::new()
                        .x(target_x)
                        .y(target_y)
                        .width(w)
                        .height(h),
                ) {
                    tracing::warn!("tray icon {:#x} configure failed: {err}", icon.window);
                    continue;
                }
            }
            if stale || !viewable {
                conn.change_window_attributes(
                    icon.window,
                    &ChangeWindowAttributesAux::new()
                        .background_pixel(icon_background(config.colors.norm_bg)),
                )
                .ok();
                conn.map_window(icon.window).ok();
            }
            cursor = cursor
                .saturating_add(w.min(i32::MAX as u32) as i32)
                .saturating_add(spacing);
        }
        for icon in self.icons.iter().filter(|i| !i.active) {
            conn.unmap_window(icon.window).ok();
        }
        conn.flush()?;
        self.dirty = false;
        self.applied = Some(signature);
        Ok(())
    }

    /// Record the docked icon windows on the root (`_RWM_TRAY_ICONS`) so
    /// a restarted WM can re-adopt them even if their apps clear
    /// `_XEMBED_INFO` when this tray window dies. Writes only on change.
    pub fn publish_icon_list(
        &mut self,
        conn: &RustConnection,
        atoms: &Atoms,
        root: Window,
    ) -> Result<()> {
        let ids: Vec<Window> = self.icons.iter().map(|i| i.window).collect();
        if ids != self.published_icons {
            atoms.set_u32_as(conn, root, atoms.rwm_tray_icons, atoms.cardinal, &ids)?;
            self.published_icons = ids;
        }
        Ok(())
    }

    /// Send a XEmbed message to every embedded icon.
    pub fn broadcast(&self, conn: &RustConnection, atoms: &Atoms, message: u32) -> Result<()> {
        if self.failed {
            return Ok(());
        }
        for icon in &self.icons {
            let event = client_message_bytes(
                icon.window,
                atoms.xembed,
                [x11rb::CURRENT_TIME, message, 0, 0, 0],
            );
            conn.send_event(false, icon.window, EventMask::NO_EVENT, event)?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
#[cfg(test)]
mod x_tests;
