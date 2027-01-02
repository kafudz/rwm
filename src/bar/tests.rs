use super::*;
use crate::clock::{LAUNCHER_ICON, MENU_BUTTON_GAP};
const LAUNCHER_ICON_SIZE: u32 = 14;

#[test]
fn bar_class_matches_rwm_name() {
    assert_eq!(BAR_WM_CLASS, b"rwm\0rwm\0");
}

#[test]
fn status_label_parts_splits_composite_icon_and_value() {
    assert_eq!(status_label_parts("VOL"), (None, "VOL"));
    assert_eq!(status_label_parts("50%"), (None, "50%"));
    assert_eq!(status_label_parts("\u{f057e}"), (Some('\u{f057e}'), ""));
    assert_eq!(
        status_label_parts("\u{f057e}50%"),
        (Some('\u{f057e}'), "50%")
    );
    assert_eq!(
        status_label_parts("\u{f057e} 50%"),
        (Some('\u{f057e}'), "50%")
    );
    assert_eq!(
        status_label_parts("\u{f0082} 100%"),
        (Some('\u{f0082}'), "100%")
    );
    assert_eq!(
        status_label_parts("\u{f05a9} Home Network"),
        (Some('\u{f05a9}'), "Home Network")
    );
}

#[test]
fn loads_nerd_font_for_bar() {
    let config = &crate::config::DEFAULT_CONFIG;
    // No usable font in this environment (bare CI image): skip, like
    // the font.rs tests, instead of failing the suite.
    let Ok(font) = FontSet::load_with_dpi(config.font, None, config.dpi, false) else {
        return;
    };
    assert!(font.height > 0);
    assert!(font.text_width("T") > 0);
    assert!(font.text_width("TT") > font.text_width("T"));
}

#[test]
fn workspace_font_pattern_loads_at_configured_size() {
    let config = &crate::config::DEFAULT_CONFIG;
    let Ok(font) = FontSet::load_with_dpi(
        config.workspace_font,
        config.workspace_font_size,
        config.dpi,
        false,
    ) else {
        return;
    };
    let expected_size = (scaled_font_size(config.workspace_font, config.workspace_font_size, 1.0)
        * dpi_scale(config.dpi))
    .round()
    .max(1.0);
    assert!((font.size() - expected_size).abs() < 0.01);
    assert!(font.text_width("1") > 0);
}

#[test]
fn layout_font_pattern_loads_at_configured_size() {
    let config = &crate::config::DEFAULT_CONFIG;
    let Ok(font) = FontSet::load_with_dpi(config.layout_font, None, config.dpi, false) else {
        return;
    };
    let expected_size = (scaled_font_size(config.layout_font, None, 1.0) * dpi_scale(config.dpi))
        .round()
        .max(1.0);
    assert!((font.size() - expected_size).abs() < 0.01);
    assert!(font.text_width("T") > 0);
}

#[test]
fn layout_symbols_render_a_glyph_wider_than_the_letter_alone() {
    let config = &crate::config::DEFAULT_CONFIG;
    let Ok(font) = FontSet::load(config.layout_font) else {
        return;
    };
    for kind in [
        crate::layout::LayoutKind::Clockwise,
        crate::layout::LayoutKind::Floating,
        crate::layout::LayoutKind::Monocle,
        crate::layout::LayoutKind::ClockwiseGaps,
    ] {
        let symbol = kind.symbol();
        let letter = &symbol[symbol.chars().next().expect("glyph").len_utf8()..];
        assert!(font.text_width(symbol) > font.text_width(letter));
    }
}

#[test]
fn clock_launcher_and_caps_cells_are_14px_and_shrink_for_short_bars() {
    assert_eq!(fit_icon_cell_size(14, 36, 6), 14);
    assert_eq!(fit_icon_cell_size(14, 24, 6), 14);
    assert_eq!(fit_icon_cell_size(16, 4, 6), 1);
}

#[test]
fn clock_span_centers_on_the_full_bar() {
    assert_eq!(centered_span(120, 0, 1920), Some((900, 120)));
    assert_eq!(centered_span(120, 300, 760), Some((470, 120)));
    assert_eq!(centered_span(120, 200, 300), None);
    assert_eq!(centered_span(120, 760, 300), None);
}

