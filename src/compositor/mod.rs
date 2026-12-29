//! A small built-in compositor.
//!
//! Without a compositor every client paints directly into the scan-out
//! buffer. Moving or resizing a window therefore updates the visible screen
//! while the display is being scanned, which is the tearing seen during
//! window drags. Presenting only the bar through Present is not enough: the
//! client windows still bypass it.
//!
//! This module implements the same core mechanism picom uses:
//!
//! 1. Redirect every child of the root window with `Composite` manual update,
//!    so the X server stores each top-level window in an off-screen pixmap
//!    instead of painting it directly.
//! 2. Track drawable changes with `Damage`, subscribe to structure changes on
//!    every descendant (including InputOnly containers), and keep stacking
//!    order from the root window's child list. Descendant damage is routed to
//!    the owning top-level Composite surface.
//! 3. Before sampling client pixmaps, use an X Sync screen fence to wait for
//!    rendering requests already dispatched by all clients on this X screen.
//! 4. Paint the root background and every visible window into one of two
//!    full-screen back buffers with `Render`.
//! 5. Trigger the same buffer's fence after composition and pass it to Present,
//!    so the server cannot read the output before our Render work has completed.
//!
//! Two invariants are load-bearing and must not be relaxed:
//!
//! * X Sync is used in two ordered phases. Before painting, TriggerFence +
//!   AwaitFence waits for already-dispatched client rendering on this screen;
//!   after painting, the fence is triggered again and passed to Present so the
//!   compositor's own Render work is complete before the output is consumed.
//! * A submitted pixmap belongs to the server until `PresentIdleNotify`.
//!   `CompleteNotify` is NOT that signal; releasing a buffer on completion let
//!   the next frame's background pass overwrite pixels a copy was still
//!   reading, which showed the wallpaper through opaque windows.
//!
//! The overlay window has an empty input shape, so pointer and keyboard input
//! still reach the redirected windows underneath it. If any required
//! extension is missing (or another compositor already owns the screen), the
//! compositor stays disabled and dwm keeps its normal direct-rendering path.

use crate::util::clamp_i16;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::composite::{self, ConnectionExt as CompositeConnectionExt, Redirect};
use x11rb::protocol::damage::{self, ConnectionExt as DamageConnectionExt, ReportLevel};
use x11rb::protocol::present::{
    self as present_proto, ConnectionExt as PresentConnectionExt, EventMask as PresentEventMask,
};
use x11rb::protocol::randr::ConnectionExt as RandrConnectionExt;
use x11rb::protocol::render::{
    self, Color, ConnectionExt as RenderConnectionExt, CreatePictureAux, PictOp, Pictformat,
    Picture, Repeat,
};
use x11rb::protocol::shape::{self, ConnectionExt as ShapeConnectionExt, SK, SO};
use x11rb::protocol::sync::{self, ConnectionExt as SyncConnectionExt, Fence};
use x11rb::protocol::xfixes::{ConnectionExt as XfixesConnectionExt, Region};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ConnectionExt as XprotoConnectionExt,
    CreateWindowAux, EventMask, ImageFormat, MapState, Pixmap, Rectangle, Visualid, Window,
    WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::present;

/// X Present protocol bit for `PresentOptionCopy`.
const PRESENT_OPTION_COPY: u32 = 1 << 1;

/// Copy-mode frames between page-flip recovery probes. A transient
/// downgrade (typically right after resume, while the driver reinitialises)
/// must not latch damage-copy mode forever: large damage copies can miss
/// the vertical blank and tear, while a successful flip is tear-free.
const COPY_FLIP_PROBE_INTERVAL: u32 = 180;

/// Whether this frame should probe for page-flip recovery in copy mode.
fn flip_probe_due(copy_mode: bool, auto_policy: bool, force_copy: bool, copy_frames: u32) -> bool {
    copy_mode
        && auto_policy
        && !force_copy
        && copy_frames > 0
        && copy_frames % COPY_FLIP_PROBE_INTERVAL == 0
}

/// A submitted frame that never completes must not wedge the pipeline. Two
/// seconds is far beyond any plausible vertical blank interval.
const PENDING_FRAME_TIMEOUT: Duration = Duration::from_secs(2);

/// Gaps between the repaints that follow a resize. A client repaints its new
/// backing pixmap some time after the ConfigureNotify, and a damage report can
/// describe only part of what it drew; the repaints make sure a stale edge
/// line (a border strip, or the unpainted padding of a terminal grid) never
/// stays on screen once the client has settled.
const RESIZE_SETTLE_STEPS: [Duration; 3] = [
    Duration::from_millis(24),
    Duration::from_millis(60),
    Duration::from_millis(150),
];

