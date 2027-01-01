//! Window-manager lifecycle and commands.

#![allow(clippy::cast_possible_truncation)]
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};

use anyhow::{anyhow, Result};
use slab::Slab;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as RandrConnectionExt, NotifyMask as RandrNotifyMask};
use x11rb::protocol::xproto::{
    ButtonIndex, ChangeWindowAttributesAux, ConfigureNotifyEvent, ConfigureWindowAux,
    ConnectionExt, EventMask, GrabMode, GrabStatus, InputFocus, MapState, ModMask, StackMode,
    Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::atom::Atoms;
use crate::bar::{Bar, CenterModuleLayout, PopupAnchor};
use crate::client::{Client, SizeHints};
use crate::compositor::Compositor;
use crate::config::Config;
use crate::event;
use crate::keys::{Action, Direction, KeyMap, MenuMode, CLEANMASK, LOCK, MOD2};
use crate::layout::{self, LayoutKind};
use crate::modules::{decode_modules, ModuleValue};
use crate::monitor::Monitor;
use crate::network::{status_label_kind, StatusIcon};
use crate::rules;
use crate::systray::Systray;
use crate::util::{effective_status_width, resolve_status_text, Rect, NUM_TAGS, TAGMASK};

/// First and longest delay before a failed compositor is rebuilt, how long a
/// rebuilt one must run to count as stable, and how many rebuilds in a row are
/// tried before giving up.
const COMPOSITOR_RETRY_MIN: Duration = Duration::from_millis(500);
const COMPOSITOR_RETRY_MAX: Duration = Duration::from_secs(10);
const COMPOSITOR_STABLE_AFTER: Duration = Duration::from_secs(60);
const COMPOSITOR_MAX_ATTEMPTS: u8 = 8;

fn next_compositor_backoff(current: Duration) -> Duration {
    (current * 2).min(COMPOSITOR_RETRY_MAX)
}

/// Whether an event-loop error means the X11 connection itself is unusable.
/// That is a normal end for a window manager (the server or session ended),
/// not an in-process fault worth printing as a crash or restarting over.
fn is_connection_loss(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<x11rb::errors::ConnectionError>(),
            Some(
                x11rb::errors::ConnectionError::IoError(_)
                    | x11rb::errors::ConnectionError::UnknownError
            )
        )
    })
}

/// Maximum idle time between child-state checks while a popup is alive.
/// The X11 socket is polled by the kernel, so this timeout does not spin a CPU.
const CHILD_CLEANUP_INTERVAL: Duration = Duration::from_millis(250);

/// Even on a completely idle desktop with no popup or compositor timer, wake
/// this often so post-resume recovery cannot wait forever for an X event.
const RESUME_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// How long the idle X11 poll may sleep before the event loop checks child
/// exit, compositor deadlines, and suspend/resume state again.
fn idle_wait_timeout(popup_active: bool, compositor_wake: Option<Duration>) -> Duration {
    let mut wake = RESUME_CHECK_INTERVAL;
    if popup_active {
        wake = wake.min(CHILD_CLEANUP_INTERVAL);
    }
    if let Some(compositor_wake) = compositor_wake {
        wake = wake.min(compositor_wake);
    }
    wake
}

/// Convert a bounded poll timeout to the `timespec` expected by `poll(2)`.
fn timespec_from_duration(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: duration.as_secs().min(i64::MAX as u64) as _,
        tv_nsec: duration.subsec_nanos() as _,
    }
}

/// X11 borders on 32-bit ARGB clients use the high byte as alpha. Configured
/// colours are plain RGB with alpha 0, which makes Chromium's border invisible
/// under a compositor. Force full opacity without changing the visible colour.
const fn opaque_border(color: u32) -> u32 {
    color | 0xff00_0000
}

/// Maximum frequency for mouse-driven X11 geometry updates. A 60 Hz cap is a
/// good default for ordinary displays; higher polling-rate mice still get
/// their newest queued position, but do not force hundreds of configure/flush
/// round trips per second. Zero falls back to the default 60 Hz rate.
fn mouse_frame_interval(refresh_rate: u32) -> Duration {
    let hz = if refresh_rate == 0 {
        60
    } else {
        refresh_rate.min(240)
    };
    Duration::from_nanos(1_000_000_000 / u64::from(hz))
}