#[test]
fn dynamic_center_module_centres_clock_and_tray_on_monitor_midpoint() {
    // 124 px of visible clock content, a 10 px gap, and a 200 px tray.
    let layout = center_module_layout_for(140, 16, 200, 1600, 1600, 200, 10).unwrap();
    assert_eq!(layout.caps_span, None);
    assert_eq!(layout.clock_span, (625, 140));
    assert_eq!(layout.tray_clock_right, Some(757));
    let tray_left = layout.tray_clock_right.unwrap() + 10;
    let group_left = layout.clock_span.0 + 8;
    let group_right = tray_left + 200;
    assert_eq!((group_left + group_right) / 2, 800);

    // A wider tray moves the clock left by half the width increase, while
    // the combined clock/tray group remains centred on the monitor.
    let wider = center_module_layout_for(140, 16, 200, 1600, 1600, 300, 10).unwrap();
    assert_eq!(wider.clock_span, (575, 140));
    let wider_tray_left = wider.tray_clock_right.unwrap() + 10;
    let wider_group_left = wider.clock_span.0 + 8;
    let wider_group_right = wider_tray_left + 300;
    assert_eq!((wider_group_left + wider_group_right) / 2, 800);
}

#[test]
fn dynamic_center_module_shifts_left_for_right_controls_and_never_right_for_left_prefix() {
    let centered = center_module_layout_for(140, 16, 200, 1600, 1600, 200, 10).unwrap();
    let right_controls_grow = center_module_layout_for(140, 16, 200, 900, 1600, 200, 10).unwrap();
    assert!(right_controls_grow.clock_span.0 < centered.clock_span.0);

    // A wider workspace/layout prefix must not shift the center group right.
    // If it blocks the full legacy clock/tray group, hide the tray and
    // keep the clock at its monitor-centered position where possible.
    let wider_left = center_module_layout_for(140, 16, 700, 1600, 1600, 200, 10).unwrap();
    assert_eq!(wider_left.tray_clock_right, None);
    assert_eq!(wider_left.clock_span, (730, 140));
}

#[test]
fn dynamic_center_group_centres_caps_clock_and_tray_together() {
    let layout = center_module_layout_for_group(CenterGroupInput {
        clock_width: 140,
        lrpad: 16,
        left: 180,
        right: 1400,
        full_width: 1600,
        tray_width: 200,
        tray_gap: 10,
        caps_width: 14,
        caps_gap: 10,
    })
    .unwrap();
    let caps = layout
        .caps_span
        .expect("Caps Lock belongs to the centre group");
    let clock_visible_left = layout.clock_span.0 + 8;
    let clock_visible_right = layout.tray_clock_right.unwrap();
    let tray_left = clock_visible_right + 10;
    let group_left = caps.0;
    let group_right = tray_left + 200;
    assert_eq!((group_left + group_right) / 2, 800);
    assert_eq!(caps.0 + caps.1 as i32 + 10, clock_visible_left);
}

#[test]
fn dynamic_center_group_shifts_left_when_right_controls_encroach() {
    let centred = center_module_layout_for_group(CenterGroupInput {
        clock_width: 140,
        lrpad: 16,
        left: 180,
        right: 1400,
        full_width: 1600,
        tray_width: 200,
        tray_gap: 10,
        caps_width: 14,
        caps_gap: 10,
    })
    .unwrap();
    let crowded = center_module_layout_for_group(CenterGroupInput {
        clock_width: 140,
        lrpad: 16,
        left: 180,
        right: 900,
        full_width: 1600,
        tray_width: 200,
        tray_gap: 10,
        caps_width: 14,
        caps_gap: 10,
    })
    .unwrap();

    let centred_caps = centred.caps_span.expect("centred Caps Lock cell");
    let crowded_caps = crowded.caps_span.expect("shifted Caps Lock cell");
    assert!(crowded_caps.0 < centred_caps.0);

    let clock_right = crowded.tray_clock_right.expect("clock tray anchor");
    let tray_left = clock_right + 10;
    let tray_right = tray_left + 200;
    // The dynamic group moves left only far enough to preserve the
    // configured 10 px clearance before the right-side controls.
    assert_eq!(tray_right + 10, 900);
    assert_eq!(crowded.clock_span.0 + 8, crowded_caps.0 + 14 + 10);
}