/// Delay before the final settle pass (one more full-window damage after
/// the Expose-driven repaint had time to land, so late-repainting
/// clients cannot leave stale texels in copy mode).
const SETTLE_FINAL_DELAY: Duration = Duration::from_millis(250);

/// Consecutive frames abandoned because a window surface was missing. Bounded
/// so a genuinely dead window cannot stall presentation forever.
const MAX_HOLE_RETRIES: u8 = 3;

/// Present frames that may time out in a row before the compositor declares
/// its output path dead and asks the WM to rebuild it.
const MAX_STALLED_FRAMES: u8 = 3;
/// Frames in a row that gave up on an unnameable window surface before the
/// compositor assumes its Composite state is stale and asks for a rebuild.
const MAX_HOLE_FRAMES: u8 = 4;
/// Bound the damage rectangle list; a bounding box is cheaper once fragmented.
const MAX_DAMAGE_RECTS: usize = 32;
/// Output buffers rebuilt inside one `BUFFER_REBUILD_WINDOW` that count as a
/// runaway allocation loop.
const MAX_BUFFER_REBUILDS: u8 = 6;
const BUFFER_REBUILD_WINDOW: Duration = Duration::from_secs(10);

/// Runtime health of the compositor's output path. Pure bookkeeping so the
/// recovery thresholds can be tested without an X server.
#[derive(Debug, Default)]
struct Health {
    stalled_frames: u8,
    hole_frames: u8,
    rebuilds: Vec<Instant>,
}

impl Health {
    /// A Present frame never completed. True once the limit is reached.
    fn note_stall(&mut self) -> bool {
        self.stalled_frames = self.stalled_frames.saturating_add(1);
        self.stalled_frames >= MAX_STALLED_FRAMES
    }

    /// A Present frame completed normally.
    fn note_frame_completed(&mut self) {
        self.stalled_frames = 0;
    }

    /// A frame was abandoned for good because a surface could not be named.
    fn note_hole_frame(&mut self) -> bool {
        self.hole_frames = self.hole_frames.saturating_add(1);
        self.hole_frames >= MAX_HOLE_FRAMES
    }

    /// A frame was presented with every surface in place.
    fn note_clean_frame(&mut self) {
        self.hole_frames = 0;
    }

    /// The output buffers were (re)allocated. True when that keeps happening.
    fn note_buffer_rebuild(&mut self, now: Instant) -> bool {
        self.rebuilds
            .retain(|&at| now.saturating_duration_since(at) < BUFFER_REBUILD_WINDOW);
        self.rebuilds.push(now);
        self.rebuilds.len() > usize::from(MAX_BUFFER_REBUILDS)
    }
}

/// Axis-aligned rectangle in root coordinates, stored as two corners so that
/// unions are plain min/max arithmetic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
}

impl Area {
    fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        let w = i32::try_from(w).unwrap_or(i32::MAX);
        let h = i32::try_from(h).unwrap_or(i32::MAX);
        Self {
            x1: x,
            y1: y,
            x2: x.saturating_add(w),
            y2: y.saturating_add(h),
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
            x2: self.x2.max(other.x2),
            y2: self.y2.max(other.y2),
        }
    }

    fn intersects(self, other: Self) -> bool {
        self.x1 < other.x2 && other.x1 < self.x2 && self.y1 < other.y2 && other.y1 < self.y2
    }

    /// True when `other` lies wholly inside this area (edges may touch).
    fn contains(self, other: Self) -> bool {
        other.x1 >= self.x1 && other.y1 >= self.y1 && other.x2 <= self.x2 && other.y2 <= self.y2
    }

    /// Clip to the screen. `None` when nothing visible remains.
    fn clamp(self, width: u16, height: u16) -> Option<Self> {
        let area = Self {
            x1: self.x1.max(0),
            y1: self.y1.max(0),
            x2: self.x2.min(i32::from(width)),
            y2: self.y2.min(i32::from(height)),
        };
        (area.x1 < area.x2 && area.y1 < area.y2).then_some(area)
    }

    fn covers(self, width: u16, height: u16) -> bool {
        self.x1 <= 0 && self.y1 <= 0 && self.x2 >= i32::from(width) && self.y2 >= i32::from(height)
    }

    /// Convert an already clamped area to an X rectangle.
    fn rectangle(self) -> Rectangle {
        Rectangle {
            x: i16::try_from(self.x1).unwrap_or(0),
            y: i16::try_from(self.y1).unwrap_or(0),
            width: u16::try_from(self.x2 - self.x1).unwrap_or(u16::MAX),
            height: u16::try_from(self.y2 - self.y1).unwrap_or(u16::MAX),
        }
    }
}

impl From<Rectangle> for Area {
    fn from(r: Rectangle) -> Self {
        Self::new(r.x.into(), r.y.into(), r.width.into(), r.height.into())
    }
}

