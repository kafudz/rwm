#[test]
fn compositor_backoff_doubles_and_is_capped() {
    let mut delay = super::COMPOSITOR_RETRY_MIN;
    let mut seen = Vec::new();
    for _ in 0..8 {
        seen.push(delay);
        delay = super::next_compositor_backoff(delay);
    }
    assert_eq!(seen[1], seen[0] * 2);
    assert_eq!(delay, super::COMPOSITOR_RETRY_MAX);
}

use super::{
    mouse_frame_interval, next_layout_kind, normalize_rects, opaque_border, strip_deleted_suffix,
    toggle_gap_layout,
};
use crate::layout::LayoutKind;
use crate::util::Rect;
use std::path::PathBuf;
use std::time::Duration;

#[test]
fn mouse_update_rate_is_bounded_and_never_zero() {
    assert_eq!(
        mouse_frame_interval(60),
        Duration::from_nanos(1_000_000_000 / 60)
    );
    assert_eq!(
        mouse_frame_interval(0),
        Duration::from_nanos(1_000_000_000 / 60)
    );
    assert_eq!(
        mouse_frame_interval(u32::MAX),
        Duration::from_nanos(1_000_000_000 / 240)
    );
}

#[test]
fn directional_score_prefers_nearest_in_direction() {
    use super::Direction;
    let cur = (0, 0);
    assert_eq!(
        super::directional_score(cur, (10, 0), Direction::Right),
        Some(10)
    );
    assert_eq!(
        super::directional_score(cur, (-10, 0), Direction::Right),
        None
    );
    assert_eq!(
        super::directional_score(cur, (0, 5), Direction::Right),
        None
    );
    assert_eq!(
        super::directional_score(cur, (10, 4), Direction::Right),
        Some(14)
    );
    assert_eq!(
        super::directional_score(cur, (-3, -7), Direction::Left),
        Some(10)
    );
    assert_eq!(
        super::directional_score(cur, (4, 10), Direction::Down),
        Some(14)
    );
    assert_eq!(
        super::directional_score(cur, (-2, -9), Direction::Up),
        Some(11)
    );
    assert_eq!(
        super::directional_score(cur, (0, -1), Direction::Down),
        None
    );
}

#[test]
fn doubled_centre_includes_border() {
    let client = super::Client::test(1, super::Rect::new(10, 20, 100, 50));
    // Outer size 102x52 with the default 1px border.
    assert_eq!(super::doubled_centre(&client), (2 * 10 + 102, 2 * 20 + 52));
}

#[test]
fn border_colours_are_opaque_argb() {
    assert_eq!(opaque_border(0x00_5577), 0xff_005577);
    assert_eq!(opaque_border(0xff_abcdef), 0xff_abcdef);
}

#[test]
fn toggle_gaps_switches_between_plain_and_gapped_tiling() {
    let layouts = [
        LayoutKind::Clockwise,
        LayoutKind::Floating,
        LayoutKind::Monocle,
        LayoutKind::ClockwiseGaps,
    ];
    assert_eq!(
        toggle_gap_layout(&layouts, LayoutKind::Clockwise),
        LayoutKind::ClockwiseGaps
    );
    assert_eq!(
        toggle_gap_layout(&layouts, LayoutKind::ClockwiseGaps),
        LayoutKind::Clockwise
    );
    // From floating or monocle it enters the gapped layout.
    assert_eq!(
        toggle_gap_layout(&layouts, LayoutKind::Floating),
        LayoutKind::ClockwiseGaps
    );
    assert_eq!(
        toggle_gap_layout(&layouts, LayoutKind::Monocle),
        LayoutKind::ClockwiseGaps
    );
    // Without the gapped layout configured the key does nothing.
    assert_eq!(
        toggle_gap_layout(&layouts[..3], LayoutKind::Clockwise),
        LayoutKind::Clockwise
    );
    // Without plain tiling configured it stays put instead of vanishing.
    let only_gaps = [LayoutKind::ClockwiseGaps, LayoutKind::Monocle];
    assert_eq!(
        toggle_gap_layout(&only_gaps, LayoutKind::ClockwiseGaps),
        LayoutKind::ClockwiseGaps
    );
}

#[test]
fn next_layout_cycles_every_configured_layout() {
    let layouts = [
        LayoutKind::Clockwise,
        LayoutKind::Floating,
        LayoutKind::Monocle,
        LayoutKind::ClockwiseGaps,
    ];
    assert_eq!(
        next_layout_kind(&layouts, LayoutKind::Clockwise),
        LayoutKind::Floating
    );
    assert_eq!(
        next_layout_kind(&layouts, LayoutKind::Floating),
        LayoutKind::Monocle
    );
    assert_eq!(
        next_layout_kind(&layouts, LayoutKind::Monocle),
        LayoutKind::ClockwiseGaps
    );
    assert_eq!(
        next_layout_kind(&layouts, LayoutKind::ClockwiseGaps),
        LayoutKind::Clockwise
    );
}

#[test]
fn restart_path_ignores_deleted_suffix() {
    assert_eq!(
        strip_deleted_suffix(PathBuf::from("/usr/bin/rwm (deleted)")),
        PathBuf::from("/usr/bin/rwm")
    );
    assert_eq!(
        strip_deleted_suffix(PathBuf::from("/usr/bin/rwm")),
        PathBuf::from("/usr/bin/rwm")
    );
}

#[test]
fn randr_rects_are_sorted_and_deduplicated() {
    let rects = normalize_rects(vec![
        Rect::new(1920, 0, 1080, 1920),
        Rect::new(0, 0, 1920, 1080),
        Rect::new(1920, 0, 1080, 1920),
        Rect::new(0, 0, 1920, 1080),
    ]);
    assert_eq!(
        rects,
        vec![Rect::new(0, 0, 1920, 1080), Rect::new(1920, 0, 1080, 1920),]
    );
}

#[test]
fn randr_rects_keep_negative_offsets_and_drop_empty() {
    let rects = normalize_rects(vec![
        Rect::new(0, 200, 1920, 1080),
        Rect::new(-1920, 0, 1920, 1080),
        Rect::new(0, 0, 0, 1080),
        Rect::new(0, 0, 1920, 0),
    ]);
    assert_eq!(
        rects,
        vec![
            Rect::new(-1920, 0, 1920, 1080),
            Rect::new(0, 200, 1920, 1080),
        ]
    );
}