#[test]
fn dynamic_center_group_keeps_caps_and_clock_when_tray_does_not_fit() {
    let layout = center_module_layout_for_group(CenterGroupInput {
        clock_width: 140,
        lrpad: 16,
        left: 180,
        right: 500,
        full_width: 1600,
        tray_width: 260,
        tray_gap: 10,
        caps_width: 14,
        caps_gap: 10,
    })
    .unwrap();
    assert!(layout.caps_span.is_some());
    assert!(layout.tray_clock_right.is_none());
    assert!(layout.clock_span.0 < 760);
}

#[test]
fn dynamic_center_group_falls_back_to_clock_when_caps_pair_does_not_fit() {
    let layout = center_module_layout_for_group(CenterGroupInput {
        clock_width: 140,
        lrpad: 16,
        left: 710,
        right: 850,
        full_width: 1600,
        tray_width: 300,
        tray_gap: 10,
        caps_width: 14,
        caps_gap: 10,
    })
    .unwrap();
    assert!(layout.caps_span.is_none());
    assert!(layout.tray_clock_right.is_none());
}

#[test]
fn dynamic_center_module_centres_clock_when_tray_is_empty() {
    let layout = center_module_layout_for(140, 16, 200, 1600, 1600, 1, 10).unwrap();
    assert_eq!(layout.clock_span, (730, 140));
    assert_eq!(layout.tray_clock_right, None);
}

#[test]
fn dynamic_center_module_shifts_clock_left_when_controls_encroach() {
    let layout = center_module_layout_for(140, 16, 200, 500, 1600, 200, 10).unwrap();
    assert_eq!(layout.tray_clock_right, None);
    assert_eq!(layout.clock_span, (360, 140));

    // When even the left-shifted clock cannot fit, draw no center module.
    assert_eq!(
        center_module_layout_for(140, 16, 200, 300, 1600, 200, 10),
        None
    );
}

#[test]
fn font_sizes_scale_with_bar_height() {
    assert_eq!(scaled_font_size("Iosevka:size=16", None, 1.0), 16.0);
    assert_eq!(scaled_font_size("Iosevka:size=16", None, 0.75), 12.0);
    assert_eq!(scaled_font_size("Iosevka:size=16", Some(18.0), 1.25), 22.5);
}

#[test]
fn status_label_geometry_matches_compact_bar_spec() {
    assert_eq!(STATUS_LABEL_PAD_X, 5);
    assert_eq!(STATUS_LABEL_GAP, 15);
    assert_eq!(STATUS_LABEL_LEFT_PAD, 2);
    assert_eq!(STATUS_LABEL_RIGHT_PAD, 9);
    // The visible gap between adjacent status icons (padding on both sides
    // plus the inter-label gap) is 25 px and what the systray gaps use.
    assert_eq!(
        crate::config::STATUS_ICON_GAP,
        STATUS_LABEL_PAD_X * 2 + STATUS_LABEL_GAP
    );
    assert_eq!(crate::config::STATUS_ICON_GAP, 25);
}

#[test]
fn clock_cell_and_gap_are_exact_at_96_dpi() {
    assert_eq!(CLOCK_ICON_SIZE, 16);
    assert_eq!(CLOCK_ICON_GAP, 8);
    assert_eq!(
        clock_overline_width_scaled(40, CLOCK_ICON_SIZE, CLOCK_ICON_GAP),
        CLOCK_ICON_SIZE + CLOCK_ICON_GAP + 40
    );
    assert_eq!(CAPS_ICON.chars().count(), 1);
}

#[test]
fn clock_text_right_excludes_the_actual_trailing_padding() {
    // Left drawing padding uses floor(lrpad / 2); the visible right edge
    // therefore excludes the complementary half, including odd heights.
    assert_eq!(clock_visible_right(250, 16), 242);
    assert_eq!(clock_visible_right(250, 15), 242);
}