/// Keep interactive geometry updates on a steady cadence without adding a full
/// frame of latency after every pointer event. An unconditional sleep added
/// after blocking for the next X event accumulates both waits (a 10 ms event
/// wait plus a 16 ms sleep produced an irregular ~38 Hz drag).
fn pace_mouse_frame(interval: Option<Duration>, last_frame: &mut Instant) {
    if let Some(interval) = interval {
        if let Some(remaining) = interval.checked_sub(last_frame.elapsed()) {
            if !remaining.is_zero() {
                std::thread::sleep(remaining);
            }
        }
        *last_frame = Instant::now();
    }
}

/// `/proc/self/exe` appends `" (deleted)"` after an in-place upgrade. Strip it
/// so restart execs the currently installed binary.
fn strip_deleted_suffix(path: PathBuf) -> PathBuf {
    let display = path.to_string_lossy();
    display
        .strip_suffix(" (deleted)")
        .map(PathBuf::from)
        .unwrap_or(path)
}

/// Read Caps Lock from the XKB extension. The core modifier bit on a key
/// event is ambiguous for the Caps key itself, so ask the server for the
/// current locked modifiers instead of tracking presses by hand.
fn caps_lock_active(conn: &RustConnection) -> Option<bool> {
    use x11rb::protocol::xkb;
    xkb::get_state(conn, u16::from(xkb::ID::USE_CORE_KBD))
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|state| u16::from(state.locked_mods) & LOCK != 0)
}

