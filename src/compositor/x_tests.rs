//! Frame-pipeline regression tests against a real X server. Ignored by
//! default; run with `xvfb-run -a -s "-noreset -screen 0 800x600x24" cargo test -- --ignored
//! --test-threads=1`. Without `-noreset` the server restarts between tests.

use super::*;
use std::time::Instant;

/// A compositor in copy mode with a clean damage list, ready to render.
fn fixture() -> (RustConnection, Compositor) {
    let (conn, screen) = x11rb::connect(None).expect("an X server");
    let root = conn.setup().roots[screen].root;
    let mut comp = Compositor::new(&conn, root, screen).expect("compositor");
    comp.msc_ready = true;
    comp.copy_mode = true;
    comp.damage_area = None;
    comp.damage_rects.clear();
    comp.dirty = false;
    (conn, comp)
}

fn damaged(comp: &Compositor, area: Area) -> bool {
    comp.damage_rects.iter().any(|rect| rect.contains(area))
}

#[test]
#[ignore = "needs an X server"]
fn abandoned_frame_keeps_unrelated_damage() {
    let (conn, mut comp) = fixture();
    let window = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        comp.root,
        10,
        10,
        200,
        100,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new(),
    )
    .unwrap();
    conn.map_window(window).unwrap().check().unwrap();
    comp.sync_tree(&conn).unwrap();
    comp.sync_needed = false;
    comp.geometry_check_needed = false;
    // The server's pixmap is ahead of the cached geometry.
    comp.windows.get_mut(&window).unwrap().w = 150;

    let elsewhere = Area::new(500, 500, 40, 40);
    comp.add_damage(elsewhere);
    comp.damage_window(window);
    comp.render(&conn).unwrap();

    assert!(comp.pending_serial.is_none(), "frame must be abandoned");
    assert!(damaged(&comp, elsewhere), "damage elsewhere was lost");
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn skipped_frame_is_repainted_in_full() {
    let (conn, mut comp) = fixture();
    comp.pending_serial = Some(7);
    comp.add_damage(Area::new(0, 0, 5, 5));
    comp.observe(
        &conn,
        &Event::PresentCompleteNotify(present_proto::CompleteNotifyEvent {
            serial: 7,
            kind: present_proto::CompleteKind::PIXMAP,
            mode: present_proto::CompleteMode::SKIP,
            ..Default::default()
        }),
    );
    let full = Area::new(0, 0, u32::from(comp.width), u32::from(comp.height));
    assert!(
        damaged(&comp, full),
        "skipped pixels never reach the screen"
    );
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn stuck_present_wakes_the_loop_and_requests_a_rebuild() {
    let (conn, mut comp) = fixture();
    let long_ago = Instant::now() - PENDING_FRAME_TIMEOUT * 2;

    comp.pending_serial = Some(9);
    comp.pending_since = Some(long_ago);
    assert_eq!(comp.wake_timeout(), Some(Duration::ZERO));

    comp.pending_serial = None;
    comp.pending_since = None;
    comp.msc_ready = false;
    comp.started = long_ago;
    assert_eq!(comp.wake_timeout(), Some(Duration::ZERO));

    comp.present_if_dirty(&conn);
    assert!(comp.needs_restart());
    // The rebuild itself must not wait for an unrelated event.
    assert_eq!(comp.wake_timeout(), Some(Duration::ZERO));
}

/// Feed queued events to the compositor and render until nothing is left.
fn pump(conn: &RustConnection, comp: &mut Compositor) {
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut quiet_since = Instant::now();
    while quiet_since.elapsed() < Duration::from_millis(60) {
        assert!(
            Instant::now() < deadline,
            "compositor never went idle: dirty={} pending={:?} settling={} msc={} busy={:?}",
            comp.dirty,
            comp.pending_serial,
            comp.settling.len(),
            comp.msc_ready,
            [comp.buffers[0].in_use, comp.buffers[1].in_use]
        );
        let mut busy = false;
        while let Some(event) = conn.poll_for_event().unwrap() {
            comp.observe(conn, &event);
            busy = true;
        }
        comp.present_if_dirty(conn);
        conn.flush().unwrap();
        if busy || comp.dirty || comp.pending_serial.is_some() || !comp.settling.is_empty() {
            quiet_since = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(comp.is_active(), "compositor gave up");
}

fn watch_root(conn: &RustConnection, root: Window) {
    let mask = EventMask::STRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_NOTIFY;
    conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().event_mask(mask))
        .unwrap()
        .check()
        .unwrap();
}

#[test]
#[ignore = "needs an X server"]
fn lost_idle_notifications_do_not_freeze_the_screen() {
    let (conn, mut comp) = fixture();
    comp.copy_mode = false;
    pump(&conn, &mut comp);
    let before = comp.serial;
    for buffer in &mut comp.buffers {
        buffer.in_use = true;
    }
    comp.damage_everything();
    comp.present_if_dirty(&conn);
    comp.starved_since = comp.starved_since.map(|at| at - PENDING_FRAME_TIMEOUT * 2);
    comp.present_if_dirty(&conn);
    assert_ne!(comp.serial, before, "no frame was ever submitted again");
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn screen_resize_does_not_wait_for_the_displayed_buffer() {
    let (conn, mut comp) = fixture();
    pump(&conn, &mut comp);
    // A flipped buffer stays busy until another frame replaces it.
    comp.buffers[0].in_use = true;
    comp.pending_size = Some((comp.width - 100, comp.height - 100));
    comp.apply_pending_resize(&conn).unwrap();
    assert!(comp.pending_size.is_none(), "resize was deferred");
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn rebuilds_do_not_accumulate_present_event_selections() {
    let (conn, screen) = x11rb::connect(None).expect("an X server");
    let root = conn.setup().roots[screen].root;
    // Keep the overlay window alive across rebuilds, as a second user would.
    let (holder, _) = x11rb::connect(None).unwrap();
    holder
        .composite_query_version(0, 4)
        .unwrap()
        .reply()
        .unwrap();
    holder
        .composite_get_overlay_window(root)
        .unwrap()
        .reply()
        .unwrap();
    for _ in 0..3 {
        let mut old = Compositor::new(&conn, root, screen).unwrap();
        old.shutdown(&conn);
    }
    conn.get_input_focus().unwrap().reply().unwrap();
    while conn.poll_for_event().unwrap().is_some() {}
    let mut comp = Compositor::new(&conn, root, screen).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    conn.get_input_focus().unwrap().reply().unwrap();
    let mut completes = 0;
    while let Some(event) = conn.poll_for_event().unwrap() {
        completes += usize::from(matches!(event, Event::PresentCompleteNotify(_)));
    }
    assert_eq!(completes, 1, "one MSC reply per live selection");
    comp.shutdown(&conn);
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % u64::from(n)) as u32
    }
}

struct TestWindow {
    id: Window,
    color: u32,
    mapped: bool,
}

/// Compare the screen with a painter's-algorithm model of the window stack.
fn check_screen(conn: &RustConnection, root: Window, windows: &[TestWindow], step: &str) {
    let screen = conn.get_geometry(root).unwrap().reply().unwrap();
    let (sw, sh) = (usize::from(screen.width), usize::from(screen.height));
    let mut expected = vec![0u32; sw * sh];
    for id in conn.query_tree(root).unwrap().reply().unwrap().children {
        let Some(window) = windows.iter().find(|w| w.id == id && w.mapped) else {
            continue;
        };
        let g = conn.get_geometry(id).unwrap().reply().unwrap();
        for y in i32::from(g.y).max(0)..(i32::from(g.y) + i32::from(g.height)).min(sh as i32) {
            for x in i32::from(g.x).max(0)..(i32::from(g.x) + i32::from(g.width)).min(sw as i32) {
                expected[y as usize * sw + x as usize] = window.color;
            }
        }
    }
    let image = conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            root,
            0,
            0,
            screen.width,
            screen.height,
            !0,
        )
        .unwrap()
        .reply()
        .unwrap();
    let wrong = image
        .data
        .chunks_exact(4)
        .zip(&expected)
        .filter(|(px, &want)| u32::from_le_bytes([px[0], px[1], px[2], 0]) != want)
        .count();
    assert_eq!(wrong, 0, "{step}: {wrong} stale or wrong pixels");
}

fn screenshot(conn: &RustConnection, root: Window) -> Vec<u8> {
    let screen = conn.get_geometry(root).unwrap().reply().unwrap();
    conn.get_image(
        ImageFormat::Z_PIXMAP,
        root,
        0,
        0,
        screen.width,
        screen.height,
        !0,
    )
    .unwrap()
    .reply()
    .unwrap()
    .data
}

/// With shadows and translucency there is no simple model of the screen, but
/// incremental repaints must still equal a repaint of everything.
fn check_incremental(conn: &RustConnection, comp: &mut Compositor, step: &str) {
    let incremental = screenshot(conn, comp.root);
    comp.damage_everything();
    pump(conn, comp);
    let full = screenshot(conn, comp.root);
    let wrong = incremental
        .chunks_exact(4)
        .zip(full.chunks_exact(4))
        .filter(|(a, b)| a[..3] != b[..3])
        .count();
    assert_eq!(
        wrong, 0,
        "{step}: {wrong} pixels differ from a full repaint"
    );
}

fn stress(copy_mode: bool, seed: u64, effects: bool) {
    use x11rb::protocol::xproto::{ConfigureWindowAux, StackMode};
    use x11rb::wrapper::ConnectionExt as _;
    let (conn, mut comp) = fixture();
    let (client, _) = x11rb::connect(None).unwrap();
    let root = comp.root;
    watch_root(&conn, root);
    comp.copy_mode = copy_mode;
    comp.policy = if copy_mode {
        PresentPolicy::DamageCopy
    } else {
        PresentPolicy::Flip
    };
    comp.damage_everything();
    comp.set_effects(effects, effects);
    let opacity = client
        .intern_atom(false, b"_NET_WM_WINDOW_OPACITY")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    let mut rng = Rng(seed);
    let mut windows: Vec<TestWindow> = Vec::new();
    for step in 0..300 {
        // What resume recovery does: drop every X resource and start over.
        if step % 100 == 99 {
            let policy = comp.policy;
            comp.shutdown(&conn);
            let screen = 0;
            comp = Compositor::new(&conn, root, screen).expect("rebuild");
            comp.policy = policy;
            comp.copy_mode = copy_mode;
            comp.set_effects(effects, effects);
            comp.damage_everything();
        }
        // Several changes per frame, so events queue up behind rendering.
        for _ in 0..=rng.below(4) {
            let op = if windows.len() < 3 { 0 } else { rng.below(8) };
            let x = rng.below(900) as i32 - 100;
            let y = rng.below(700) as i32 - 80;
            let (w, h) = (20 + rng.below(400), 20 + rng.below(300));
            if op == 0 && windows.len() < 8 {
                let id = client.generate_id().unwrap();
                let color = 0x40_40_40 + rng.below(0x80_80_80);
                client
                    .create_window(
                        x11rb::COPY_DEPTH_FROM_PARENT,
                        id,
                        root,
                        x as i16,
                        y as i16,
                        w as u16,
                        h as u16,
                        0,
                        WindowClass::INPUT_OUTPUT,
                        x11rb::COPY_FROM_PARENT,
                        &CreateWindowAux::new().background_pixel(color),
                    )
                    .unwrap();
                client.map_window(id).unwrap();
                windows.push(TestWindow {
                    id,
                    color,
                    mapped: true,
                });
                continue;
            }
            if windows.is_empty() {
                continue;
            }
            let i = rng.below(windows.len() as u32) as usize;
            let id = windows[i].id;
            let aux = ConfigureWindowAux::new();
            match op {
                1 => drop(client.configure_window(id, &aux.x(x).y(y)).unwrap()),
                2 => drop(
                    client
                        .configure_window(id, &aux.width(w).height(h))
                        .unwrap(),
                ),
                3 => drop(
                    client
                        .configure_window(id, &aux.x(x).y(y).width(w).height(h))
                        .unwrap(),
                ),
                4 => drop(
                    client
                        .configure_window(id, &aux.stack_mode(StackMode::ABOVE))
                        .unwrap(),
                ),
                5 => {
                    client.unmap_window(id).unwrap();
                    windows[i].mapped = false;
                }
                6 => {
                    client.map_window(id).unwrap();
                    windows[i].mapped = true;
                }
                7 => {
                    client.destroy_window(id).unwrap();
                    windows.remove(i);
                }
                _ if effects => {
                    let value = [rng.below(u32::MAX), u32::MAX][rng.below(2) as usize];
                    client
                        .change_property32(
                            x11rb::protocol::xproto::PropMode::REPLACE,
                            id,
                            opacity,
                            x11rb::protocol::xproto::AtomEnum::CARDINAL,
                            &[value],
                        )
                        .unwrap();
                }
                _ => {}
            }
        }
        client.get_input_focus().unwrap().reply().unwrap();
        // Sometimes render only part of the backlog before more changes land.
        if rng.below(3) == 0 {
            if let Some(event) = conn.poll_for_event().unwrap() {
                comp.observe(&conn, &event);
            }
            comp.present_if_dirty(&conn);
            continue;
        }
        pump(&conn, &mut comp);
        let label = format!("seed {seed} step {step}");
        if effects {
            check_incremental(&conn, &mut comp, &label);
        } else {
            check_screen(&conn, root, &windows, &label);
        }
    }
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn randomized_scene_matches_in_copy_mode() {
    for seed in [1, 0x5eed] {
        stress(true, seed, false);
    }
}

#[test]
#[ignore = "needs an X server"]
fn randomized_scene_matches_in_flip_mode() {
    stress(false, 7, false);
}

#[test]
#[ignore = "needs an X server"]
fn failed_flip_probe_is_not_repeated_on_every_frame() {
    let (conn, mut comp) = fixture();
    pump(&conn, &mut comp);
    // Xvfb cannot flip, so the probe completes as a copy.
    comp.copy_frames = COPY_FLIP_PROBE_INTERVAL;
    comp.damage_everything();
    pump(&conn, &mut comp);
    comp.shutdown(&conn);
}

/// Render without waiting for the compositor to settle.
fn spin(conn: &RustConnection, comp: &mut Compositor, time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        while let Some(event) = conn.poll_for_event().unwrap() {
            comp.observe(conn, &event);
        }
        comp.present_if_dirty(conn);
        conn.flush().unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
}

const BACKGROUND: u32 = 0x80_00_00;
const CONTENT: u32 = 0x00_80_00;

fn pixel(conn: &RustConnection, root: Window, x: i16, y: i16) -> u32 {
    let image = conn
        .get_image(ImageFormat::Z_PIXMAP, root, x, y, 1, 1, !0)
        .unwrap()
        .reply()
        .unwrap();
    u32::from_le_bytes([image.data[0], image.data[1], image.data[2], 0])
}

/// Drive the compositor until the screen shows `want`, and return what it shows.
/// A fixed sleep here fails whenever the machine is busy.
fn wait_for_pixel(
    conn: &RustConnection,
    comp: &mut Compositor,
    (x, y): (i16, i16),
    want: u32,
) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        spin(conn, comp, Duration::from_millis(5));
        let shown = pixel(conn, comp.root, x, y);
        if shown == want || Instant::now() >= deadline {
            return shown;
        }
    }
}