#[test]
fn launcher_sits_right_of_caps_with_balanced_gaps() {
    assert_eq!(LAUNCHER_ICON.chars().count(), 1);
    assert_eq!(LAUNCHER_ICON, "\u{f035c}");
    assert_eq!(LAUNCHER_GAP, 20);
    assert_eq!(LAUNCHER_NETWORK_GAP, 15);
    assert_eq!(MENU_BUTTON_GAP, 8);
    assert_eq!(CAPS_ICON_SIZE, 16);

    // Status cluster box at 1700; its first label starts 2 px in. The
    // Without an active tray the Caps Lock-to-launcher gap is 20 px;
    // launcher-to-status remains 15 px.
    let (caps, launcher) = status_icon_prefix_spans_for(PrefixSpansInput {
        network_x: Some(1700),
        status_x: 1900,
        left_pad: STATUS_LABEL_LEFT_PAD,
        label_pad: 0,
        caps_launcher_gap: LAUNCHER_GAP,
        launcher_network_gap: LAUNCHER_NETWORK_GAP,
        caps_size: 10,
        launcher_size: 10,
        launcher_visible: true,
        tray_width: 0,
        caps_tray_gap: 0,
        tray_launcher_gap: 0,
    });
    assert_eq!(caps, (1647, 10));
    let launcher = launcher.expect("visible launcher");
    assert_eq!(launcher, (1677, 10));
    assert_eq!(caps.0 + caps.1 as i32 + LAUNCHER_GAP as i32, launcher.0);
    assert_eq!(
        launcher.0 + launcher.1 as i32 + LAUNCHER_NETWORK_GAP as i32,
        1700 + STATUS_LABEL_LEFT_PAD as i32
    );

    // Without a network cluster both compact gaps are kept to the status area.
    let (caps, launcher) = status_icon_prefix_spans_for(PrefixSpansInput {
        network_x: None,
        status_x: 1900,
        left_pad: STATUS_LABEL_LEFT_PAD,
        label_pad: 0,
        caps_launcher_gap: LAUNCHER_GAP,
        launcher_network_gap: LAUNCHER_NETWORK_GAP,
        caps_size: 10,
        launcher_size: 10,
        launcher_visible: true,
        tray_width: 0,
        caps_tray_gap: 0,
        tray_launcher_gap: 0,
    });
    assert_eq!(caps, (1845, 10));
    let launcher = launcher.expect("visible launcher");
    assert_eq!(launcher, (1875, 10));
    assert_eq!(
        launcher.0 + launcher.1 as i32 + LAUNCHER_NETWORK_GAP as i32,
        1900
    );

    // Caps Lock uses a 16 px cell, the launcher label a 14 px minimum.
    // Drawing and mouse hit-testing share these exact dimensions.
    let (caps, launcher) = status_icon_prefix_spans_for(PrefixSpansInput {
        network_x: Some(1700),
        status_x: 1900,
        left_pad: STATUS_LABEL_LEFT_PAD,
        label_pad: 0,
        caps_launcher_gap: LAUNCHER_GAP,
        launcher_network_gap: LAUNCHER_NETWORK_GAP,
        caps_size: CAPS_ICON_SIZE,
        launcher_size: LAUNCHER_ICON_SIZE,
        launcher_visible: true,
        tray_width: 0,
        caps_tray_gap: 0,
        tray_launcher_gap: 0,
    });
    assert_eq!(caps, (1637, 16));
    assert_eq!(launcher, Some((1673, 14)));

    // The cells leave the configured 20/15 px gaps and never overflow.
    let (caps, launcher) = status_icon_prefix_spans_for(PrefixSpansInput {
        network_x: Some(i32::MIN),
        status_x: 0,
        left_pad: u32::MAX,
        label_pad: 0,
        caps_launcher_gap: u32::MAX,
        launcher_network_gap: u32::MAX,
        caps_size: u32::MAX,
        launcher_size: u32::MAX,
        launcher_visible: true,
        tray_width: 0,
        caps_tray_gap: 0,
        tray_launcher_gap: 0,
    });
    assert_eq!(caps.0, i32::MIN);
    assert_eq!(launcher.expect("visible launcher").0, i32::MIN);
    // The clock's width still excludes both leading status controls.
    assert_eq!(clock_overline_width_scaled(40, 10, 5), 10 + 5 + 40);
}

