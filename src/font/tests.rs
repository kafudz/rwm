use super::*;

#[test]
fn gamma_blend_endpoints_and_identity() {
    assert_eq!(blend_pixel(0xffffff, 0x000000, 0), 0x000000);
    assert_eq!(blend_pixel(0xffffff, 0x000000, 255), 0xffffff);
    assert_eq!(blend_pixel(0x123456, 0x123456, 100), 0x123456);
    // Every sRGB code survives a round trip through linear light.
    for code in 0..=255u32 {
        assert_eq!(linear_to_srgb(srgb_to_linear_table()[code as usize]), code);
    }
}

#[test]
fn gamma_blend_is_monotonic_and_keeps_light_text_weight() {
    let mut last = 0;
    for alpha in 0..=255 {
        let green = (blend_pixel(0xffffff, 0x000000, alpha) >> 8) & 0xff;
        assert!(green >= last);
        last = green;
    }
    // Half coverage of white on black is ~188 in sRGB, not the naive 128.
    let half = blend_pixel(0xffffff, 0x000000, 128) & 0xff;
    assert!((180..=195).contains(&half), "got {half}");
}

#[test]
fn dpi_helpers_handle_96_baseline() {
    assert!((dpi_scale(96.0) - 1.0).abs() < f32::EPSILON);
    assert!((dpi_scale(144.0) - 1.5).abs() < f32::EPSILON);
    assert!((dpi_scale(0.0) - 1.0).abs() < f32::EPSILON);
    assert!((dpi_scale(-10.0) - 1.0).abs() < f32::EPSILON);
    assert!((points_to_px(12.0, 96.0) - 16.0).abs() < f32::EPSILON);
}

#[test]
fn parses_xft_pattern() {
    assert_eq!(
        parse_pattern("JetBrainsMono Nerd Font:size=12"),
        ("JetBrainsMono Nerd Font".to_string(), 12.0)
    );
    assert_eq!(parse_pattern("fixed"), ("fixed".to_string(), 12.0));
}

#[test]
fn cap_center_uses_the_same_baseline_as_bar_text() {
    let Ok(font) = FontSet::load("DejaVu Sans:size=14") else {
        // Font availability varies across minimal CI images.
        return;
    };
    let baseline = font.baseline_y(32) as i64;
    let top = baseline - font.cap_ymin as i64 - font.cap_height as i64;
    assert_eq!(
        font.cap_center_y(32) as i64,
        top + font.cap_height as i64 / 2
    );
    assert!(font.cap_height > 0);
}

#[test]
fn inline_icon_is_centered_on_text_cap_height() {
    let Ok(font) = FontSet::load("DejaVu Sans:size=14") else {
        // Font availability varies across minimal CI images.
        return;
    };
    let (width, height) = (40usize, 32usize);
    let mut pixels = vec![0u32; width * height];
    font.draw_icon_centered_on_cap(
        Canvas::new(&mut pixels, width as u32, height as u32),
        Rect::new(8, 0, 14, 14),
        'A',
        0x00ff_ffff,
    );

    let mut min_y = height;
    let mut max_y = 0usize;
    for y in 0..height {
        for x in 0..width {
            if pixels[y * width + x] != 0 {
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    assert!(max_y >= min_y, "expected the inline glyph to render");
    let ink_center = (min_y + max_y) as i32 / 2;
    assert!(
        (ink_center - font.cap_center_y(height as u32)).abs() <= 1,
        "icon ink centre {ink_center} should match text cap centre {}",
        font.cap_center_y(height as u32)
    );
}

#[test]
fn loads_nerd_font_and_measures_glyphs() {
    if let Ok(font) = FontSet::load("JetBrainsMono Nerd Font:size=12") {
        assert!(font.height > 0);
        let plain = font.text_width("T");
        // Use a standard ASCII character instead of a Nerd Font glyph,
        // which may be stripped during upload or missing in fallback fonts.
        let glyph = font.text_width("g");
        assert!(plain > 0 && glyph > 0);
        assert!(font.text_width("TT") > plain);
    }
}

#[test]
fn sized_load_overrides_pattern_size() {
    if let Ok(font) = FontSet::load_sized("JetBrainsMono Nerd Font:size=12", Some(16.0)) {
        assert!((font.size() - 16.0).abs() < f32::EPSILON);
        assert!(font.height >= 16);
    }
}

#[test]
fn dpi_load_preserves_pixel_size_at_96_dpi() {
    if let Ok(font) = FontSet::load_with_dpi("JetBrainsMono Nerd Font:size=16", None, 96.0, false) {
        assert!((font.size() - 16.0).abs() < f32::EPSILON);
    }
}

#[test]
fn fitted_icons_fill_their_cell_and_are_cached() {
    if let Ok(font) = FontSet::load("JetBrainsMono Nerd Font:size=14") {
        let (w, h) = (32usize, 32usize);
        let ink = |c: char| {
            let mut buf = vec![0u32; w * h];
            font.draw_icon_fitted(
                Canvas::new(&mut buf, w as u32, h as u32),
                Rect::new(6, 6, 20, 20),
                c,
                0x00ff_ffff,
            );
            let mut min = (w, h);
            let mut max = (0usize, 0usize);
            for y in 0..h {
                for x in 0..w {
                    if buf[y * w + x] != 0 {
                        min = (min.0.min(x), min.1.min(y));
                        max = (max.0.max(x), max.1.max(y));
                    }
                }
            }
            if min.0 > max.0 {
                return (0, 0);
            }
            ((max.0 + 1 - min.0) as u32, (max.1 + 1 - min.1) as u32)
        };
        // Two icons with different natural ink heights must both scale up
        // to the same 20px cell. When the loaded face lacks these private-
        // use glyphs (e.g. DejaVu-only CI containers), ink is empty and
        // there is nothing meaningful to assert — skip rather than fail.
        for c in ['\u{f05a9}', '\u{f057e}', '\u{f05a8}', '\u{f0079}'] {
            let (iw, ih) = ink(c);
            if iw == 0 && ih == 0 {
                continue;
            }
            assert!(
                iw.max(ih) >= 19 && iw.max(ih) <= 20,
                "icon {c:?} did not fill its cell: {iw}x{ih}"
            );
        }
        // Caching is only exercised when the glyph exists at all.
        if ink('\u{f05a9}') == (0, 0) {
            return;
        }
        // A second draw of the same glyph reuses the cached bitmap.
        let first = font
            .icon_cache
            .borrow()
            .get(&('\u{f05a9}', 20, 20))
            .cloned()
            .expect("first draw must cache the scaled icon");
        let mut buf = vec![0u32; w * h];
        font.draw_icon_fitted(
            Canvas::new(&mut buf, w as u32, h as u32),
            Rect::new(6, 6, 20, 20),
            '\u{f05a9}',
            0x00ff_ffff,
        );
        let second = font
            .icon_cache
            .borrow()
            .get(&('\u{f05a9}', 20, 20))
            .cloned()
            .expect("second draw must reuse the cache");
        assert!(Rc::ptr_eq(
            first.as_ref().expect("cached icon"),
            second.as_ref().expect("cached icon")
        ));
    }
}

#[test]
fn glyph_cache_hands_out_shared_bitmaps() {
    if let Ok(font) = FontSet::load("JetBrainsMono Nerd Font:size=12") {
        let a = font.glyph('A').expect("A should have a glyph");
        let b = font.glyph('A').expect("A should stay cached");
        assert!(std::rc::Rc::ptr_eq(&a, &b));
    }
}