fn draw(client: &RustConnection, window: Window, gc: u32, w: u16, h: u16) {
    let area = x11rb::protocol::xproto::Rectangle {
        x: 0,
        y: 0,
        width: w,
        height: h,
    };
    client.poly_fill_rectangle(window, gc, &[area]).unwrap();
    client.get_input_focus().unwrap().reply().unwrap();
}

/// A painted 200x200 window, then resized the way the WM does it, with the
/// client not having redrawn yet.
fn resized_before_redraw(
    copy_mode: bool,
) -> (RustConnection, Compositor, RustConnection, u32, u32) {
    let (conn, mut comp) = fixture();
    let (client, _) = x11rb::connect(None).unwrap();
    let root = comp.root;
    watch_root(&conn, root);
    comp.copy_mode = copy_mode;
    let window = client.generate_id().unwrap();
    client
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            200,
            200,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().background_pixel(BACKGROUND),
        )
        .unwrap();
    client.map_window(window).unwrap();
    let gc = client.generate_id().unwrap();
    client
        .create_gc(
            gc,
            window,
            &x11rb::protocol::xproto::CreateGCAux::new().foreground(CONTENT),
        )
        .unwrap();
    client.get_input_focus().unwrap().reply().unwrap();
    comp.sync_needed = true;
    comp.damage_everything();
    pump(&conn, &mut comp);
    draw(&client, window, gc, 200, 200);
    pump(&conn, &mut comp);
    assert_eq!(pixel(&conn, root, 50, 50), CONTENT);

    let aux = x11rb::protocol::xproto::ConfigureWindowAux::new()
        .width(300)
        .height(300);
    conn.configure_window(window, &aux).unwrap();
    comp.resize_window(&conn, window, 300, 300, 0);
    spin(&conn, &mut comp, Duration::from_millis(40));
    (conn, comp, client, window, gc)
}

