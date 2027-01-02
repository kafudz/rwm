use super::*;

fn icon(window: Window, active: bool) -> Icon {
    Icon {
        window,
        width: 16,
        height: 16,
        active,
        unmap_strikes: 0,
        last_unmap: None,
    }
}

fn tray(icons: Vec<Icon>) -> Systray {
    Systray {
        window: 1,
        icons,
        failed: false,
        dirty: false,
        applied: None,
        published_icons: Vec::new(),
    }
}

#[test]
fn client_message_layout() {
    let bytes = client_message_bytes(0x1234, 0x99, [1, 2, 3, 4, 5]);
    assert_eq!(bytes[0], 33);
    assert_eq!(bytes[1], 32);
    assert_eq!(u32::from_ne_bytes(bytes[4..8].try_into().unwrap()), 0x1234);
    assert_eq!(u32::from_ne_bytes(bytes[8..12].try_into().unwrap()), 0x99);
    assert_eq!(u32::from_ne_bytes(bytes[12..16].try_into().unwrap()), 1);
    assert_eq!(u32::from_ne_bytes(bytes[28..32].try_into().unwrap()), 5);
}

#[test]
fn tray_width_includes_trailing_spacing_and_skips_inactive_icons() {
    let mut config = crate::config::DEFAULT_CONFIG;
    config.systray_centered = true;
    let tray = tray(vec![icon(2, true), icon(3, false)]);
    assert_eq!(tray.width(&config), config.systray_spacing + 16);
}

#[test]
fn centered_tray_gap_is_measured_to_first_icon_and_keeps_internal_spacing() {
    let mut config = crate::config::DEFAULT_CONFIG;
    // Isolate the centered-clock mode: the default config also enables
    // after-Caps placement, which independently suppresses leading inset.
    config.systray_after_caps_lock = false;
    config.systray_centered = true;
    let two_icons = tray(vec![icon(2, true), icon(3, true)]);

    let spacing = config.systray_spacing;
    assert_eq!(tray_leading_spacing(&config), 0);
    assert_eq!(tray_spacing(&config), spacing);
    // Two icon widths + one internal gap + one trailing inset.
    assert_eq!(two_icons.width(&config), 2 * 16 + 2 * spacing);

    config.systray_centered = false;
    assert_eq!(tray_leading_spacing(&config), spacing);
    // Legacy layout retains both outer insets.
    assert_eq!(two_icons.width(&config), 2 * 16 + 3 * spacing);
}

#[test]
fn after_caps_lock_tray_has_no_leading_spacing_without_centering() {
    let mut config = crate::config::DEFAULT_CONFIG;
    config.systray_after_caps_lock = true;
    config.systray_centered = false;

    assert!(config.systray_after_caps_lock_active());
    assert_eq!(tray_leading_spacing(&config), 0);
    let two_icons = tray(vec![icon(2, true), icon(3, true)]);
    let spacing = config.systray_spacing;
    assert_eq!(two_icons.width(&config), 2 * 16 + 2 * spacing);
}

#[test]
fn failed_tray_reserves_minimum_width() {
    let mut t = tray(vec![]);
    t.failed = true;
    assert_eq!(t.width(&crate::config::DEFAULT_CONFIG), 1);
}

#[test]
fn default_tray_gaps_match_the_status_icon_gap() {
    let config = &crate::config::DEFAULT_CONFIG;
    assert_eq!(config.systray_spacing, crate::config::STATUS_ICON_GAP);
    assert_eq!(config.systray_network_gap, crate::config::STATUS_ICON_GAP);
    assert_eq!(tray_network_gap(config), crate::config::STATUS_ICON_GAP);
    assert_eq!(tray_spacing(config), crate::config::STATUS_ICON_GAP);
}

#[test]
fn tray_metrics_scale_with_dpi_and_respect_bar_height() {
    let mut config = crate::config::DEFAULT_CONFIG;
    assert_eq!(tray_icon_limit(&config), 16);
    assert_eq!(tray_spacing(&config), crate::config::STATUS_ICON_GAP);
    config.dpi = 144.0;
    assert_eq!(tray_icon_limit(&config), 24);
    assert_eq!(
        tray_spacing(&config),
        ((crate::config::STATUS_ICON_GAP as f32) * 1.5).round() as u32
    );
    assert_eq!(tray_spacing(&config), 38);
    config.dpi = 96.0;
    config.bar_height = 16;
    assert_eq!(tray_icon_limit(&config), 8);
}

#[test]
fn tray_follows_the_centered_clock_and_stays_before_status_controls() {
    let mut config = crate::config::DEFAULT_CONFIG;
    config.systray_after_caps_lock = false;
    config.systray_centered = true;
    let mon = Rect::new(0, 0, 1920, 32);
    let gap = config.systray_network_gap as i32;
    assert_eq!(
        tray_x(mon, 64, 40, Some(1200), None, Some(1020), &config),
        Some(1020 + gap)
    );

    let offset_monitor = Rect::new(100, 0, 1001, 32);
    assert_eq!(
        tray_x(offset_monitor, 64, 40, Some(800), None, Some(560), &config),
        Some(100 + 560 + gap)
    );
}