/// What the accumulated damage means for the next copy-mode frame.
enum FrameDamage {
    /// Everything that changed is off-screen: nothing to present.
    OffScreen,
    /// Paint and copy exactly these rectangles.
    Region(Vec<Rectangle>),
    /// No damage was recorded (a structural change set `dirty`): repaint all.
    Full,
}

/// How the compositor hands frames to Present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentPolicy {
    /// Page flip while the driver allows it; switch to full-frame copies
    /// when a flip is impossible or was downgraded.
    Auto,
    /// Always request page flips.
    Flip,
    /// Always use full-frame copies.
    DamageCopy,
}

impl PresentPolicy {
    fn from_env() -> Self {
        match std::env::var("RWM_PRESENT_MODE")
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref()
        {
            Ok("flip") => Self::Flip,
            Ok("damage-copy") | Ok("copy") => Self::DamageCopy,
            _ => Self::Auto,
        }
    }
}

/// Number of distinct active CRTC rectangles. Present can page-flip a window
/// only when it matches one CRTC exactly; the overlay spans the whole screen,
/// so more than one distinct rectangle means a flip is never possible.
fn distinct_crtc_boxes(boxes: &[(i16, i16, u16, u16)]) -> usize {
    let mut unique: Vec<(i16, i16, u16, u16)> = boxes.to_vec();
    unique.sort_unstable();
    unique.dedup();
    unique.len()
}

/// One full-screen render target. Present keeps the pixmap busy until the
/// server reports it idle.
struct Buffer {
    pixmap: Pixmap,
    picture: Picture,
    /// Screen-scoped Sync fence created on `pixmap`'s screen. Each frame uses
    /// it first to wait for dispatched client rendering, then again to order
    /// this compositor's Render work before Present consumes the output.
    /// `NONE` when Sync fences are unavailable; `render` uses a readback only
    /// for output-buffer ordering in that fallback mode.
    fence: Fence,
    /// Serial of the frame currently using this buffer.
    serial: u32,
    in_use: bool,
    /// Screen areas changed since this buffer was last painted.
    stale: Vec<Area>,
}

/// The desktop background, sampled from the root background pixmap.
///
/// The root window's own pixels must not be used as the background: with a
/// manual redirect the server does not repaint the root underneath windows,
/// so its contents still hold whatever was on screen before redirection.
struct RootBackground {
    picture: Picture,
}

/// Cached state for one top-level window.
struct WindowEntry {
    /// Named reference to the window's off-screen storage. It is recreated
    /// whenever the window is mapped or resized, as the Composite protocol
    /// requires.
    pixmap: Option<Pixmap>,
    picture: Option<Picture>,
    /// Exact dimensions reported by the named Composite pixmap. During an
    /// interactive resize these can briefly differ from cached ConfigureNotify
    /// geometry, so rendering must use the pixmap's real dimensions.
    surface_width: u16,
    surface_height: u16,
    format: Pictformat,
    depth: u8,
    /// Outer top-left corner in root coordinates, as reported by X.
    x: i16,
    y: i16,
    /// Interior size, excluding the border.
    w: u16,
    h: u16,
    bw: u16,
    /// Set while the pre-resize surface is still shown, waiting for the
    /// client to draw at its new size.
    held: Option<Hold>,
    override_redirect: bool,
    /// A drop shadow is drawn around this window.
    shadow: bool,
    /// Render alpha requested through `_NET_WM_WINDOW_OPACITY`.
    opacity: u16,
}

#[derive(Clone, Copy)]
struct Hold {
    /// When the new surface is shown, unless further drawing postpones it.
    until: Instant,
    /// Latest moment the old surface may still be shown.
    deadline: Instant,
    /// The client has drawn at least once since the resize.
    drawn: bool,
    /// Sequence number of the damage reset: older DamageNotify events are
    /// about drawing that happened before the resize.
    after: u16,
    /// Where the old image was shown; a resize from the left or top moves the
    /// window, and the old image must not move with it.
    x: i16,
    y: i16,
}

/// Longest a resized window that draws nothing keeps its old contents.
const RESIZE_HOLD: Duration = Duration::from_millis(300);
/// A redraw is complete once the client has been quiet this long.
const REDRAW_QUIET: Duration = Duration::from_millis(8);
/// Longest wait for that quiet after the first draw, so that a window which
/// draws continuously (video, a busy terminal) is not frozen.
const REDRAW_LIMIT: Duration = Duration::from_millis(40);

impl WindowEntry {
    /// Outer rectangle (border included) in root coordinates.
    fn outer_area(&self) -> Area {
        let (width, height) = self.shown_size();
        let (x, y) = self.shown_origin();
        Area::new(i32::from(x), i32::from(y), width, height)
    }