#[test]
fn hidden_launcher_collapses_to_no_span_and_caps_keeps_status_gap() {
    let (caps, launcher) = status_icon_prefix_spans_for(PrefixSpansInput {
        network_x: Some(1700),
        status_x: 1900,
        left_pad: STATUS_LABEL_LEFT_PAD,
        label_pad: 0,
        caps_launcher_gap: LAUNCHER_GAP,
        launcher_network_gap: LAUNCHER_NETWORK_GAP,
        caps_size: 10,
        launcher_size: 10,
        launcher_visible: false,
        tray_width: 0,
        caps_tray_gap: 0,
        tray_launcher_gap: 0,
    });
    assert_eq!(launcher, None);
    // Caps sits directly before the status cluster without a launcher gap.
    assert_eq!(caps, (1677, 10));
    assert_eq!(
        caps.0 + caps.1 as i32 + LAUNCHER_NETWORK_GAP as i32,
        1700 + STATUS_LABEL_LEFT_PAD as i32
    );
}

#[test]
fn systray_is_reserved_between_caps_and_launcher() {
    let (caps, launcher) = status_icon_prefix_spans_for(PrefixSpansInput {
        network_x: Some(1700),
        status_x: 1900,
        left_pad: STATUS_LABEL_LEFT_PAD,
        label_pad: 0,
        caps_launcher_gap: LAUNCHER_GAP,
        launcher_network_gap: LAUNCHER_NETWORK_GAP,
        caps_size: CAPS_ICON_SIZE,
        launcher_size: LAUNCHER_ICON_SIZE,
        launcher_visible: true,
        tray_width: 48,
        caps_tray_gap: 10,
        tray_launcher_gap: LAUNCHER_GAP,
    });
    let launcher = launcher.expect("visible launcher");
    let tray_left = caps.0 + caps.1 as i32 + 10;
    let tray_right = tray_left + 48;
    assert_eq!(caps.0, 1579);
    assert_eq!(tray_left, 1605);
    assert_eq!(tray_right + LAUNCHER_GAP as i32, launcher.0);
    assert_eq!(launcher.0, 1673);
    assert_eq!(
        launcher.0 + launcher.1 as i32 + LAUNCHER_NETWORK_GAP as i32,
        1700 + STATUS_LABEL_LEFT_PAD as i32
    );
}

#[test]
fn status_label_width_uses_measured_text_and_compact_padding() {
    let measure = |label: &str| (label.len() as u32) * 8;
    assert_eq!(status_labels_width_for("", 4, 8, measure), 0);
    assert_eq!(status_labels_width_for("   ", 4, 8, measure), 0);
    assert_eq!(status_labels_width_for("NET", 4, 8, measure), 32);
    assert_eq!(status_labels_width_for("NET VOL", 4, 8, measure), 72);
    assert_eq!(status_labels_width_for("NET  VOL", 4, 8, measure), 72);
    assert_eq!(status_labels_width_for("WIFI VOL PWR", 5, 8, measure), 126);
    assert_eq!(status_labels_width_for("WIFI MUTE PWR", 4, 8, measure), 128);
}

#[test]
fn popup_overline_finds_the_clicked_status_label() {
    let text = "WIFI VOL";
    assert_eq!(status_label_index_for(text, StatusIcon::Network), Some(0));
    assert_eq!(status_label_index_for(text, StatusIcon::Volume), Some(1));
}

