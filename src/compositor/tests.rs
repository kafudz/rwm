#![allow(clippy::cast_possible_truncation)]
use super::*;
use crate::compositor::events::resolve_owner;
use crate::compositor::frame::descendant_event_mask;

#[test]
fn health_declares_failure_after_repeated_stalls_only() {
    let mut health = Health::default();
    assert!(!health.note_stall());
    assert!(!health.note_stall());
    health.note_frame_completed();
    assert!(!health.note_stall());
    assert!(!health.note_stall());
    assert!(health.note_stall());
}

#[test]
fn health_hole_frames_reset_after_a_clean_frame() {
    let mut health = Health::default();
    for _ in 0..MAX_HOLE_FRAMES - 1 {
        assert!(!health.note_hole_frame());
    }
    health.note_clean_frame();
    for _ in 0..MAX_HOLE_FRAMES - 1 {
        assert!(!health.note_hole_frame());
    }
    assert!(health.note_hole_frame());
}

#[test]
fn health_flags_runaway_buffer_allocation_but_not_a_slow_trickle() {
    let start = Instant::now();
    let mut fast = Health::default();
    let runaway = (0..=u32::from(MAX_BUFFER_REBUILDS))
        .map(|i| fast.note_buffer_rebuild(start + Duration::from_millis(u64::from(i))))
        .last();
    assert_eq!(runaway, Some(true));

    let mut slow = Health::default();
    for i in 0..20u64 {
        let at = start + BUFFER_REBUILD_WINDOW * (i as u32 + 1);
        assert!(!slow.note_buffer_rebuild(at));
    }
}

#[test]
fn resize_settle_schedule_is_short_and_bounded() {
    let total: Duration = RESIZE_SETTLE_STEPS.iter().sum();
    assert!(total <= Duration::from_millis(500));
    assert!(RESIZE_SETTLE_STEPS.iter().all(|step| !step.is_zero()));
}

#[test]
fn area_union_clamp_and_intersection() {
    let a = Area::new(10, 10, 20, 20);
    let b = Area::new(25, 5, 30, 10);
    let u = a.union(b);
    assert_eq!((u.x1, u.y1, u.x2, u.y2), (10, 5, 55, 30));
    assert!(a.intersects(b));
    assert!(!a.intersects(Area::new(30, 10, 5, 5)));
    assert_eq!(
        Area::new(-10, -10, 30, 30).clamp(100, 100),
        Some(Area::new(0, 0, 20, 20))
    );
    assert_eq!(Area::new(200, 0, 10, 10).clamp(100, 100), None);
    assert_eq!(Area::new(-50, 0, 10, 10).clamp(100, 100), None);
}

#[test]
fn area_contains_covers_contained_and_equal_areas_only() {
    let outer = Area::new(10, 10, 100, 80);
    assert!(outer.contains(Area::new(10, 10, 100, 80)));
    assert!(outer.contains(Area::new(20, 20, 10, 10)));
    assert!(outer.contains(Area::new(100, 80, 10, 10)));
    assert!(!outer.contains(Area::new(9, 10, 100, 80)));
    assert!(!outer.contains(Area::new(10, 10, 101, 80)));
    assert!(!Area::new(20, 20, 10, 10).contains(outer));
}

#[test]
fn resolve_owner_prefers_self_then_map_then_parent_hint() {
    let top: Window = 0x100;
    let other_top: Window = 0x200;
    let child: Window = 0x300;
    let grandchild: Window = 0x400;
    let unknown: Window = 0x500;
    let tops: HashSet<Window> = [top, other_top].into_iter().collect();
    let mut map: HashMap<Window, Window> = HashMap::new();
    map.insert(child, top);
    map.insert(grandchild, top);
    let is_top = |w: Window| tops.contains(&w);

    // A tracked top-level owns itself.
    assert_eq!(resolve_owner(top, 0, is_top, &map), Some(top));
    // A known descendant resolves through the map.
    assert_eq!(resolve_owner(child, 0, is_top, &map), Some(top));
    // An undiscovered descendant resolves through its parent hint.
    assert_eq!(resolve_owner(unknown, grandchild, is_top, &map), Some(top));
    assert_eq!(
        resolve_owner(unknown, other_top, is_top, &map),
        Some(other_top)
    );
    // Root is not a tracked top-level: a new root child stays unknown so
    // the caller syncs the tree and repaints fully (discovery path).
    assert_eq!(resolve_owner(unknown, 0x3a0, is_top, &map), None);
    assert_eq!(resolve_owner(unknown, 0, is_top, &map), None);
}