    /// Top-left corner on screen.
    fn shown_origin(&self) -> (i16, i16) {
        self.held.map_or((self.x, self.y), |hold| (hold.x, hold.y))
    }

    /// Size on screen, border included. A held window keeps its whole old
    /// image, so that its borders do not vanish while the client redraws.
    fn shown_size(&self) -> (u32, u32) {
        if self.held.is_some() {
            (
                u32::from(self.surface_width),
                u32::from(self.surface_height),
            )
        } else {
            let border = u32::from(self.bw) * 2;
            (u32::from(self.w) + border, u32::from(self.h) + border)
        }
    }

    /// True when the whole outer rectangle lies outside the screen. Damage
    /// from such a window cannot change any visible pixel.
    fn off_screen(&self, width: u16, height: u16) -> bool {
        let border = i32::from(self.bw) * 2;
        let w = i32::from(self.w) + border;
        let h = i32::from(self.h) + border;
        let x = i32::from(self.x);
        let y = i32::from(self.y);
        x + w <= 0 || y + h <= 0 || x >= i32::from(width) || y >= i32::from(height)
    }
}

mod damage_track;
mod effects;
mod events;
mod frame;
mod surface;
mod unredirect;

use self::effects::{read_opacity, with_shadow};
use self::surface::*;
use self::unredirect::UNREDIRECT_DELAY;

pub struct Compositor {
    root: Window,
    depth: u8,
    width: u16,
    height: u16,
    overlay: Window,
    overlay_acquired: bool,
    /// Small unmapped window that owns `_NET_WM_CM_Sn`.
    selection_window: Window,
    redirected: bool,
    /// Present event context selected on the overlay, or `NONE`.
    present_events: u32,
    selection_owned: bool,
    /// Compositing may be suspended under an opaque fullscreen window.
    unredirect_allowed: bool,
    unredirected: bool,
    /// Since when the screen has been covered, for the unredirect delay.
    covered_since: Option<Instant>,
    active: bool,
    /// A frame is waiting to be rendered.
    dirty: bool,
    /// The window tree changed and has to be re-scanned before rendering.
    sync_needed: bool,
    /// A Configure/structure change requires one server-authoritative geometry
    /// reconciliation before the next frame is composed.
    geometry_check_needed: bool,
    serial: u32,
    msc_ready: bool,
    /// Since when a frame has been waiting for a buffer that never idles.
    starved_since: Option<Instant>,
    /// When this instance was created, for the MSC bootstrap watchdog.
    started: Instant,
    /// At most one frame is queued at a time to avoid stale frames building up.
    pending_serial: Option<u32>,
    /// Protocol sequence number of the last Present request.
    present_sequence: Option<u64>,
    /// When the pending frame was submitted, for the completion watchdog.
    pending_since: Option<Instant>,
    /// Consecutive frames abandoned because a surface could not be named.
    hole_retries: u8,
    /// Failure counters that decide when the WM must rebuild the compositor.
    health: Health,
    /// Set when the compositor gave up on itself and wants to be rebuilt.
    failed: bool,
    /// Set after warning once that the server downgraded a requested flip.
    copy_fallback_warned: bool,
    /// Diagnostic override: ask Present for a copy instead of a flip.
    force_copy: bool,
    policy: PresentPolicy,
    /// Several CRTCs are active, so a page flip is impossible.
    multi_crtc: bool,
    /// Copy mode retains one output image and applies tracked damage regions.
    copy_mode: bool,
    /// Back buffer that holds the persistent image in copy mode.
    copy_buffer: Option<usize>,
    /// Copy-mode frames presented since entering copy mode; drives the
    /// periodic page-flip recovery probe.
    copy_frames: u32,
    /// Serial of an outstanding flip-probe frame, if any.
    probe_serial: Option<u32>,
    /// Windows that were just resized: next repaint time and the index of the
    /// settle step that is due next.
    settling: HashMap<Window, (Instant, usize)>,
    /// XFixes is available, so exact accumulated Damage parts can be fetched.
    xfixes: bool,
    /// Sync >= 3.1 is available, so rendering can be fenced instead of stalled
    /// with a readback.
    fences: bool,
    /// Descendant window -> its top-level ancestor.
    top_level: HashMap<Window, Window>,
    /// The event mask before this compositor added structure notifications.
    /// Includes InputOnly windows, which have no Damage drawable but can own
    /// drawable descendants whose configure events must still be observed.
    observed_masks: HashMap<Window, EventMask>,
    /// New root size reported by ConfigureNotify, applied once buffers are idle.
    pending_size: Option<(u16, u16)>,
    /// Root children in bottom-to-top stacking order.
    children: Vec<Window>,
    buffers: [Buffer; 2],
    root_background: Option<RootBackground>,
    /// Scratch XFixes region that receives the exact damaged parts.
    damage_parts: Region,
    /// Bounding box covering all pending screen-space damage.
    damage_area: Option<Area>,
    /// Individual pending damage rectangles used for precise copy updates.
    damage_rects: Vec<Area>,
    /// The rectangle list exceeded its limit; use the bounding box instead.
    damage_overflow: bool,
    root_format: Pictformat,
    windows: HashMap<Window, WindowEntry>,
    watched: HashMap<Window, damage::Damage>,
    damage_index: HashMap<damage::Damage, Window>,
    visual_formats: HashMap<Visualid, Pictformat>,
    format_depths: HashMap<Pictformat, u8>,
    fallback_format: Pictformat,
    cm_atom: Atom,
    opacity_atom: Atom,
    shadows: bool,
    animations: bool,
    /// Newly mapped windows still fading in, with their start times.
    fading: HashMap<Window, Instant>,
    root_pixmap_atoms: Vec<Atom>,
}

