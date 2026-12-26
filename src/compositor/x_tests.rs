//! Frame-pipeline regression tests against a real X server. Ignored by
//! default; run with `xvfb-run -a cargo test -- --ignored --test-threads=1`.

use super::*;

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

fn stress(copy_mode: bool, seed: u64) {
    use x11rb::protocol::xproto::{ConfigureWindowAux, StackMode};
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
        check_screen(&conn, root, &windows, &format!("seed {seed} step {step}"));
    }
    comp.shutdown(&conn);
}

#[test]
#[ignore = "needs an X server"]
fn randomized_scene_matches_in_copy_mode() {
    for seed in [1, 0x5eed] {
        stress(true, seed);
    }
}

#[test]
#[ignore = "needs an X server"]
fn randomized_scene_matches_in_flip_mode() {
    stress(false, 7);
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