#[test]
fn popup_overline_tracks_the_active_clock_or_status_popup() {
    let clock = Some((400, 74));
    let launcher = Some((720, 32));
    let network = Some((900, 44));
    let volume = Some((956, 36));

    assert_eq!(popup_overline_span(None, clock, launcher, network), None);
    assert_eq!(
        popup_overline_span(Some(PopupAnchor::Clock), clock, launcher, network),
        clock
    );
    assert_eq!(
        popup_overline_span(Some(PopupAnchor::Launcher), clock, launcher, network),
        launcher
    );
    assert_eq!(
        popup_overline_span(
            Some(PopupAnchor::Status(StatusIcon::Network)),
            clock,
            launcher,
            network,
        ),
        network
    );
    assert_eq!(
        popup_overline_span(
            Some(PopupAnchor::Status(StatusIcon::Volume)),
            clock,
            launcher,
            volume,
        ),
        volume
    );
    assert_eq!(
        popup_overline_span(
            Some(PopupAnchor::Status(StatusIcon::Battery)),
            clock,
            launcher,
            None,
        ),
        None
    );
}

#[test]
fn status_label_spans_follow_measured_text_widths() {
    let measure = |label: &str| (label.len() as u32) * 8;
    let span = (100, 139);
    assert_eq!(
        status_label_span_for(span, "WIFI MUTE PWR", 0, 4, 8, 2, measure),
        Some((102, 40))
    );
    assert_eq!(
        status_label_span_for(span, "WIFI MUTE PWR", 1, 4, 8, 2, measure),
        Some((150, 40))
    );
    assert_eq!(
        status_label_span_for(span, "WIFI MUTE PWR", 2, 4, 8, 2, measure),
        Some((198, 32))
    );
    assert_eq!(
        status_label_span_for(span, "NET VOL", 2, 4, 8, 2, measure),
        None
    );
    assert_eq!(
        status_label_span_for((0, 0), "  ", 0, 4, 8, 2, measure),
        None
    );
}

#[test]
fn clicks_pick_the_nearest_status_label_even_in_the_gaps() {
    let measure = |label: &str| (label.len() as u32) * 8;
    let span = (100, 139);
    let at = |x| status_label_index_at_for(span, "WIFI MUTE PWR", x, 4, 8, 2, measure);
    assert_eq!(at(115), Some(0));
    assert_eq!(at(165), Some(1));
    assert_eq!(at(185), Some(1));
    assert_eq!(at(205), Some(2));
    assert_eq!(at(1000), Some(2));
    assert_eq!(at(-50), Some(0));
    assert_eq!(
        status_label_index_at_for(span, "", 110, 4, 8, 2, measure),
        None
    );
}

#[test]
fn writes_pixels_in_native_byte_order() {
    use x11rb::image::ScanlinePad;
    let mut image = Image::allocate(
        2,
        1,
        ScanlinePad::Pad32,
        24,
        BitsPerPixel::B32,
        ImageOrder::LsbFirst,
    );
    write_pixels(&mut image, &[0x0011_2233, 0x00aa_bbcc]);
    assert_eq!(
        image.data(),
        &[0x33, 0x22, 0x11, 0x00, 0xcc, 0xbb, 0xaa, 0x00]
    );
}

#[test]
fn writes_pixels_msb_first() {
    use x11rb::image::ScanlinePad;
    let mut image = Image::allocate(
        1,
        1,
        ScanlinePad::Pad32,
        24,
        BitsPerPixel::B32,
        ImageOrder::MsbFirst,
    );
    write_pixels(&mut image, &[0x0011_2233]);
    assert_eq!(image.data(), &[0x00, 0x11, 0x22, 0x33]);
}

#[test]
fn veytune_class_and_title_are_recognised_with_brand_spelling() {
    use super::draw::format_window_title;
    // egui/Veytune advertises WM_CLASS = ("", "VeyTune") and title "VeyTune".
    assert_eq!(
        format_window_title("{class}", "VeyTune", "VeyTune"),
        "Veytune"
    );
    assert_eq!(
        format_window_title("{title}", "VeyTune", "VeyTune"),
        "Veytune"
    );
    assert_eq!(format_window_title("{class}", "", "veytune"), "Veytune");
    assert_eq!(
        format_window_title("{title} {class}", "veytune", "VEYTUNE"),
        "Veytune Veytune"
    );
    // Ordinary windows keep the existing capitalized class and Window fallback.
    assert_eq!(
        format_window_title("{class}", "Firefox", "firefox"),
        "Firefox"
    );
    assert_eq!(format_window_title("{class}", "x", ""), "Window");
    assert_eq!(format_window_title("{title}", "hello", "x"), "hello");
}