#[test]
fn centered_tray_stays_before_the_launcher_control_cluster() {
    let mut config = crate::config::DEFAULT_CONFIG;
    config.systray_after_caps_lock = false;
    config.systray_centered = true;
    let mon = Rect::new(0, 0, 1600, 32);
    let gap = config.systray_network_gap as i32;
    // Clock content ends at 769; the first tray pixel starts after the
    // status-icon gap, and the last ends the same gap before MENU at 989.
    let fit = 989 - gap - (769 + gap);
    assert_eq!(
        tray_x(mon, fit as u32, 0, Some(989), None, Some(769), &config),
        Some(769 + gap)
    );
    assert_eq!(
        tray_x(mon, fit as u32 + 1, 0, Some(989), None, Some(769), &config),
        None
    );
}

#[test]
fn tray_is_hidden_instead_of_overlapping_when_clock_interval_is_too_narrow() {
    let mut config = crate::config::DEFAULT_CONFIG;
    config.systray_after_caps_lock = false;
    config.systray_centered = true;
    let mon = Rect::new(0, 0, 1920, 32);
    assert_eq!(
        tray_x(mon, 150, 40, Some(1030), None, Some(1020), &config),
        None
    );
    assert_eq!(tray_x(mon, 64, 40, Some(1200), None, None, &config), None);
}

#[test]
fn tray_is_placed_immediately_after_caps_lock_anchor() {
    let mut config = crate::config::DEFAULT_CONFIG;
    config.systray_after_caps_lock = true;
    config.systray_centered = false;
    let mon = Rect::new(0, 0, 1920, 32);
    let gap = config.systray_network_gap as i32;
    assert_eq!(
        tray_x(mon, 64, 40, None, Some(1600), None, &config),
        Some(1600 + gap)
    );
    assert_eq!(tray_x(mon, 420, 40, None, Some(1500), None, &config), None);

    let offset_monitor = Rect::new(100, 0, 1000, 32);
    assert_eq!(
        tray_x(offset_monitor, 64, 40, None, Some(800), None, &config),
        Some(100 + 800 + gap)
    );
}

#[test]
fn before_status_tray_sits_immediately_left_of_the_status_cluster() {
    let mut config = crate::config::DEFAULT_CONFIG;
    config.systray_after_caps_lock = false;
    let config = &config;
    assert!(!config.systray_centered);
    assert!(config.systray_before_network);
    let mon = Rect::new(0, 0, 1920, 32);
    let network_left = 1500;
    let total = 64;
    let gap = config.systray_network_gap as i32;
    let x = tray_x(mon, total, 0, Some(network_left), None, None, config)
        .expect("default tray placement");
    assert_eq!(x, network_left - total as i32 - gap);
    assert!(x < network_left);
}

#[test]
fn tray_keeps_legacy_before_status_placement_when_centering_is_disabled() {
    let mut config = crate::config::DEFAULT_CONFIG;
    config.systray_after_caps_lock = false;
    config.systray_centered = false;
    let mon = Rect::new(0, 0, 1920, 32);
    assert_eq!(
        tray_x(mon, 64, 40, Some(1200), None, None, &config),
        Some(1200 - 64 - config.systray_network_gap as i32)
    );
    assert_eq!(
        tray_x(mon, 64, 40, None, None, None, &config),
        Some(1920 - 64 - 40 - config.status_gap as i32 - config.systray_network_gap as i32)
    );
    assert_eq!(tray_x(mon, 64, 40, Some(10), None, None, &config), Some(0));
}

#[test]
fn tray_stays_at_the_far_right_when_before_network_is_disabled() {
    let mut config = crate::config::DEFAULT_CONFIG;
    config.systray_after_caps_lock = false;
    config.systray_centered = false;
    config.systray_before_network = false;
    let mon = Rect::new(100, 0, 1000, 32);
    assert_eq!(
        tray_x(mon, 50, 30, Some(450), None, None, &config),
        Some(100 + 1000 - 50)
    );
}