impl Compositor {
    /// Start a compositor on `root`.
    ///
    /// On any failure the partial state is cleaned up and the caller keeps the
    /// normal, non-composited rendering path.
    pub fn new(conn: &RustConnection, root: Window, screen_num: usize) -> Result<Self> {
        for name in [
            composite::X11_EXTENSION_NAME,
            damage::X11_EXTENSION_NAME,
            render::X11_EXTENSION_NAME,
            shape::X11_EXTENSION_NAME,
            present_proto::X11_EXTENSION_NAME,
        ] {
            if !matches!(conn.extension_information(name), Ok(Some(_))) {
                return Err(anyhow!("{name} extension is unavailable"));
            }
        }

        let composite_version = conn.composite_query_version(0, 4)?.reply()?;
        // 0.4 stops the server from clipping the parent to manually redirected
        // children, so the root picture is a complete background.
        if composite_version.major_version != 0 || composite_version.minor_version < 4 {
            return Err(anyhow!(
                "Composite {}.{} does not support manual overlay composition",
                composite_version.major_version,
                composite_version.minor_version
            ));
        }
        let _ = conn.render_query_version(0, 11)?.reply()?;
        // Some servers (notably Xvfb) reject `DamageCreate` until the
        // extension has been negotiated, so always ask for the version first.
        let damage_version = conn.damage_query_version(1, 1)?.reply()?;
        if damage_version.major_version == 0 {
            return Err(anyhow!("Damage extension is too old"));
        }
        let present_version = conn.present_query_version(1, 0)?.reply()?;
        if present_version.major_version == 0 {
            return Err(anyhow!("Present extension is too old"));
        }

        let formats = conn.render_query_pict_formats()?.reply()?;
        let attrs = conn.get_window_attributes(root)?.reply()?;
        let geom = conn.get_geometry(root)?.reply()?;

        let mut visual_formats = HashMap::new();
        let mut format_depths = HashMap::new();
        let mut fallback_format = 0;
        if let Some(screen) = formats.screens.get(screen_num) {
            fallback_format = screen.fallback;
            for depth in &screen.depths {
                for visual in &depth.visuals {
                    visual_formats.insert(visual.visual, visual.format);
                }
            }
        }
        for format in &formats.formats {
            format_depths.insert(format.id, format.depth);
        }
        let root_format = visual_formats
            .get(&attrs.visual)
            .copied()
            .or_else(|| Some(fallback_format).filter(|&f| f != 0))
            .ok_or_else(|| anyhow!("no Render format for the root visual"))?;

        let cm_name = format!("_NET_WM_CM_S{screen_num}");
        let cm_atom = conn.intern_atom(false, cm_name.as_bytes())?.reply()?.atom;
        if conn.get_selection_owner(cm_atom)?.reply()?.owner != x11rb::NONE {
            return Err(anyhow!("another compositor is already running"));
        }

        let force_copy = env_flag("RWM_PRESENT_FORCE_COPY");

        let mut comp = Self {
            root,
            depth: geom.depth,
            width: geom.width,
            height: geom.height,
            overlay: x11rb::NONE,
            overlay_acquired: false,
            selection_window: x11rb::NONE,
            redirected: false,
            present_events: x11rb::NONE,
            selection_owned: false,
            unredirect_allowed: !env_flag("RWM_NO_UNREDIRECT"),
            unredirected: false,
            covered_since: None,
            active: false,
            dirty: true,
            sync_needed: true,
            geometry_check_needed: true,
            serial: 0,
            msc_ready: false,
            starved_since: None,
            started: Instant::now(),
            pending_serial: None,
            present_sequence: None,
            pending_since: None,
            hole_retries: 0,
            health: Health::default(),
            failed: false,
            copy_fallback_warned: false,
            force_copy,
            policy: PresentPolicy::from_env(),
            multi_crtc: false,
            copy_mode: false,
            copy_buffer: None,
            copy_frames: 0,
            probe_serial: None,
            settling: HashMap::new(),
            xfixes: false,
            fences: false,
            top_level: HashMap::new(),
            observed_masks: HashMap::new(),
            pending_size: None,
            children: Vec::new(),
            buffers: [
                Buffer {
                    pixmap: x11rb::NONE,
                    picture: x11rb::NONE,
                    fence: x11rb::NONE,
                    serial: 0,
                    in_use: false,
                    stale: Vec::new(),
                },
                Buffer {
                    pixmap: x11rb::NONE,
                    picture: x11rb::NONE,
                    fence: x11rb::NONE,
                    serial: 0,
                    in_use: false,
                    stale: Vec::new(),
                },
            ],
            root_background: None,
            damage_parts: x11rb::NONE,
            root_format,
            windows: HashMap::new(),
            watched: HashMap::new(),
            damage_index: HashMap::new(),
            damage_area: None,
            damage_rects: Vec::new(),
            damage_overflow: false,
            visual_formats,
            format_depths,
            fallback_format,
            cm_atom,
            opacity_atom: x11rb::NONE,
            shadows: false,
            animations: false,
            fading: HashMap::new(),
            root_pixmap_atoms: Vec::new(),
        };

        match comp.init(conn) {
            Ok(()) => Ok(comp),
            Err(err) => {
                comp.shutdown(conn);
                Err(err)
            }
        }
    }