/// Subscribe to XKB lock-modifier changes. Plain Caps Lock key events go to
/// the focused client, not the WM, so polling key events cannot see the toggle;
/// `XkbStateNotify` is delivered directly to clients that select it.
fn watch_caps_lock(conn: &RustConnection) -> bool {
    use x11rb::protocol::xkb;
    // The extension must be initialised before event selection is honoured;
    // without this the server accepts the request but sends no notifications.
    if !xkb::use_extension(conn, 1, 0)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some_and(|reply| reply.supported)
    {
        return false;
    }
    let state = xkb::StatePart::MODIFIER_LOCK | xkb::StatePart::MODIFIER_STATE;
    let selected = xkb::select_events(
        conn,
        u16::from(xkb::ID::USE_CORE_KBD),
        xkb::EventType::default(),
        xkb::EventType::default(),
        xkb::MapPart::default(),
        xkb::MapPart::default(),
        &xkb::SelectEventsAux {
            new_keyboard_notify: None,
            state_notify: Some(xkb::SelectEventsAuxStateNotify {
                affect_state: state,
                state_details: state,
            }),
            controls_notify: None,
            indicator_state_notify: None,
            indicator_map_notify: None,
            names_notify: None,
            compat_map_notify: None,
            bell_notify: None,
            action_message: None,
            access_x_notify: None,
            extension_device_notify: None,
        },
    )
    .is_ok();
    selected && conn.flush().is_ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PopupKind {
    Calendar,
    Menu,
    Network,
    Volume,
    /// Brightness, battery and the power/session buttons.
    System,
    Screen,
    /// Power/session buttons only.
    Power,
}

mod arrange;
mod bars;
mod clients;
mod focus;
mod layouts;
mod lifecycle;
mod mouse;
mod popups;
mod randr;
mod setup;
mod supervision;
mod tray;

pub struct Wm {
    pub conn: RustConnection,
    pub root: Window,
    pub screen_num: usize,
    pub screen_rect: Rect,
    pub atoms: Atoms,
    pub config: &'static Config,
    pub clients: Slab<Client>,
    /// Reverse index from a client window to its slab key, so event dispatch
    /// does not have to scan every managed window.
    client_index: HashMap<Window, usize>,
    pub monitors: Vec<Monitor>,
    pub focused_monitor: usize,
    /// The client that actually has focus. This must not be derived from the
    /// stack: tag changes and restarts mutate the stack before focus is
    /// re-assigned, and passive click-to-focus grabs follow this value.
    focused: Option<usize>,
    pub bar: Bar,
    pub keymap: KeyMap,
    /// Built-in compositor. `None` means direct rendering, either because the
    /// feature is disabled in `Config` or because the server cannot support it.
    pub compositor: Option<Compositor>,
    pub systray: Option<Systray>,
    pub wm_check: Window,
    pub running: bool,
    /// Caught event-loop panics within the current window (see `run`).
    panic_count: u32,
    /// Bar monitor and x coordinate under the pointer.
    pub(crate) hover: Option<(usize, i32)>,
    pub(crate) screen_time: crate::screen_time::ScreenTime,
    panic_window_start: Instant,
    /// Last orphan tray-icon adoption scan (see `adopt_orphaned_icons`).
    tray_orphan_scan_at: Option<Instant>,
    /// Detects Linux suspend/resume without a polling thread.
    resume_detector: crate::power::ResumeDetector,
    /// When a compositor that failed at run time is next rebuilt, and the
    /// delay that follows if that attempt fails too.
    compositor_retry: Option<Instant>,
    compositor_backoff: Duration,
    compositor_started: Option<Instant>,
    compositor_attempts: u8,
    /// Whether RandR is usable for monitor discovery. Cached at startup so a
    /// transient protocol error cannot make monitors disappear on refresh.
    randr: bool,
    /// Only one built-in popup may own the keyboard/pointer grabs at a time.
    popup_child: Option<(PopupKind, Child)>,
    /// Bar icon that opened the active popup, and the monitor it sits on.
    active_popup: Option<(usize, PopupAnchor)>,
    /// Events that arrived while a pointer grab was active. The nested grab
    /// loop consumes motion/release events and defers everything else so the
    /// main dispatch loop still sees it. Those events have already been fed to
    /// the compositor and must use the policy-only dispatcher.
    deferred_events: VecDeque<Event>,
    /// A root-window click grab is installed while a dismissible popup is
    /// mapped, so a click outside it can close it.
    popup_grab: bool,
    /// Keycode and time of the latest release, to tell auto-repeat apart.
    pub(crate) last_key_release: Option<(u8, u32)>,
    /// True while adopting windows that already existed at startup (a
    /// restart): they keep their workspace and position.
    restoring: bool,
    /// Formatted local time drawn in the available clock slot of every bar;
    /// refreshed once a minute by [`Wm::update_clock`].
    pub clock_text: String,
    /// Mirrors the server's XKB Caps Lock state for the bar indicator.
    caps_lock: bool,
    /// Runtime hide-vacant-tags state, seeded from `Config::hide_vacant_tags`
    /// and flipped by `Action::ToggleVacantTags`.
    hide_vacant_tags: bool,
    /// 1 Hz blink phase for urgent tags in the bar; toggled by the clock
    /// ticker (`update_clock`).
    urgent_blink: bool,
    /// Network/volume/power labels drawn in the right-side controls, left of
    /// the external status area; published by the ticker thread, empty until
    /// the first poll.
    pub network_text: String,
    /// Raw ticker property, retained to detect updates and support older WMs.
    system_text: String,
    /// Structured module values used by the native bar renderer and hit tester.
    system_modules: Vec<ModuleValue>,
}

/// Centre of a client's outer rectangle, doubled to stay in integers.
fn doubled_centre(client: &Client) -> (i64, i64) {
    let w = i64::from(client.geom.w) + 2 * i64::from(client.border_width);
    let h = i64::from(client.geom.h) + 2 * i64::from(client.border_width);
    (
        2 * i64::from(client.geom.x) + w,
        2 * i64::from(client.geom.y) + h,
    )
}

/// Score a candidate centre relative to the current one: `Some` only when
/// the candidate lies strictly in `dir`'s half-plane. Lower is nearer
/// (primary-axis distance plus perpendicular offset).
fn directional_score(cur: (i64, i64), cand: (i64, i64), dir: Direction) -> Option<i64> {
    let dx = cand.0 - cur.0;
    let dy = cand.1 - cur.1;
    let (primary, perpendicular) = match dir {
        Direction::Right if dx > 0 => (dx, dy),
        Direction::Left if dx < 0 => (-dx, dy),
        Direction::Down if dy > 0 => (dy, dx),
        Direction::Up if dy < 0 => (-dy, dx),
        _ => return None,
    };
    Some(primary + perpendicular.abs())
}

impl Wm {
    pub fn new(config: &'static Config) -> Result<Self> {
        // Inherited children must be registered before this WM instance can
        // launch new processes; otherwise an exec-restart could leave them
        // unreaped. Propagate initialization/adoption failures instead of
        // silently discarding the reaper's Result.
        crate::children::adopt_inherited_children()?;
        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .cloned()
            .ok_or_else(|| anyhow!("X screen {screen_num} missing from connection setup"))?;
        let root = screen.root;
        let screen_rect = Rect::new(
            0,
            0,
            screen.width_in_pixels as u32,
            screen.height_in_pixels as u32,
        );

        Self::claim_root(&conn, root)?;

        let atoms = Atoms::new(&conn)?;
        // Keep the last published icon sequence visible immediately on a WM
        // restart. The status ticker republishes it shortly afterwards, but
        // the bar must not start with an empty (and therefore unclickable)
        // status-icon region while that background connection is starting.
        let initial_network_text = atoms
            .get_text_opt(&conn, root, atoms.network_status)
            .unwrap_or_default();
        let initial_system_text = atoms
            .get_text_opt(&conn, root, atoms.system_status)
            .unwrap_or_default();

        // `setup()` gives the root window a left_ptr cursor; without
        // one the pointer can be invisible. The core "cursor" font needs no
        // extra crate features or theme files.
        set_root_cursor(&conn, root);

        let wm_check = Self::create_wm_check_window(&conn, root)?;

        Self::publish_root_properties(&conn, root, &atoms, config, wm_check)?;
        let bar = Bar::create(&conn, screen_num, config)?;

        let keymap = Self::load_keymap(&conn)?;

        // Initialise XKB before querying its state so the first bar draw is
        // already correct, then subscribe to later lock-modifier changes.
        let _ = watch_caps_lock(&conn);
        let caps_lock = caps_lock_active(&conn).unwrap_or(false);

        let randr = Self::query_randr(&conn);

        let bar_win = conn.generate_id()?;
        // A restarted rwm carries on from the published screen-on total.
        let screen_time = crate::screen_time::ScreenTime::starting_at(
            crate::screen_time::read(&conn, root).unwrap_or(0),
            Instant::now(),
        );
        let monitor = Self::initial_monitor(config, screen_rect, bar_win);

        let mut wm = Self {
            conn,
            root,
            screen_num,
            screen_rect,
            atoms,
            config,
            clients: Slab::new(),
            client_index: HashMap::new(),
            monitors: vec![monitor],
            focused_monitor: 0,
            focused: None,
            bar,
            keymap,
            compositor: None,
            systray: None,
            wm_check,
            running: true,
            panic_count: 0,
            hover: None,
            screen_time,
            panic_window_start: Instant::now(),
            tray_orphan_scan_at: None,
            randr,
            resume_detector: crate::power::ResumeDetector::new(),
            compositor_retry: None,
            compositor_backoff: COMPOSITOR_RETRY_MIN,
            compositor_started: None,
            compositor_attempts: 0,
            popup_child: None,
            active_popup: None,
            deferred_events: VecDeque::new(),
            popup_grab: false,
            last_key_release: None,
            restoring: false,
            caps_lock,
            hide_vacant_tags: config.hide_vacant_tags,
            urgent_blink: true,
            clock_text: crate::clock::bar_clock_text(caps_lock),
            network_text: initial_network_text,
            system_modules: decode_modules(&initial_system_text).unwrap_or_default(),
            system_text: initial_system_text,
        };

        wm.finish_startup(root, config)?;
        Ok(wm)
    }

    // ---------------------------------------------------------- compositor

    pub fn run(&mut self) -> Result<()> {
        while self.running {
            // One bad event must not kill the session: catch any panic in
            // this step, log it, drop the event and keep the loop alive.
            // Losing the X connection is a normal exit; other errors surface.
            match crate::util::catch_panic(|| self.run_one_step()) {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    if is_connection_loss(&error) {
                        tracing::warn!(error = %error, "X11 connection lost; exiting");
                        return Ok(());
                    }
                    return Err(error);
                }
                Err(payload) => {
                    tracing::error!(
                        panic = %crate::util::panic_message(&*payload),
                        "caught panic in event loop step; continuing"
                    );
                    // A panic can leave WM state half-updated, so repeated
                    // panics in quick succession are not ridden out: restart
                    // in place (same path as Alt+Shift+R) and let the fresh
                    // process re-adopt the windows. A failed exec surfaces
                    // as a normal error instead.
                    let now = Instant::now();
                    if now.duration_since(self.panic_window_start) > Duration::from_secs(60) {
                        self.panic_window_start = now;
                        self.panic_count = 0;
                    }
                    self.panic_count += 1;
                    if self.panic_count >= 3 {
                        tracing::error!(
                            "caught {} panics within a minute; restarting in place",
                            self.panic_count
                        );
                        self.panic_count = 0;
                        self.panic_window_start = now;
                        return self.restart();
                    }
                    let _ = self.conn.flush();
                }
            }
        }
        Ok(())
    }

    /// One iteration of the event loop: obtain an event, dispatch it, poll
    /// popup children, present a compositor frame and flush.
    fn run_one_step(&mut self) -> Result<()> {
        let evt = match self.deferred_events.pop_front() {
            Some(evt) => {
                self.check_for_resume();
                // The grab loop already observed this event in the
                // compositor. Observing it again would re-subtract an
                // empty Damage and re-add the whole bounding rectangle.
                event::dispatch_policy(self, evt);
                self.drain_queued_events_before_present()?;
                self.poll_popup_child();
                self.present_compositor();
                let _ = self.conn.flush();
                return Ok(());
            }
            None => self.next_event()?,
        };
        self.check_for_resume();
        event::dispatch(self, evt);
        self.drain_queued_events_before_present()?;
        self.poll_popup_child();
        self.present_compositor();
        let _ = self.conn.flush();
        Ok(())
    }

    /// Drain the X events already queued before submitting a frame. Configure,
    /// reparent and damage notifications often arrive in bursts during a
    /// toolkit resize; presenting between those events can expose intermediate
    /// geometry for one refresh. Picom follows the same event-batch principle
    /// before it adopts geometry and builds the next scene.
    fn drain_queued_events_before_present(&mut self) -> Result<()> {
        // Events collected during an active pointer grab were already fed to
        // the compositor; dispatch only their WM policy here, then process the
        // newer socket events normally.
        while let Some(evt) = self.deferred_events.pop_front() {
            event::dispatch_policy(self, evt);
        }

        const MAX_EVENTS_PER_BATCH: usize = 512;
        for _ in 0..MAX_EVENTS_PER_BATCH {
            let Some(evt) = self.conn.poll_for_event()? else {
                break;
            };
            self.check_for_resume();
            event::dispatch(self, evt);
        }
        Ok(())
    }

    /// Wait for an X event while still checking the popup's lifecycle,
    /// compositor watchdog deadlines and suspend/resume state during idle
    /// periods. `poll(2)` sleeps in the kernel until X11 is readable or the
    /// earliest deadline expires; there is no userspace busy loop. Even with
    /// no popup or compositor timer, the bounded resume interval guarantees a
    /// resumed desktop recovers without waiting for an unrelated X event.
    fn next_event(&mut self) -> Result<Event> {
        loop {
            // Drain x11rb's userspace queue before sleeping. In particular,
            // synchronous X11 replies can have buffered events even when the
            // underlying socket is no longer readable.
            if let Some(event) = self.conn.poll_for_event()? {
                return Ok(event);
            }
            let settle = [
                self.compositor.as_ref().and_then(Compositor::wake_timeout),
                self.compositor_retry_timeout(),
            ]
            .into_iter()
            .flatten()
            .min();
            let wake =
                timespec_from_duration(idle_wait_timeout(self.popup_child.is_some(), settle));
            let mut fds = [PollFd::new(self.conn.stream(), PollFlags::IN)];
            loop {
                match poll(&mut fds, Some(&wake)) {
                    Ok(_) => break,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            // A timeout is a normal wake-up: check suspend/resume, reap an
            // exited popup child with waitpid(WNOHANG), and service any
            // compositor deadlines without blocking the X11 event loop.
            self.check_for_resume();
            self.poll_popup_child();
            self.present_compositor();
            let _ = self.conn.flush();
        }
    }

    /// Check the popup at each event-loop wake-up. During idle periods the
    /// timed X11 descriptor poll bounds detection latency to 250 ms while a
    /// popup is alive.
    fn poll_popup_child(&mut self) {
        let Some((_, child)) = self.popup_child.as_mut() else {
            return;
        };
        let finished = match child.try_wait() {
            Ok(None) => false,
            Ok(Some(_)) => true,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                true
            }
        };
        if finished {
            self.popup_child = None;
            self.clear_active_popup();
        }
    }

    /// Transfer a launched program to the shared pidfd-driven reaper.
    ///
    /// The central worker uses one poll loop for all fire-and-forget children;
    /// it never waits for unrelated popup or synchronous helper processes.
    fn track_child(child: Child) {
        crate::children::reap(child);
    }

    /// Terminate the active built-in popup and wait for it to release its X11
    /// connection. This prevents overlapping popup children from fighting for
    /// the global keyboard/pointer grabs and also makes restart/quit reliable.
    fn stop_popup_child(&mut self) {
        if let Some((_, mut child)) = self.popup_child.take() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        self.clear_active_popup();
    }

    /// Update the popup anchor and redraw affected bars as one state change.
    /// The overline is derived from this state during bar rendering, so the
    /// indicator appears only while its associated popup is actually active.
    fn set_active_popup(&mut self, monitor_idx: usize, anchor: PopupAnchor) {
        let previous = self.active_popup.replace((monitor_idx, anchor));
        if let Some((previous_monitor, _)) = previous {
            if previous_monitor != monitor_idx {
                self.draw_bar(previous_monitor);
            }
        }
        self.draw_bar(monitor_idx);
    }

    /// Clear the active popup anchor and redraw the bar that owned the popup.
    fn clear_active_popup(&mut self) {
        if let Some((monitor_idx, _)) = self.active_popup.take() {
            self.draw_bar(monitor_idx);
        }
    }

    // ---------------------------------------------------------- EWMH state

    fn current_desktop_index(&self) -> u32 {
        let tags = self
            .monitors
            .get(self.focused_monitor)
            .map(|m| m.selected_tags)
            .unwrap_or(1);
        if tags == 0 {
            0
        } else {
            tags.trailing_zeros()
        }
    }

    pub fn update_client_list(&self) -> Result<()> {
        let windows: Vec<u32> = self.clients.iter().map(|(_, c)| c.window).collect();
        let mut stacking = Vec::new();
        for mon in &self.monitors {
            for &k in &mon.stack {
                if let Some(c) = self.clients.get(k) {
                    stacking.push(c.window);
                }
            }
        }
        self.atoms
            .set_window(&self.conn, self.root, self.atoms.net_client_list, &windows)?;
        self.atoms.set_window(
            &self.conn,
            self.root,
            self.atoms.net_client_list_stacking,
            &stacking,
        )?;
        Ok(())
    }

    /// Update `_NET_WM_DESKTOP` for a single client after its tags changed.
    ///
    /// This used to be done for every client from [`Self::update_client_list`],
    /// which is also called on focus changes: switching focus then wrote one
    /// property per window for no reason. The value is only meaningful when the
    /// tag assignment actually moves.
    pub(crate) fn update_client_desktop(&self, key: usize) {
        let Some(client) = self.clients.get(key) else {
            return;
        };
        let desktop = if client.tags == 0 {
            0
        } else {
            client.tags.trailing_zeros()
        };
        self.atoms
            .set_u32(
                &self.conn,
                client.window,
                self.atoms.net_wm_desktop,
                &[desktop],
            )
            .ok();
    }

    pub fn update_focus(&self) -> Result<()> {
        let active = self
            .focused_client()
            .and_then(|k| self.clients.get(k))
            .map(|c| c.window)
            .unwrap_or(0);
        self.atoms.set_window(
            &self.conn,
            self.root,
            self.atoms.net_active_window,
            &[active],
        )?;
        self.atoms.set_u32(
            &self.conn,
            self.root,
            self.atoms.net_current_desktop,
            &[self.current_desktop_index()],
        )?;
        let selected: Vec<u32> = self.monitors.iter().map(|m| m.selected_tags).collect();
        self.atoms.set_u32(
            &self.conn,
            self.root,
            self.atoms.dwm_selected_tags,
            &selected,
        )?;
        let workareas: Vec<u32> = self
            .monitors
            .iter()
            .flat_map(|m| {
                [
                    m.geometry.x as u32,
                    m.geometry.y as u32,
                    m.geometry.w,
                    m.geometry.h,
                ]
            })
            .collect();
        self.atoms
            .set_u32(&self.conn, self.root, self.atoms.net_workarea, &workareas)?;
        Ok(())
    }

    // ------------------------------------------------------------- clients

    pub fn execute(&mut self, action: Action) {
        match action {
            Action::Spawn(argv) => self.spawn(argv),
            Action::Menu(mode) => self.spawn_launcher_menu(mode),
            Action::Calendar => self.spawn_calendar(),
            Action::Network => self.spawn_network(),
            Action::Volume => self.spawn_volume(),
            Action::VolumeStep(step) => self.spawn(if step > 0 {
                crate::config::VOL_UP
            } else {
                crate::config::VOL_DOWN
            }),
            Action::BrightnessStep(step) => self.spawn(if step > 0 {
                crate::config::BRIGHTER
            } else {
                crate::config::DIMMER
            }),
            Action::Battery => self.spawn_battery(),
            Action::Screen => self.spawn_screen(),
            Action::Power => self.spawn_power(),
            Action::Bluetooth => self.spawn_bluetooth(),
            Action::ToggleBar => self.toggle_bar(),
            Action::ToggleVacantTags => self.toggle_vacant_tags(),
            Action::FocusStack(dir) => self.focus_stack(dir),
            Action::FocusDirection(dir) => self.focus_direction(dir),
            Action::CycleWorkspace(dir) => self.cycle_workspace(dir),
            Action::IncNmMaster(d) => self.inc_nmaster(d),
            Action::SetMFact(d) => self.set_mfact(d),
            Action::Zoom => self.zoom(),
            Action::MoveMouse => self.move_mouse(),
            Action::ResizeMouse => self.resize_mouse(),
            Action::ViewTag(mask) => self.view(mask),
            Action::ToggleViewTag(mask) => self.toggle_view(mask),
            Action::Tag(mask) => self.tag(mask),
            Action::ToggleTag(mask) => self.toggle_tag(mask),
            Action::KillClient => self.kill_client(),
            Action::ForceKillClient => self.force_kill_client(),
            Action::SetLayout(i) => self.set_layout(i),
            Action::NextLayout => self.next_layout(),
            Action::ToggleGaps => self.toggle_gaps(),
            Action::ToggleFloating => self.toggle_floating(),
            Action::ToggleScratchpad => self.toggle_scratchpad(),
            Action::FocusMon(d) => self.focus_mon(d),
            Action::TagMon(d) => self.tag_mon(d),
            Action::Refresh => self.refresh(),
            Action::Restart => {
                if let Err(e) = self.restart() {
                    tracing::error!("{e}");
                }
            }
            Action::Quit => self.quit(),
        }
    }

    // --------------------------------------------------------- randr / bars

    /// Resolve the keysym selected by the event's shift state.
    pub fn keysym_for(&self, keycode: u8, state: u16) -> u32 {
        let level = if state & CLEANMASK & crate::keys::SHIFT != 0 {
            1
        } else {
            0
        };
        self.keymap
            .lookup(keycode, level)
            .or_else(|| self.keymap.lookup(keycode, 0))
            .unwrap_or(0)
    }

    pub fn mods_for(&self, state: u16) -> u16 {
        state & CLEANMASK
    }

    pub fn reload_keymap(&mut self) -> Result<()> {
        let reply = self
            .conn
            .get_keyboard_mapping(
                self.conn.setup().min_keycode,
                self.conn.setup().max_keycode - self.conn.setup().min_keycode + 1,
            )?
            .reply()?;
        self.keymap = KeyMap::new(
            self.conn.setup().min_keycode,
            reply.keysyms_per_keycode,
            reply.keysyms.clone(),
        );
        self.grab_keys()
    }
}

impl Drop for Wm {
    fn drop(&mut self) {
        // A popup owns a separate X11 connection and its own input grabs, so
        // dropping the WM connection alone would not close that window.
        self.stop_popup_child();
        // Release the Composite overlay and the screen selection on every exit
        // path, not just the explicit quit/restart ones.
        self.stop_compositor();
    }
}

/// Define the root window's pointer as the classic `left_ptr` glyph.
/// Failure is non-fatal: the WM works without a custom cursor.
fn set_root_cursor(conn: &RustConnection, root: Window) {
    const XC_LEFT_PTR: u16 = 68;
    let Ok(font) = conn.generate_id() else { return };
    let Ok(cursor) = conn.generate_id() else {
        return;
    };
    if conn.open_font(font, b"cursor").is_err() {
        return;
    }
    let created = conn.create_glyph_cursor(
        cursor,
        font,
        font,
        XC_LEFT_PTR,
        XC_LEFT_PTR + 1,
        0,
        0,
        0,
        0xffff,
        0xffff,
        0xffff,
    );
    if created.is_ok() {
        conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().cursor(cursor))
            .ok();
        // The window keeps its own reference; the id is no longer needed.
        conn.free_cursor(cursor).ok();
    }
    conn.close_font(font).ok();
}