#[test]
fn centered_tray_never_overlaps_clock_or_controls_across_layouts() {
    let mut config = crate::config::DEFAULT_CONFIG;
    config.systray_after_caps_lock = false;
    config.systray_centered = true;
    let gap = config.systray_network_gap as i32;
    for mon_w in [800i32, 1280, 1600, 1920, 2560] {
        let mon = Rect::new(0, 0, mon_w as u32, 32);
        for clock_right in [mon_w / 4, mon_w / 2, mon_w * 3 / 4] {
            for controls_left in [clock_right + 120, mon_w] {
                for total in [26u32, 64, 150, 300, 600] {
                    if let Some(x) = tray_x(
                        mon,
                        total,
                        40,
                        Some(controls_left),
                        None,
                        Some(clock_right),
                        &config,
                    ) {
                        assert!(
                            x >= clock_right + gap,
                            "tray at {x} overlaps clock ending {clock_right}"
                        );
                        assert!(
                            x + total as i32 <= controls_left - gap,
                            "tray at {x} (+{total}) overlaps controls at {controls_left}"
                        );
                        assert!(x >= 0 && x + total as i32 <= mon_w);
                    }
                }
            }
        }
    }
    // After-CapsLock mode: tray follows the caps anchor inside the bar.
    config.systray_after_caps_lock = true;
    config.systray_centered = false;
    for mon_w in [800i32, 1280, 1920] {
        let mon = Rect::new(0, 0, mon_w as u32, 32);
        for caps_right in [0, mon_w / 2, mon_w - 100] {
            for total in [26u32, 64, 200] {
                if let Some(x) = tray_x(mon, total, 40, None, Some(caps_right), None, &config) {
                    assert_eq!(x, caps_right + gap);
                    assert!(x + total as i32 <= mon_w);
                }
            }
        }
    }
}

#[test]
fn tray_icons_follow_the_text_cap_line_and_stay_clamped() {
    // Align image-based tray icons with the visible uppercase text ink,
    // which sits above the geometric centre of the full line box.
    assert_eq!(tray_icon_y(32, 12, 14), 8);
    assert_eq!(tray_icon_y(33, 12, 14), 8);
    assert_eq!(tray_icon_y(31, 12, 14), 8);
    assert_eq!(tray_icon_y(8, 8, 4), 0);
    assert_eq!(tray_icon_y(1, 1, 0), 0);
    assert_eq!(tray_icon_y(0, 1, 0), 0);
}

#[test]
fn icon_size_is_exact_integer_scaling() {
    assert_eq!(compute_icon_size(16, 16, 16), (16, 16));
    assert_eq!(compute_icon_size(32, 16, 16), (32, 16));
    assert_eq!(compute_icon_size(16, 32, 16), (8, 16));
    // Tiny/degenerate sources scale UP to the tray height (GtkStatusIcon
    // plugs start at 1x1; that must not pin the icon at 1x1 forever).
    assert_eq!(compute_icon_size(0, 0, 16), (16, 16));
    assert_eq!(compute_icon_size(1, 1, 14), (14, 14));
    assert_eq!(compute_icon_size(8, 8, 14), (14, 14));
    assert_eq!(compute_icon_size(4, 2, 16), (32, 16));
    // Degenerate wide sources are capped at 8× the tray height instead of
    // reserving a screen-wide slot.
    assert_eq!(compute_icon_size(65535, 1, 16), (128, 16));
}

#[test]
fn self_unmap_ping_pong_is_bounded() {
    let mut t = tray(vec![icon(2, true)]);
    for _ in 0..UNMAP_STRIKE_LIMIT {
        assert!(t.on_icon_unmap(2), "within the limit the tray re-maps");
    }
    assert!(!t.on_icon_unmap(2), "past the limit it stops fighting");
    assert!(!t.icons[0].active);
}

#[test]
fn inactive_icon_unmap_is_ignored() {
    let mut t = tray(vec![icon(2, false)]);
    assert!(!t.on_icon_unmap(2));
    assert!(!t.dirty);
}

#[test]
fn icon_geometry_stale_only_when_geometry_differs() {
    // The refresh target (x=12, y=6, w=16, h=16) matches the icon's
    // current geometry: no ConfigureWindow is needed.
    assert!(!icon_geometry_stale(Some((12, 6, 16, 16)), 12, 6, 16, 16));
    // An unqueryable geometry counts as stale (configure it).
    assert!(icon_geometry_stale(None, 12, 6, 16, 16));
    // Any mismatch is stale.
    assert!(icon_geometry_stale(Some((13, 6, 16, 16)), 12, 6, 16, 16));
    assert!(icon_geometry_stale(Some((12, 7, 16, 16)), 12, 6, 16, 16));
    assert!(icon_geometry_stale(Some((12, 6, 17, 16)), 12, 6, 16, 16));
    assert!(icon_geometry_stale(Some((12, 6, 16, 17)), 12, 6, 16, 16));
}

#[test]
fn adoption_shape_rejects_qt_app_windows() {
    // Qt main/dialog windows are non-override-redirect and advertise a
    // normal/dialog type, even though Qt also sets _XEMBED_INFO on them.
    assert!(!adoptable_icon_shape(false, true, 800, 600, 16));
    // Real Qt tray icons are override-redirect.
    assert!(adoptable_icon_shape(true, true, 16, 16, 16));
    // GtkStatusIcon plugs carry no normal/dialog type and remain icon-sized.
    assert!(adoptable_icon_shape(false, false, 16, 16, 16));
    // Oversized untyped windows are still rejected; any property-carrying
    // window stays safely below 8x the icon limit.
    assert!(!adoptable_icon_shape(false, false, 513, 16, 64));
    assert!(adoptable_icon_shape(false, false, 512, 512, 64));
}
