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
fn spawn_centering_only_applies_to_floating_windows_or_layout() {
    let center = |floating, layout, fullscreen, restoring| {
        super::Wm::should_center_new_window(true, floating, layout, fullscreen, restoring)
    };
    // Tiled layouts keep tiled windows tiled at their layout geometry.
    assert!(!center(false, LayoutKind::Clockwise, false, false));
    assert!(!center(false, LayoutKind::ClockwiseGaps, false, false));
    assert!(!center(false, LayoutKind::Monocle, false, false));
    // Floating windows and the floating layout centre new windows.
    assert!(center(true, LayoutKind::Clockwise, false, false));
    assert!(center(false, LayoutKind::Floating, false, false));
    assert!(center(true, LayoutKind::Floating, false, false));
    // Fullscreen, restored windows and the config toggle opt out.
    assert!(!center(true, LayoutKind::Floating, true, false));
    assert!(!center(true, LayoutKind::Floating, false, true));
    assert!(!super::Wm::should_center_new_window(
        false,
        true,
        LayoutKind::Floating,
        false,
        false
    ));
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

#[test]
fn idle_poll_timeout_always_allows_resume_checks() {
    // With no popup or compositor deadline the loop still wakes once a second
    // so a resumed session is detected without waiting for an X event.
    assert_eq!(
        super::idle_wait_timeout(false, None),
        super::RESUME_CHECK_INTERVAL
    );
    assert_eq!(
        super::idle_wait_timeout(true, None),
        super::CHILD_CLEANUP_INTERVAL
    );
    // The earliest wake-up wins among popup cleanup, compositor deadlines,
    // and the resume-check bound.
    assert_eq!(
        super::idle_wait_timeout(true, Some(Duration::from_millis(40))),
        Duration::from_millis(40)
    );
    assert_eq!(
        super::idle_wait_timeout(false, Some(Duration::from_secs(5))),
        super::RESUME_CHECK_INTERVAL
    );
    assert_eq!(
        super::idle_wait_timeout(true, Some(Duration::from_millis(10))),
        Duration::from_millis(10)
    );
}

#[test]
fn idle_poll_timeout_is_representable_as_timespec() {
    let ts = super::timespec_from_duration(Duration::new(1, 250_000_000));
    assert_eq!((ts.tv_sec, ts.tv_nsec), (1, 250_000_000));
    let max = super::timespec_from_duration(Duration::from_secs(u64::MAX));
    assert_eq!(max.tv_sec, i64::MAX as _);
    assert_eq!(max.tv_nsec, 0);
}

#[test]
fn x11_io_failures_are_connection_loss_not_protocol_errors() {
    let io = std::io::Error::new(
        std::io::ErrorKind::UnexpectedEof,
        "The X11 server closed the connection",
    );
    let lost = anyhow::Error::new(x11rb::errors::ConnectionError::IoError(io))
        .context("talking to the X server");
    assert!(super::is_connection_loss(&lost));
    let protocol = x11rb::errors::ConnectionError::UnsupportedExtension;
    assert!(!super::is_connection_loss(&anyhow::Error::new(protocol)));
    assert!(!super::is_connection_loss(&anyhow::anyhow!(
        "unrelated failure"
    )));
}