#[test]
#[ignore = "needs an X server"]
fn resize_keeps_old_contents_until_the_client_redraws() {
    for copy_mode in [true, false] {
        let (conn, mut comp, client, window, gc) = resized_before_redraw(copy_mode);
        let root = comp.root;
        assert_eq!(
            pixel(&conn, root, 50, 50),
            CONTENT,
            "blank window shown before the client redrew"
        );
        draw(&client, window, gc, 300, 300);
        let shown = wait_for_pixel(&conn, &mut comp, (250, 250), CONTENT);
        assert_eq!(shown, CONTENT, "new size not shown");
        comp.shutdown(&conn);
        client.destroy_window(window).unwrap();
    }
}

#[test]
#[ignore = "needs an X server"]
fn a_client_that_never_redraws_is_not_held_forever() {
    let (conn, mut comp, client, window, _) = resized_before_redraw(true);
    pump(&conn, &mut comp);
    spin(&conn, &mut comp, RESIZE_HOLD * 2);
    assert_eq!(pixel(&conn, comp.root, 250, 250), BACKGROUND);
    comp.shutdown(&conn);
    client.destroy_window(window).unwrap();
}

/// Nested child windows (browser tabs, file-manager side panes) must not
/// leave ghosts when they are mapped, unmapped or resized inside an
/// unchanged — or resized — top-level, and destroying the top-level with a
/// frame pending must not wedge the compositor.
#[test]
#[ignore = "needs an X server"]
fn nested_child_changes_do_not_leave_ghosts() {
    const CHILD: u32 = 0x00_00_80;
    for copy_mode in [true, false] {
        let (conn, mut comp) = fixture();
        let (client, _) = x11rb::connect(None).unwrap();
        let root = comp.root;
        watch_root(&conn, root);
        comp.copy_mode = copy_mode;

        // Top-level at (100,100) 400x300, child pane at rel (50,50) 200x150.
        let top = client.generate_id().unwrap();
        client
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                top,
                root,
                100,
                100,
                400,
                300,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(BACKGROUND),
            )
            .unwrap();
        let child = client.generate_id().unwrap();
        client
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                child,
                top,
                50,
                50,
                200,
                150,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(CHILD),
            )
            .unwrap();
        let gc = |fg: u32| {
            let gc = client.generate_id().unwrap();
            client
                .create_gc(
                    gc,
                    top,
                    &x11rb::protocol::xproto::CreateGCAux::new().foreground(fg),
                )
                .unwrap();
            gc
        };
        let (content_gc, child_gc) = (gc(CONTENT), gc(CHILD));
        client.map_window(top).unwrap();
        client.map_window(child).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
        comp.sync_needed = true;
        comp.damage_everything();
        draw(&client, top, content_gc, 400, 300);
        draw(&client, child, child_gc, 200, 150);
        pump(&conn, &mut comp);
        assert_eq!(pixel(&conn, root, 200, 200), CHILD, "child pane not shown");
        assert_eq!(pixel(&conn, root, 120, 120), CONTENT, "parent not shown");

        // Close the pane: unmap the child and repaint the exposed parent
        // area, as a toolkit does on Expose.
        client.unmap_window(child).unwrap();
        client
            .poly_fill_rectangle(
                top,
                content_gc,
                &[x11rb::protocol::xproto::Rectangle {
                    x: 50,
                    y: 50,
                    width: 200,
                    height: 150,
                }],
            )
            .unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
        pump(&conn, &mut comp);
        assert_eq!(
            pixel(&conn, root, 200, 200),
            CONTENT,
            "ghost of the closed pane remained"
        );

        // Reopen the pane and shrink it; the vacated strip is repainted by
        // the client and must not keep child pixels.
        client.map_window(child).unwrap();
        draw(&client, child, child_gc, 200, 150);
        pump(&conn, &mut comp);
        assert_eq!(
            pixel(&conn, root, 200, 200),
            CHILD,
            "reopened pane not shown"
        );
        let aux = x11rb::protocol::xproto::ConfigureWindowAux::new()
            .width(100)
            .height(75);
        client.configure_window(child, &aux).unwrap();
        client
            .poly_fill_rectangle(
                top,
                content_gc,
                &[x11rb::protocol::xproto::Rectangle {
                    x: 150,
                    y: 50,
                    width: 100,
                    height: 150,
                }],
            )
            .unwrap();
        draw(&client, child, child_gc, 100, 75);
        pump(&conn, &mut comp);
        assert_eq!(pixel(&conn, root, 200, 187), CHILD, "shrunk pane not shown");
        assert_eq!(
            pixel(&conn, root, 300, 200),
            CONTENT,
            "ghost pixels in the strip the pane vacated"
        );

        // Resize the top-level (tab bar grows the window), let the client
        // redraw everything, and check old and new extents.
        let aux = x11rb::protocol::xproto::ConfigureWindowAux::new()
            .width(500)
            .height(350);
        conn.configure_window(top, &aux).unwrap();
        comp.resize_window(&conn, top, 500, 350, 0);
        spin(&conn, &mut comp, Duration::from_millis(40));
        draw(&client, top, content_gc, 500, 350);
        draw(&client, child, child_gc, 100, 75);
        pump(&conn, &mut comp);
        assert_eq!(
            pixel(&conn, root, 200, 187),
            CHILD,
            "pane lost after top resize"
        );
        assert_eq!(
            pixel(&conn, root, 550, 400),
            CONTENT,
            "new top-level extent not shown after resize"
        );

        // Destroy the top-level (and its child) while a frame is pending.
        comp.damage_window(top);
        client.destroy_window(top).unwrap();
        // Flush the destroy to the server before pumping our own connection.
        client.get_input_focus().unwrap().reply().unwrap();
        pump(&conn, &mut comp);
        let gone = pixel(&conn, root, 200, 187);
        assert!(
            gone != CHILD && gone != CONTENT,
            "destroyed window left pixels behind ({gone:#x}) copy_mode={copy_mode} \
             dirty={} pending={:?} serial={} children={} tracked={} settling={}",
            comp.dirty,
            comp.pending_serial,
            comp.serial,
            comp.children.len(),
            comp.windows.len(),
            comp.settling.len(),
        );
        comp.shutdown(&conn);
    }
}