#[test]
fn area_rectangle_conversion() {
    let area = Area::new(4, 6, 100, 50);
    let rect = area.rectangle();
    assert_eq!((rect.x, rect.y, rect.width, rect.height), (4, 6, 100, 50));
}

#[test]
fn named_pixmap_dimensions_reconcile_interior_and_border() {
    assert_eq!(interior_size_from_pixmap(642, 482, 1), (640, 480));
    assert_eq!(interior_size_from_pixmap(640, 480, 0), (640, 480));
    assert_eq!(interior_size_from_pixmap(1, 1, 2), (1, 1));
}

#[test]
fn named_pixmap_render_size_uses_server_dimensions() {
    // A resize may update the Composite pixmap before cached WM geometry.
    // The render source must use the named pixmap's actual size.
    let server_size = (803_u16, 603_u16);
    let cached_window_size = (800_u16, 600_u16);
    let border_width = 1_u16;
    assert_ne!(
        server_size,
        (
            cached_window_size.0 + border_width * 2,
            cached_window_size.1 + border_width * 2
        )
    );
    assert_eq!(
        interior_size_from_pixmap(server_size.0, server_size.1, border_width),
        (801, 601)
    );
}

#[test]
fn crtc_layout_detection() {
    let one = [(0, 0, 1920, 1080)];
    let mirrored = [(0, 0, 1920, 1080), (0, 0, 1920, 1080)];
    let extended = [(0, 0, 1920, 1080), (1920, 0, 1920, 1080)];
    assert_eq!(distinct_crtc_boxes(&one), 1);
    assert_eq!(distinct_crtc_boxes(&mirrored), 1);
    assert_eq!(distinct_crtc_boxes(&extended), 2);
    assert_eq!(distinct_crtc_boxes(&[]), 0);
}

#[test]
fn flip_probe_fires_periodically_only_in_auto_copy_mode() {
    assert!(!flip_probe_due(true, true, false, 0));
    assert!(!flip_probe_due(true, true, false, 1));
    assert!(!flip_probe_due(
        true,
        true,
        false,
        COPY_FLIP_PROBE_INTERVAL - 1
    ));
    assert!(flip_probe_due(true, true, false, COPY_FLIP_PROBE_INTERVAL));
    assert!(flip_probe_due(
        true,
        true,
        false,
        COPY_FLIP_PROBE_INTERVAL * 2
    ));
    // Explicit flip/copy policies and forced copy never probe.
    assert!(!flip_probe_due(
        true,
        false,
        false,
        COPY_FLIP_PROBE_INTERVAL
    ));
    assert!(!flip_probe_due(true, true, true, COPY_FLIP_PROBE_INTERVAL));
    // Not in copy mode there is nothing to recover from.
    assert!(!flip_probe_due(
        false,
        true,
        false,
        COPY_FLIP_PROBE_INTERVAL
    ));
}

#[test]
fn present_copy_option_matches_the_protocol_bit() {
    // PresentOptionCopy is 2; Async is 1. Requesting the wrong bit would
    // silently ask for an asynchronous (tearing) presentation.
    assert_eq!(PRESENT_OPTION_COPY, 2);
}

#[test]
fn descendant_watch_subscribes_to_self_and_child_structure_events() {
    let original = EventMask::PROPERTY_CHANGE | EventMask::FOCUS_CHANGE;
    let subscribed = descendant_event_mask(original);
    assert_eq!(
        subscribed,
        original | EventMask::STRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_NOTIFY
    );
    assert!(subscribed.contains(EventMask::PROPERTY_CHANGE));
    assert!(subscribed.contains(EventMask::FOCUS_CHANGE));
}