#[test]
fn title_truncation_ellipsizes_to_fit() {
    use super::draw::truncate_to_width;
    // Widths via a fixed-size parse: use the real font when available,
    // otherwise the helper still must not panic on tiny budgets.
    if let Ok(font) = FontSet::load("JetBrainsMono Nerd Font:size=16") {
        let full = font.text_width("hello world");
        let cut = truncate_to_width(&font, "hello world", 40);
        assert!(font.text_width(&cut) <= 40, "{cut:?} too wide");
        assert!(cut.ends_with('…'), "{cut:?} must be ellipsized");
        assert_eq!(truncate_to_width(&font, "hi", full), "hi");
        assert_eq!(truncate_to_width(&font, "hello", 0), "");
    }
}

#[test]
fn bar_opacity_premultiplies_and_sets_alpha() {
    use super::draw::premultiply_pixel;
    assert_eq!(premultiply_pixel(0x0012_3456, 255), 0x0012_3456);
    assert_eq!(premultiply_pixel(0x0012_3456, 0), 0x0000_0000);
    let half = premultiply_pixel(0x00ff_ffff, 128);
    assert_eq!(half >> 24, 128);
    assert_eq!(half & 0x00ff_ffff, 0x0080_8080);
}

#[test]
fn bar_opacity_pass_preserves_drawn_boxes_and_antialiased_glyphs() {
    use super::draw::{premultiply_frame, premultiply_pixel};
    // A frame rendered as opaque RGB: background colour on the right and a
    // white box drawn over it on the left (fill_rect strips alpha exactly
    // like text/icons do). The global opacity pass must make both pixels
    // translucent instead of losing the box/text alpha byte.
    let mut frame = vec![0x0012_3456u32; 4];
    FontSet::fill_rect(Canvas::new(&mut frame, 4, 1), 0, 0, 2, 1, 0x00ff_ffff);
    premultiply_frame(&mut frame, 128);
    assert_eq!(frame[0], (128 << 24) | (128 << 16) | (128 << 8) | 128);
    assert_eq!(frame[1], frame[0]);
    assert_eq!(frame[2], premultiply_pixel(0x0012_3456, 128));
    assert_eq!(frame[3], frame[2]);
    assert!(frame.iter().all(|pixel| pixel >> 24 == 128));

    // Opaque frames are left untouched; zero opacity clears the frame.
    let mut opaque = vec![0x0012_3456u32; 2];
    premultiply_frame(&mut opaque, 255);
    assert_eq!(opaque, vec![0x0012_3456u32; 2]);
    let mut clear = vec![0x00ff_ffffu32; 1];
    premultiply_frame(&mut clear, 0);
    assert_eq!(clear, vec![0]);
}

#[test]
fn hidden_status_components_contribute_no_width_or_gaps() {
    assert_eq!(status_area_width_for(true, 100, true, [20, 30], 5), 160);
    assert_eq!(status_area_width_for(false, 100, true, [20, 30], 5), 55);
    assert_eq!(status_area_width_for(true, 100, false, [20, 30], 5), 100);
    assert_eq!(status_area_width_for(false, 100, false, [20, 30], 5), 0);
    assert_eq!(status_area_width_for(true, 0, true, [20, 30], 5), 55);
    assert_eq!(status_area_width_for(true, 0, false, [20, 30], 5), 0);
}

#[test]
fn hidden_tags_and_layout_contribute_no_prefix_width() {
    assert_eq!(visible_prefix_width(true, [10, 20], true, 30), 60);
    assert_eq!(visible_prefix_width(false, [10, 20], true, 30), 30);
    assert_eq!(visible_prefix_width(true, [10, 20], false, 30), 30);
    assert_eq!(visible_prefix_width(false, [10, 20], false, 30), 0);
}