#[test]
#[ignore = "needs an X server"]
fn opaque_fullscreen_window_suspends_compositing() {
    let (conn, mut comp) = fixture();
    let (client, _) = x11rb::connect(None).unwrap();
    let root = comp.root;
    watch_root(&conn, root);
    let (width, height) = (comp.width, comp.height);
    let make = |w: u16, h: u16| {
        let id = client.generate_id().unwrap();
        client
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                id,
                root,
                0,
                0,
                w,
                h,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(BACKGROUND),
            )
            .unwrap();
        client.map_window(id).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
        id
    };
    for cycle in 0..3 {
        let full = make(width, height);
        spin(&conn, &mut comp, Duration::from_millis(400));
        assert!(!comp.is_compositing(), "cycle {cycle}: still composing");

        let gc = client.generate_id().unwrap();
        let aux = x11rb::protocol::xproto::CreateGCAux::new().foreground(CONTENT);
        client.create_gc(gc, full, &aux).unwrap();
        let serial = comp.serial;
        draw(&client, full, gc, width, height);
        spin(&conn, &mut comp, Duration::from_millis(50));
        assert_eq!(pixel(&conn, root, 50, 50), CONTENT, "not drawn directly");
        assert_eq!(comp.serial, serial, "frames composed while unredirected");

        // Anything on top brings the compositor straight back.
        let popup = make(100, 100);
        spin(&conn, &mut comp, Duration::from_millis(150));
        assert!(comp.is_compositing(), "cycle {cycle}: did not resume");
        assert_eq!(pixel(&conn, root, 50, 50), BACKGROUND, "popup not shown");
        assert_eq!(pixel(&conn, root, 200, 200), CONTENT, "stale after resume");

        client.destroy_window(popup).unwrap();
        client.destroy_window(full).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
        spin(&conn, &mut comp, Duration::from_millis(100));
    }
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn shadows_and_opacity_repaint_cleanly() {
    for copy_mode in [true, false] {
        stress(copy_mode, 0xfade, true);
    }
}