/// Read the fields of `WM_NORMAL_HINTS` we honour.
pub(crate) fn read_size_hints(atoms: &Atoms, conn: &RustConnection, window: Window) -> SizeHints {
    // XSizeHints field order (Xutil.h): flags, x, y, width, height, min*,
    // max*, width_inc, height_inc, min_aspect.x/y, max_aspect.x/y, base*.
    const P_MIN_SIZE: u32 = 1 << 4;
    const P_MAX_SIZE: u32 = 1 << 5;
    const P_RESIZE_INC: u32 = 1 << 6;
    const P_ASPECT: u32 = 1 << 7;
    const P_BASE_SIZE: u32 = 1 << 8;

    let values = atoms.get_u32(conn, window, atoms.wm_normal_hints);
    let get = |i: usize| values.get(i).copied().unwrap_or(0);
    let flags = get(0);
    let mut hints = SizeHints::default();

    if flags & P_BASE_SIZE != 0 {
        hints.base_w = get(15);
        hints.base_h = get(16);
    } else if flags & P_MIN_SIZE != 0 {
        hints.base_w = get(5);
        hints.base_h = get(6);
    }
    if flags & P_RESIZE_INC != 0 {
        hints.width_inc = get(9);
        hints.height_inc = get(10);
    }
    if flags & P_MAX_SIZE != 0 {
        hints.max_w = get(7);
        hints.max_h = get(8);
    }
    if flags & P_MIN_SIZE != 0 {
        hints.min_w = get(5);
        hints.min_h = get(6);
    } else if flags & P_BASE_SIZE != 0 {
        hints.min_w = get(15);
        hints.min_h = get(16);
    }
    if flags & P_ASPECT != 0 && get(11) > 0 && get(12) > 0 && get(13) > 0 && get(14) > 0 {
        hints.min_aspect = (get(11), get(12));
        hints.max_aspect = (get(13), get(14));
    }
    hints
}