#[test]
fn gradient_fills_rows_left_to_right() {
    use super::draw::fill_horizontal_gradient;
    let mut buf = vec![0u32; 3 * 2];
    fill_horizontal_gradient(&mut buf, 3, 2, 0x0000_0000, 0x00ff_ffff);
    // Row 0: black -> mid grey -> white; row 1 identical.
    assert_eq!(buf[0], 0x0000_0000);
    assert_eq!(buf[1], 0x007f_7f7f);
    assert_eq!(buf[2], 0x00ff_ffff);
    assert_eq!(buf[3..], buf[..3]);
    // Degenerate sizes are no-ops, never panics.
    fill_horizontal_gradient(&mut buf, 0, 2, 0, u32::MAX);
    fill_horizontal_gradient(&mut buf, 3, 0, 0, u32::MAX);
}

#[test]
fn undersized_pixel_buffer_is_ignored_without_panic() {
    use x11rb::image::ScanlinePad;
    let mut image = Image::allocate(
        2,
        1,
        ScanlinePad::Pad32,
        24,
        BitsPerPixel::B32,
        ImageOrder::LsbFirst,
    );
    write_pixels(&mut image, &[0x0011_2233]);
    assert_eq!(image.data(), &[0u8; 8]);
}

#[test]
fn status_label_layout_keeps_connection_names_with_spaces_one_item() {
    let text = "\u{f05a9} Home Network\u{1f}\u{f057e} 42%\u{1f}\u{f0425}";
    let measure = |label: &str| (label.chars().count() as u32) * 8;
    let width = status_labels_width_for(text, 4, 8, measure);
    assert_eq!(
        width,
        measure("\u{f05a9} Home Network")
            + 8
            + measure("\u{f057e} 42%")
            + 8
            + measure("\u{f0425}")
            + 24
    );
    assert_eq!(status_label_index_for(text, StatusIcon::Network), Some(0));
    assert_eq!(status_label_index_for(text, StatusIcon::Volume), Some(1));
    assert_eq!(status_label_index_for(text, StatusIcon::Power), Some(2));
}

#[test]
fn highlight_leaves_equal_gaps_and_rounds_the_corners() {
    let mut pixels = vec![0u32; 20 * 20];
    let rect = crate::util::Rect::new(2, 4, 16, 12);
    crate::bar::draw::blend_round_rect(&mut pixels, (20, 20), rect, 6, 0x00ff_ffff, 255);
    let painted = |y: usize| pixels[y * 20..(y + 1) * 20].iter().any(|&p| p != 0);
    assert_eq!((0..20).find(|&y| painted(y)), Some(4));
    assert_eq!((0..20).rfind(|&y| painted(y)), Some(15));
    assert_eq!(pixels[10 * 20 + 10], 0x00ff_ffff);
    assert!(pixels[4 * 20 + 2] < 0x0040_4040, "corner stays clear");
}

#[test]
fn tag_card_is_a_centered_square_matching_workspace_cards() {
    // A wide label slot centers the same square card used by selected and
    // hovered workspaces; a narrow slot clamps the square instead of overflowing.
    assert_eq!(
        super::layout::tag_card_rect(10, 30, 36, 28),
        crate::util::Rect::new(11, 4, 28, 28)
    );
    assert_eq!(
        super::layout::tag_card_rect(0, 20, 36, 28),
        crate::util::Rect::new(0, 8, 20, 20)
    );
}

#[test]
fn hover_highlight_uses_a_3px_rectangular_corner_radius() {
    use super::draw::{blend_round_rect, HIGHLIGHT_RADIUS};
    assert_eq!(HIGHLIGHT_RADIUS, 3);
    let mut pixels = vec![0u32; 16 * 12];
    let rect = crate::util::Rect::new(0, 0, 16, 12);
    blend_round_rect(
        &mut pixels,
        (16, 12),
        rect,
        HIGHLIGHT_RADIUS,
        0x00ff_ffff,
        255,
    );
    // The outer corner is clipped, but the next pixel in is already solid:
    // a rectangular highlight with a small 3 px radius rather than a pill.
    assert_eq!(pixels[0], 0);
    assert_eq!(pixels[16 + 1], 0x00ff_ffff);
    assert_eq!(pixels[3], 0x00ff_ffff);
    assert_eq!(pixels[11 * 16 + 15], 0);
    assert_eq!(pixels[10 * 16 + 14], 0x00ff_ffff);
}