#[test]
#[ignore = "needs an X server"]
fn effects_change_the_pixels_they_should() {
    use x11rb::wrapper::ConnectionExt as _;
    let (conn, mut comp) = fixture();
    comp.set_effects(true, true);
    let (client, _) = x11rb::connect(None).unwrap();
    let root = comp.root;
    watch_root(&conn, root);
    let make = |x: i16, color: u32| {
        let id = client.generate_id().unwrap();
        client
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                id,
                root,
                x,
                100,
                100,
                100,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(color),
            )
            .unwrap();
        client.map_window(id).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
        id
    };
    let below = make(100, 0x00_ff_00);
    pump(&conn, &mut comp);
    // Shadow: the wallpaper is black here, so compare against a white window.
    let white = make(300, 0xff_ff_ff);
    let above = make(402, 0x00_00_ff);
    // Sample every few milliseconds for a partly faded frame. A stalled machine
    // can sleep through the whole fade, so map the window again and retry.
    let mut seen_fading = false;
    for _ in 0..5 {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            spin(&conn, &mut comp, Duration::from_millis(2));
            let shown = pixel(&conn, root, 450, 150);
            seen_fading |= shown > 0 && shown < 0xff;
            if shown == 0xff || Instant::now() >= deadline {
                break;
            }
        }
        if seen_fading {
            break;
        }
        client.unmap_window(above).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
        pump(&conn, &mut comp);
        client.map_window(above).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
    }
    assert!(seen_fading, "never faded in");
    let shown = wait_for_pixel(&conn, &mut comp, (450, 150), 0x00_00_ff);
    assert_eq!(shown, 0x00_00_ff, "fade never finished");
    let shaded = pixel(&conn, root, 398, 150) & 0xff;
    assert!(shaded < 0xff, "no shadow cast on the neighbour");
    assert_eq!(pixel(&conn, root, 320, 150), 0xff_ff_ff);

    let atom = client
        .intern_atom(false, b"_NET_WM_WINDOW_OPACITY")
        .unwrap()
        .reply()
        .unwrap()
        .atom;
    client
        .change_property32(
            x11rb::protocol::xproto::PropMode::REPLACE,
            below,
            atom,
            x11rb::protocol::xproto::AtomEnum::CARDINAL,
            &[u32::MAX / 2],
        )
        .unwrap();
    client.get_input_focus().unwrap().reply().unwrap();
    spin(&conn, &mut comp, Duration::from_millis(100));
    let green = (pixel(&conn, root, 150, 150) >> 8) & 0xff;
    assert!((0x70..0x90).contains(&green), "not half opaque: {green:#x}");

    for id in [below, white, above] {
        client.destroy_window(id).unwrap();
    }
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn flip_mode_repaints_only_what_changed() {
    let (conn, mut comp) = fixture();
    comp.copy_mode = false;
    comp.policy = PresentPolicy::Flip;
    // Two full frames bring both buffers up to date.
    for _ in 0..2 {
        comp.damage_everything();
        pump(&conn, &mut comp);
    }
    // Mark a far corner of both buffers: a partial repaint leaves it alone.
    for buffer in &comp.buffers {
        let gc = conn.generate_id().unwrap();
        let aux = x11rb::protocol::xproto::CreateGCAux::new().foreground(CONTENT);
        conn.create_gc(gc, buffer.pixmap, &aux).unwrap();
        draw(&conn, buffer.pixmap, gc, 10, 10);
    }
    comp.add_damage(Area::new(300, 300, 20, 20));
    pump(&conn, &mut comp);
    for buffer in &comp.buffers {
        assert_eq!(
            pixel(&conn, buffer.pixmap, 5, 5),
            CONTENT,
            "full-screen repaint for a small change"
        );
    }
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn resizing_window_does_not_blink() {
    const BORDER: u32 = 0x0000ff;
    let (conn, mut comp) = fixture();
    let (client, _) = x11rb::connect(None).unwrap();
    let root = comp.root;
    watch_root(&conn, root);
    let window = client.generate_id().unwrap();
    // No background, like most toolkit windows.
    client
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            200,
            200,
            4,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().border_pixel(BORDER),
        )
        .unwrap();
    client.map_window(window).unwrap();
    client.get_input_focus().unwrap().reply().unwrap();
    let paint = |color: u32, size: u16| {
        let gc = client.generate_id().unwrap();
        let aux = x11rb::protocol::xproto::CreateGCAux::new().foreground(color);
        client.create_gc(gc, window, &aux).unwrap();
        draw(&client, window, gc, size, size);
        client.free_gc(gc).unwrap();
    };
    comp.sync_needed = true;
    comp.damage_everything();
    pump(&conn, &mut comp);
    paint(CONTENT, 200);
    pump(&conn, &mut comp);

    let aux = x11rb::protocol::xproto::ConfigureWindowAux::new()
        .width(300)
        .height(300);
    conn.configure_window(window, &aux).unwrap();
    let resized = Instant::now();
    comp.resize_window(&conn, window, 300, 300, 4);

    // A slow client: the old image stays whole, border included.
    spin(&conn, &mut comp, RESIZE_HOLD / 2);
    let border = pixel(&conn, root, 206, 50);
    let content = pixel(&conn, root, 50, 50);
    if resized.elapsed() < RESIZE_HOLD {
        assert_eq!(border, BORDER, "border vanished");
        assert_eq!(content, CONTENT);
    }

    // It clears first and draws the content a moment later.
    let cleared = Instant::now();
    paint(BACKGROUND, 300);
    spin(&conn, &mut comp, REDRAW_QUIET / 4);
    let shown = pixel(&conn, root, 50, 50);
    if cleared.elapsed() < REDRAW_QUIET {
        assert_eq!(shown, CONTENT, "half-drawn frame shown");
    }
    paint(CONTENT, 300);
    let shown = wait_for_pixel(&conn, &mut comp, (250, 250), CONTENT);
    assert_eq!(shown, CONTENT, "new size not shown");
    assert_eq!(pixel(&conn, root, 306, 50), BORDER, "new border missing");
    comp.shutdown(&conn);
    client.destroy_window(window).unwrap();
}