/// Next layout in configured order. `NextLayout` used to flip between two
/// remembered slots, which could never reach all configured layouts.
fn next_layout_kind(layouts: &[LayoutKind], current: LayoutKind) -> LayoutKind {
    if layouts.is_empty() {
        return current;
    }
    let pos = layouts
        .iter()
        .position(|&kind| kind == current)
        .unwrap_or(0);
    layouts[(pos + 1) % layouts.len()]
}

/// The layout `ToggleGaps` switches to: plain tiling when the gapped layout is
/// active, the gapped layout from everywhere else. Unchanged when the gapped
/// layout is not configured.
fn toggle_gap_layout(layouts: &[LayoutKind], current: LayoutKind) -> LayoutKind {
    if !layouts.contains(&LayoutKind::ClockwiseGaps) {
        return current;
    }
    match current {
        LayoutKind::ClockwiseGaps if layouts.contains(&LayoutKind::Clockwise) => {
            LayoutKind::Clockwise
        }
        LayoutKind::ClockwiseGaps => current,
        _ => LayoutKind::ClockwiseGaps,
    }
}

/// Put RandR rectangles into a stable top-to-bottom, left-to-right order and
/// drop duplicates. Cloned outputs can otherwise produce two bars/tag sets on
/// the same screen, and an unordered reply would shuffle per-monitor state on
/// every hotplug event.
fn normalize_rects(mut rects: Vec<Rect>) -> Vec<Rect> {
    rects.retain(|r| r.w > 0 && r.h > 0);
    rects.sort_by_key(|r| (r.y, r.x));
    rects.dedup();
    rects
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
#[cfg(test)]
mod x_tests;