    fn init(&mut self, conn: &RustConnection) -> Result<()> {
        self.opacity_atom = conn
            .intern_atom(false, b"_NET_WM_WINDOW_OPACITY")?
            .reply()?
            .atom;
        for name in [b"_XROOTPMAP_ID".as_slice(), b"ESETROOT_PMAP_ID".as_slice()] {
            let atom = conn.intern_atom(false, name)?.reply()?.atom;
            self.root_pixmap_atoms.push(atom);
        }

        self.overlay = conn
            .composite_get_overlay_window(self.root)?
            .reply()?
            .overlay_win;
        self.overlay_acquired = true;

        // The overlay is a full-screen window above everything else. Empty
        // input shape makes it transparent to pointer and keyboard events.
        conn.shape_rectangles(
            SO::SET,
            SK::INPUT,
            ClipOrdering::UNSORTED,
            self.overlay,
            0,
            0,
            &[],
        )?
        .check()?;
        conn.change_window_attributes(
            self.overlay,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::EXPOSURE),
        )?
        .check()?;
        conn.map_window(self.overlay)?;

        // A dedicated, never-mapped window owns `_NET_WM_CM_Sn`, matching what
        // picom does. The overlay is only the presentation surface.
        let selection_window = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            selection_window,
            self.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().override_redirect(1),
        )?
        .check()?;
        self.selection_window = selection_window;
        conn.set_selection_owner(selection_window, self.cm_atom, x11rb::CURRENT_TIME)?;
        // Track ownership before verifying so a failed verification still
        // releases the selection during cleanup.
        self.selection_owned = true;
        if conn.get_selection_owner(self.cm_atom)?.reply()?.owner != selection_window {
            return Err(anyhow!("another compositor took the screen selection"));
        }

        // XFixes lets us fetch the exact rectangles accumulated by Damage.
        // It is optional: without it, each Damage event falls back to its
        // bounding rectangle. Present copy updates are full-screen regardless.
        self.xfixes = matches!(
            conn.extension_information(x11rb::protocol::xfixes::X11_EXTENSION_NAME),
            Ok(Some(_))
        ) && conn
            .xfixes_query_version(5, 0)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some();
        if self.xfixes {
            let parts = conn.generate_id()?;
            if conn.xfixes_create_region(parts, &[])?.check().is_ok() {
                self.damage_parts = parts;
            }
        }

        // Sync 3.1 fences provide both barriers used by render(): a
        // screen-wide client-render barrier before sampling windows, and an
        // output-render barrier before Present consumes our back buffer.
        // Without fences, a readback can order only our own output work.
        self.fences = matches!(
            conn.extension_information(sync::X11_EXTENSION_NAME),
            Ok(Some(_))
        ) && conn
            .sync_initialize(3, 1)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| {
                reply.major_version > 3 || (reply.major_version == 3 && reply.minor_version >= 1)
            });
        if self.fences {
            tracing::info!(
                "X Sync screen-render barriers enabled for client and compositor rendering"
            );
        } else {
            tracing::info!(
                "X Sync fences unavailable; client-render synchronization is limited and output frames use a readback barrier"
            );
        }

        self.choose_present_mode(conn);
        self.load_root_background(conn);
        self.create_buffers(conn)?;

        // The root itself is deliberately not watched with Damage: its damage
        // includes drawing on the overlay, so every presented frame would
        // schedule another full repaint. Wallpaper changes arrive as
        // PropertyNotify.

        let event_id = conn.generate_id()?;
        conn.present_select_input(
            event_id,
            self.overlay,
            // CompleteNotify supplies the display MSC. IdleNotify is the ONLY
            // safe signal for reusing a submitted pixmap.
            PresentEventMask::COMPLETE_NOTIFY | PresentEventMask::IDLE_NOTIFY,
        )?
        .check()?;
        self.present_events = event_id;
        // Ask Present for the current MSC asynchronously. Serial zero is
        // reserved for this bootstrap notification; rendered frames use 1+.
        conn.present_notify_msc(self.overlay, 0, 0, 0, 0)?.check()?;

        if self.force_copy {
            tracing::info!("Present copy mode forced by RWM_PRESENT_FORCE_COPY");
        }

        // From here on the screen is blank until the first frame is presented,
        // so fail hard rather than leaving it redirected.
        conn.composite_redirect_subwindows(self.root, Redirect::MANUAL)?
            .check()?;
        self.redirected = true;
        self.active = true;
        Ok(())
    }

    fn create_buffers(&mut self, conn: &RustConnection) -> Result<()> {
        self.copy_buffer = None;
        for buffer in &mut self.buffers {
            if buffer.fence != x11rb::NONE {
                let _ = conn.sync_destroy_fence(buffer.fence);
                buffer.fence = x11rb::NONE;
            }
            if buffer.picture != x11rb::NONE {
                let _ = conn.render_free_picture(buffer.picture);
                buffer.picture = x11rb::NONE;
            }
            if buffer.pixmap != x11rb::NONE {
                let _ = conn.free_pixmap(buffer.pixmap);
                buffer.pixmap = x11rb::NONE;
            }
            buffer.in_use = false;
            buffer.serial = 0;
            // A new pixmap holds nothing yet.
            buffer.stale = vec![Area::new(0, 0, self.width.into(), self.height.into())];

            let pixmap = conn.generate_id()?;
            conn.create_pixmap(self.depth, pixmap, self.root, self.width, self.height)?
                .check()?;

            let picture = conn.generate_id()?;
            if let Err(err) = conn
                .render_create_picture(picture, pixmap, self.root_format, &CreatePictureAux::new())?
                .check()
            {
                let _ = conn.free_pixmap(pixmap);
                return Err(err.into());
            }

            // The fence is screen-scoped (the pixmap selects the screen).
            // Start triggered so the first frame can legally ResetFence before
            // using TriggerFence + AwaitFence as the client-render barrier.
            // After compositing, it is triggered again and supplied to Present
            // to order our own Render work before the output buffer is consumed.
            // If creation fails, retain the readback fallback for output ordering.
            let mut fence = x11rb::NONE;
            if self.fences {
                if let Ok(id) = conn.generate_id() {
                    let created = conn
                        .sync_create_fence(pixmap, id, true)
                        .map(|cookie| cookie.check().is_ok())
                        .unwrap_or(false);
                    if created {
                        fence = id;
                    }
                }
            }

            buffer.pixmap = pixmap;
            buffer.picture = picture;
            buffer.fence = fence;
        }
        Ok(())
    }

    /// Bind the root background pixmap advertised by the wallpaper tool.
    fn load_root_background(&mut self, conn: &RustConnection) {
        self.release_root_background(conn);
        let Some(pixmap) = self.root_background_pixmap(conn) else {
            return;
        };
        let Ok(cookie) = conn.get_geometry(pixmap) else {
            return;
        };
        let Ok(geom) = cookie.reply() else {
            return;
        };
        let Some(format) = self.format_for_depth(geom.depth) else {
            return;
        };
        let Ok(picture) = conn.generate_id() else {
            return;
        };
        let aux = CreatePictureAux::new().repeat(Repeat::NORMAL);
        let Ok(cookie) = conn.render_create_picture(picture, pixmap, format, &aux) else {
            return;
        };
        if cookie.check().is_err() {
            return;
        }
        self.root_background = Some(RootBackground { picture });
    }

    fn root_background_pixmap(&self, conn: &RustConnection) -> Option<Pixmap> {
        for &atom in &self.root_pixmap_atoms {
            let Ok(cookie) = conn.get_property(false, self.root, atom, AtomEnum::PIXMAP, 0, 1)
            else {
                continue;
            };
            let Ok(reply) = cookie.reply() else {
                continue;
            };
            if reply.format != 32 {
                continue;
            }
            if let Some(pixmap) = reply.value32().and_then(|mut values| values.next()) {
                if pixmap != x11rb::NONE {
                    return Some(pixmap);
                }
            }
        }
        None
    }

    fn format_for_depth(&self, depth: u8) -> Option<Pictformat> {
        if self.format_depths.get(&self.root_format) == Some(&depth) {
            return Some(self.root_format);
        }
        self.format_depths
            .iter()
            .find(|(_, format_depth)| **format_depth == depth)
            .map(|(format, _)| *format)
    }

    fn release_root_background(&mut self, conn: &RustConnection) {
        if let Some(background) = self.root_background.take() {
            let _ = conn.render_free_picture(background.picture);
        }
    }

    /// True when this compositor is redirecting the screen.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Pick flip or full-frame copy from the policy and the CRTC layout.
    fn choose_present_mode(&mut self, conn: &RustConnection) {
        self.multi_crtc =
            active_crtc_boxes(conn, self.root).is_some_and(|boxes| distinct_crtc_boxes(&boxes) > 1);
        match self.policy {
            PresentPolicy::Flip => {}
            PresentPolicy::DamageCopy => self.enter_copy_mode("RWM_PRESENT_MODE requested it"),
            PresentPolicy::Auto => {
                if self.multi_crtc {
                    self.enter_copy_mode("the screen spans several CRTCs, so a flip is impossible");
                }
            }
        }
    }

    fn enter_copy_mode(&mut self, reason: &str) {
        if self.copy_mode {
            return;
        }
        self.copy_mode = true;
        self.copy_buffer = None;
        self.copy_frames = 0;
        self.probe_serial = None;
        // The copy buffer must hold a complete image before it is presented
        // make sense, so the first copy-mode frame repaints everything.
        self.damage_everything();
        tracing::info!("Present full-frame copy mode enabled: {reason}");
    }

    /// Leave damage-copy mode after a probe frame completed as a flip.
    fn exit_copy_mode(&mut self) {
        if !self.copy_mode {
            return;
        }
        self.copy_mode = false;
        self.copy_buffer = None;
        self.copy_frames = 0;
        self.probe_serial = None;
        self.damage_everything();
        tracing::info!("Present page flip recovered; leaving full-frame copy mode");
    }

    /// Stop redirecting and release every X resource. Idempotent.
    pub fn shutdown(&mut self, conn: &RustConnection) {
        self.active = false;
        if self.redirected {
            let _ = conn.composite_unredirect_subwindows(self.root, Redirect::MANUAL);
            self.redirected = false;
        }

        let windows: Vec<Window> = self.windows.keys().copied().collect();
        for window in windows {
            self.remove_window(conn, window);
        }
        let observed: Vec<Window> = self.observed_masks.keys().copied().collect();
        for window in observed {
            self.remove_watched(conn, window);
        }

        if self.damage_parts != x11rb::NONE {
            let _ = conn.xfixes_destroy_region(self.damage_parts);
            self.damage_parts = x11rb::NONE;
        }

        for buffer in &mut self.buffers {
            if buffer.fence != x11rb::NONE {
                let _ = conn.sync_destroy_fence(buffer.fence);
                buffer.fence = x11rb::NONE;
            }
            if buffer.picture != x11rb::NONE {
                let _ = conn.render_free_picture(buffer.picture);
                buffer.picture = x11rb::NONE;
            }
            if buffer.pixmap != x11rb::NONE {
                let _ = conn.free_pixmap(buffer.pixmap);
                buffer.pixmap = x11rb::NONE;
            }
            buffer.in_use = false;
            buffer.serial = 0;
        }
        self.copy_buffer = None;
        self.copy_frames = 0;
        self.probe_serial = None;
        self.pending_serial = None;
        self.pending_since = None;
        self.hole_retries = 0;

        self.release_root_background(conn);
        self.children.clear();

        if self.selection_owned {
            // SelectionClear means another compositor already took ownership.
            // Only release the selection if it is still ours.
            let still_owner = conn
                .get_selection_owner(self.cm_atom)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|reply| reply.owner == self.selection_window);
            if still_owner {
                let _ = conn.set_selection_owner(x11rb::NONE, self.cm_atom, x11rb::CURRENT_TIME);
            }
            self.selection_owned = false;
        }
        if self.selection_window != x11rb::NONE {
            let _ = conn.destroy_window(self.selection_window);
            self.selection_window = x11rb::NONE;
        }
        // The overlay can outlive this instance, and so would its event
        // selection: every rebuild would then add duplicate Present events.
        if self.present_events != x11rb::NONE {
            let _ = conn.present_select_input(
                self.present_events,
                self.overlay,
                PresentEventMask::NO_EVENT,
            );
            self.present_events = x11rb::NONE;
        }
        if self.overlay_acquired {
            let _ = conn.composite_release_overlay_window(self.root);
            self.overlay_acquired = false;
        }
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
#[path = "x_tests.rs"]
mod x_tests;