#[test]
#[ignore = "needs an X server"]
fn damage_tracking_keeps_precise_regions_and_bounds_overflow() {
    let (conn, mut comp) = fixture();
    let first = Area::new(10, 20, 30, 40);
    let second = Area::new(200, 100, 10, 10);
    comp.add_damage(first);
    comp.add_damage(second);
    // A rectangle already covered by queued damage adds no entry.
    comp.add_damage(Area::new(15, 25, 2, 2));
    assert_eq!(comp.damage_rects, vec![first, second]);
    assert!(comp.dirty);
    let FrameDamage::Region(rects) = comp.take_damage() else {
        panic!("expected exact damage regions");
    };
    let got: Vec<_> = rects
        .iter()
        .map(|r| (r.x, r.y, r.width, r.height))
        .collect();
    let want: Vec<_> = [first.rectangle(), second.rectangle()]
        .iter()
        .map(|r| (r.x, r.y, r.width, r.height))
        .collect();
    assert_eq!(got, want);
    assert!(comp.damage_area.is_none());
    assert!(comp.damage_rects.is_empty());

    // Zero-area notifications cannot change any pixel.
    comp.dirty = false;
    comp.add_damage(Area::new(10, 10, 0, 15));
    assert!(!comp.dirty, "zero-area damage scheduled a frame");
    assert!(comp.damage_area.is_none());

    // Out-of-screen edges are clipped, keeping the visible parts.
    comp.add_damage(Area::new(-10, -5, 30, 20));
    comp.add_damage(Area::new(780, 580, 40, 40));
    let FrameDamage::Region(rects) = comp.take_damage() else {
        panic!("expected clipped damage regions");
    };
    assert_eq!(
        rects
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect::<Vec<_>>(),
        vec![(0, 0, 20, 15), (780, 580, 20, 20)]
    );

    comp.add_damage(Area::new(900, 0, 10, 10));
    assert!(matches!(comp.take_damage(), FrameDamage::OffScreen));

    // Too many fragments collapse to one bounding box rather than growing
    // an unbounded rectangle list.
    comp.damage_area = None;
    comp.damage_rects.clear();
    comp.damage_overflow = false;
    for i in 0..=MAX_DAMAGE_RECTS as i32 {
        comp.add_damage(Area::new(i * 2, 0, 1, 1));
    }
    assert!(comp.damage_overflow);
    assert!(comp.damage_rects.is_empty());
    let FrameDamage::Region(rects) = comp.take_damage() else {
        panic!("expected bounded overflow damage");
    };
    assert_eq!(
        rects
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect::<Vec<_>>(),
        vec![(0, 0, MAX_DAMAGE_RECTS as u16 * 2 + 1, 1)]
    );
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn present_complete_does_not_release_a_buffer_until_idle() {
    let (conn, mut comp) = fixture();
    comp.copy_mode = false;
    comp.policy = PresentPolicy::Flip;
    comp.damage_everything();
    comp.present_if_dirty(&conn);
    let serial = comp.pending_serial.expect("frame was not submitted");
    let used = (0..2)
        .find(|&index| comp.buffers[index].serial == serial)
        .expect("submitted buffer");
    let other = 1 - used;
    let pixmap = comp.buffers[used].pixmap;
    assert!(comp.buffers[used].in_use);

    comp.observe(
        &conn,
        &Event::PresentCompleteNotify(present_proto::CompleteNotifyEvent {
            serial,
            kind: present_proto::CompleteKind::PIXMAP,
            mode: present_proto::CompleteMode::FLIP,
            ..Default::default()
        }),
    );
    assert!(comp.pending_serial.is_none(), "completion was not observed");
    assert!(
        comp.buffers[used].in_use,
        "CompleteNotify released a buffer Present may still read"
    );

    // With both buffers marked busy, no new frame may reuse either pixmap.
    comp.buffers[other].in_use = true;
    comp.add_damage(Area::new(30, 30, 20, 20));
    let before = comp.serial;
    comp.present_if_dirty(&conn);
    assert_eq!(comp.serial, before, "a busy buffer was reused");
    assert!(comp.pending_serial.is_none());

    comp.observe(
        &conn,
        &Event::PresentIdleNotify(present_proto::IdleNotifyEvent {
            pixmap,
            serial,
            ..Default::default()
        }),
    );
    assert!(!comp.buffers[used].in_use, "IdleNotify did not free buffer");
    comp.present_if_dirty(&conn);
    assert!(comp.pending_serial.is_some(), "free buffer not presented");
    assert!(comp.serial > before);
    assert!(comp.buffers[used].in_use);
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn copy_mode_waits_for_idle_before_reusing_persistent_buffer() {
    let (conn, mut comp) = fixture();
    comp.policy = PresentPolicy::DamageCopy;
    comp.add_damage(Area::new(20, 20, 80, 60));
    comp.present_if_dirty(&conn);
    let index = comp.copy_buffer.expect("copy buffer selected");
    let serial = comp.pending_serial.expect("copy frame not submitted");
    let pixmap = comp.buffers[index].pixmap;
    assert!(comp.buffers[index].in_use);

    comp.observe(
        &conn,
        &Event::PresentCompleteNotify(present_proto::CompleteNotifyEvent {
            serial,
            kind: present_proto::CompleteKind::PIXMAP,
            mode: present_proto::CompleteMode::COPY,
            ..Default::default()
        }),
    );
    assert!(comp.pending_serial.is_none());
    assert!(
        comp.buffers[index].in_use,
        "copy buffer released before IdleNotify"
    );

    comp.add_damage(Area::new(60, 60, 30, 30));
    let before = comp.serial;
    comp.present_if_dirty(&conn);
    assert_eq!(comp.serial, before, "busy copy buffer was reused");
    assert!(comp.pending_serial.is_none());

    comp.observe(
        &conn,
        &Event::PresentIdleNotify(present_proto::IdleNotifyEvent {
            pixmap,
            serial,
            ..Default::default()
        }),
    );
    assert!(!comp.buffers[index].in_use);
    comp.present_if_dirty(&conn);
    assert!(comp.pending_serial.is_some());
    assert!(comp.serial > before);
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn repeated_resizes_leave_no_stale_pixels() {
    use x11rb::protocol::xproto::{ConfigureWindowAux, CreateGCAux};
    const WINDOW: u32 = 0x00_80_40;
    for copy_mode in [true, false] {
        let (conn, mut comp) = fixture();
        let (client, _) = x11rb::connect(None).unwrap();
        let root = comp.root;
        watch_root(&conn, root);
        comp.copy_mode = copy_mode;
        comp.policy = if copy_mode {
            PresentPolicy::DamageCopy
        } else {
            PresentPolicy::Flip
        };
        let window = client.generate_id().unwrap();
        client
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                40,
                50,
                180,
                140,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(WINDOW),
            )
            .unwrap();
        client.map_window(window).unwrap();
        let gc = client.generate_id().unwrap();
        client
            .create_gc(gc, window, &CreateGCAux::new().foreground(WINDOW))
            .unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
        let windows = vec![TestWindow {
            id: window,
            color: WINDOW,
            mapped: true,
        }];
        comp.sync_needed = true;
        comp.damage_everything();
        pump(&conn, &mut comp);
        check_screen(&conn, root, &windows, "initial");

        // Grow, shrink and move across the screen. Repaint after each size as
        // a toolkit would once it receives ConfigureNotify.
        let steps: [(i32, i32, u32, u32); 5] = [
            (60, 70, 320, 220),
            (200, 30, 100, 260),
            (20, 150, 380, 300),
            (300, 200, 90, 80),
            (120, 90, 250, 180),
        ];
        for (step, &(x, y, w, h)) in steps.iter().enumerate() {
            let aux = ConfigureWindowAux::new().x(x).y(y).width(w).height(h);
            client.configure_window(window, &aux).unwrap();
            let (w16, h16) = (u16::try_from(w).unwrap(), u16::try_from(h).unwrap());
            comp.resize_window(&conn, window, w16, h16, 0);
            draw(&client, window, gc, w16, h16);
            pump(&conn, &mut comp);
            check_screen(&conn, root, &windows, &format!("resize step {step}"));
        }

        // A burst of intermediate sizes with only the final redraw: no old
        // extent may survive after the client settles.
        let burst: [(i32, i32, u32, u32); 4] = [
            (10, 10, 300, 250),
            (250, 180, 180, 120),
            (40, 260, 360, 280),
            (180, 80, 130, 210),
        ];
        for &(x, y, w, h) in &burst {
            let aux = ConfigureWindowAux::new().x(x).y(y).width(w).height(h);
            client.configure_window(window, &aux).unwrap();
            let (w16, h16) = (u16::try_from(w).unwrap(), u16::try_from(h).unwrap());
            comp.resize_window(&conn, window, w16, h16, 0);
        }
        draw(&client, window, gc, 130, 210);
        pump(&conn, &mut comp);
        check_screen(&conn, root, &windows, "resize burst");

        comp.shutdown(&conn);
        client.destroy_window(window).unwrap();
    }
}

#[test]
#[ignore = "needs an X server"]
fn window_destroyed_while_present_is_pending_does_not_wedge_compositor() {
    const WINDOW: u32 = 0x00_80_40;
    const SURVIVOR: u32 = 0x40_00_80;
    for copy_mode in [true, false] {
        let (conn, mut comp) = fixture();
        let (client, _) = x11rb::connect(None).unwrap();
        let root = comp.root;
        watch_root(&conn, root);
        comp.copy_mode = copy_mode;
        comp.policy = if copy_mode {
            PresentPolicy::DamageCopy
        } else {
            PresentPolicy::Flip
        };
        let baseline = pixel(&conn, root, 150, 150);
        let window = client.generate_id().unwrap();
        client
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                window,
                root,
                80,
                80,
                200,
                120,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(WINDOW),
            )
            .unwrap();
        client.map_window(window).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
        comp.sync_needed = true;
        comp.damage_everything();
        pump(&conn, &mut comp);
        assert_eq!(pixel(&conn, root, 150, 150), WINDOW);

        // Submit a frame, then destroy its window before the server's
        // Complete/Idle notifications for it are processed.
        comp.damage_everything();
        comp.present_if_dirty(&conn);
        assert!(
            comp.pending_serial.is_some(),
            "test did not leave a frame pending (copy_mode={copy_mode})"
        );
        client.destroy_window(window).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
        pump(&conn, &mut comp);
        assert_eq!(
            pixel(&conn, root, 150, 150),
            baseline,
            "destroyed window left pixels behind (copy_mode={copy_mode})"
        );
        assert!(comp.is_active(), "compositor died after destroy");

        // The pipeline must still present later frames normally.
        let survivor = client.generate_id().unwrap();
        client
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                survivor,
                root,
                100,
                100,
                120,
                90,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().background_pixel(SURVIVOR),
            )
            .unwrap();
        client.map_window(survivor).unwrap();
        client.get_input_focus().unwrap().reply().unwrap();
        comp.damage_everything();
        pump(&conn, &mut comp);
        assert_eq!(pixel(&conn, root, 150, 150), SURVIVOR);
        comp.shutdown(&conn);
        client.destroy_window(survivor).unwrap();
    }
}

/// Feed queued events to the compositor until `done` holds or two seconds pass.
fn observe_until(
    conn: &RustConnection,
    comp: &mut Compositor,
    done: impl Fn(&Compositor) -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        while let Some(event) = conn.poll_for_event().unwrap() {
            comp.observe(conn, &event);
        }
        if done(comp) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

/// A rebuilt compositor must get a frame all the way to completion.
fn assert_presents(conn: &RustConnection) {
    let screen = 0;
    let root = conn.setup().roots[screen].root;
    let mut comp = Compositor::new(conn, root, screen).expect("rebuild");
    assert!(observe_until(conn, &mut comp, |c| c.msc_ready));
    let before = comp.serial;
    comp.damage_everything();
    comp.present_if_dirty(conn);
    assert_ne!(comp.serial, before, "no frame submitted");
    assert!(observe_until(conn, &mut comp, |c| c
        .pending_serial
        .is_none()));
    assert!(!comp.needs_restart());
    comp.shutdown(conn);
}

#[test]
#[ignore = "needs an X server"]
fn rejected_present_is_reported_without_a_round_trip_then_rebuilds() {
    let (conn, mut comp) = fixture();
    assert!(observe_until(&conn, &mut comp, |c| c.msc_ready));
    // Present into a window that does not exist.
    comp.overlay = conn.generate_id().unwrap();
    comp.damage_everything();
    comp.present_if_dirty(&conn);
    assert!(!comp.needs_restart(), "the error cannot be known yet");
    assert!(
        observe_until(&conn, &mut comp, Compositor::needs_restart),
        "the asynchronous error was lost"
    );
    assert!(comp.pending_serial.is_none());
    assert_presents(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn repeated_buffer_starvation_fails_then_rebuilds() {
    let (conn, mut comp) = fixture();
    assert!(observe_until(&conn, &mut comp, |c| c.msc_ready));
    for _ in 0..=usize::from(MAX_BUFFER_REBUILDS) + 1 {
        if comp.needs_restart() {
            break;
        }
        comp.pending_serial = None;
        for buffer in &mut comp.buffers {
            buffer.in_use = true;
        }
        comp.damage_everything();
        comp.present_if_dirty(&conn);
        comp.starved_since = comp.starved_since.map(|at| at - PENDING_FRAME_TIMEOUT * 2);
        comp.present_if_dirty(&conn);
    }
    assert!(comp.needs_restart(), "starvation never escalated");
    assert_presents(&conn);
}

/// A child window of `side` x `side` in `window`, filled with `CONTENT`.
fn filled_child(client: &RustConnection, window: Window, gc: u32, side: u16) -> Window {
    let child = client.generate_id().unwrap();
    client
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            child,
            window,
            0,
            0,
            side,
            side,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new(),
        )
        .unwrap();
    client.map_window(child).unwrap();
    draw(client, child, gc, side, side);
    child
}

/// Veytune (and anything else with an embedded video) keeps drawing in a child
/// window while its own surface is still blank after a resize.
#[test]
#[ignore = "needs an X server"]
fn video_in_a_child_window_does_not_end_the_resize_hold() {
    for copy_mode in [true, false] {
        let (conn, mut comp, client, window, gc) = resized_before_redraw(copy_mode);
        let root = comp.root;
        let video = filled_child(&client, window, gc, 100);
        for _ in 0..5 {
            draw(&client, video, gc, 100, 100);
            spin(&conn, &mut comp, Duration::from_millis(16));
        }
        assert!(comp.resize_pending(), "a video frame ended the hold");
        assert_eq!(pixel(&conn, root, 150, 150), CONTENT, "blank window shown");
        draw(&client, window, gc, 300, 300);
        spin(&conn, &mut comp, Duration::from_millis(60));
        assert!(
            !comp.resize_pending(),
            "the window's own redraw was ignored"
        );
        assert_eq!(pixel(&conn, root, 250, 250), CONTENT);
        comp.shutdown(&conn);
        client.destroy_window(window).unwrap();
    }
}

/// Toolkits and terminals that draw everything into one full-size child must
/// still be shown as soon as they redraw.
#[test]
#[ignore = "needs an X server"]
fn drawing_in_a_full_size_child_ends_the_resize_hold() {
    let (conn, mut comp, client, window, gc) = resized_before_redraw(true);
    filled_child(&client, window, gc, 300);
    spin(&conn, &mut comp, Duration::from_millis(60));
    assert!(!comp.resize_pending());
    comp.shutdown(&conn);
    client.destroy_window(window).unwrap();
}

fn complete(serial: u32) -> Event {
    Event::PresentCompleteNotify(present_proto::CompleteNotifyEvent {
        serial,
        kind: present_proto::CompleteKind::PIXMAP,
        mode: present_proto::CompleteMode::COPY,
        ..Default::default()
    })
}

fn idle(pixmap: u32, serial: u32) -> Event {
    Event::PresentIdleNotify(present_proto::IdleNotifyEvent {
        pixmap,
        serial,
        ..Default::default()
    })
}

/// Submit one copy-mode frame. The notifications are then scripted by the
/// test: the real ones stay unread on the connection.
fn submit(conn: &RustConnection, comp: &mut Compositor) -> (usize, u32, u32) {
    let before = comp.serial;
    comp.add_damage(Area::new(20, 20, 80, 60));
    comp.present_if_dirty(conn);
    assert_ne!(comp.serial, before, "no frame submitted");
    let index = comp.copy_buffer.expect("copy buffer");
    (index, comp.buffers[index].pixmap, comp.serial)
}

#[test]
#[ignore = "needs an X server"]
fn idle_before_complete_frees_the_buffer_but_keeps_the_frame_pending() {
    let (conn, mut comp) = fixture();
    comp.policy = PresentPolicy::DamageCopy;
    let (index, pixmap, serial) = submit(&conn, &mut comp);

    comp.observe(&conn, &idle(pixmap, serial));
    assert!(!comp.buffers[index].in_use);
    assert_eq!(comp.pending_serial, Some(serial));
    // A second frame still waits for the first one to complete.
    comp.add_damage(Area::new(60, 60, 30, 30));
    comp.present_if_dirty(&conn);
    assert_eq!(comp.serial, serial);

    comp.observe(&conn, &complete(serial));
    assert!(comp.pending_serial.is_none());
    comp.present_if_dirty(&conn);
    assert_ne!(comp.serial, serial, "the held damage was lost");
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn stale_and_duplicate_completions_leave_the_pending_frame_alone() {
    let (conn, mut comp) = fixture();
    comp.policy = PresentPolicy::DamageCopy;
    let (_, pixmap, first) = submit(&conn, &mut comp);
    comp.observe(&conn, &complete(first));
    comp.observe(&conn, &idle(pixmap, first));
    let (index, _, second) = submit(&conn, &mut comp);

    comp.observe(&conn, &complete(first));
    comp.observe(&conn, &complete(second.wrapping_add(7)));
    assert_eq!(comp.pending_serial, Some(second));
    assert!(comp.buffers[index].in_use);

    comp.observe(&conn, &complete(second));
    comp.observe(&conn, &complete(second));
    assert!(comp.pending_serial.is_none());
    assert!(comp.buffers[index].in_use, "only IdleNotify frees a buffer");
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn only_the_matching_idle_notify_frees_a_reused_buffer() {
    let (conn, mut comp) = fixture();
    comp.policy = PresentPolicy::DamageCopy;
    let (_, pixmap, first) = submit(&conn, &mut comp);
    comp.observe(&conn, &complete(first));
    comp.observe(&conn, &idle(pixmap, first));
    let (index, reused, second) = submit(&conn, &mut comp);
    assert_eq!(reused, pixmap, "copy mode keeps one buffer");

    // A late duplicate for the earlier presentation, and one for a pixmap
    // from a compositor that no longer exists.
    comp.observe(&conn, &idle(pixmap, first));
    comp.observe(&conn, &idle(conn.generate_id().unwrap(), second));
    assert!(comp.buffers[index].in_use, "freed while the server owns it");

    comp.observe(&conn, &idle(pixmap, second));
    assert!(!comp.buffers[index].in_use);
    comp.shutdown(&conn);
}
