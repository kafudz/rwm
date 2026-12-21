use super::*;

#[test]
fn profile_names_parse_and_invalid_names_are_rejected() {
    assert_eq!(BarProfile::parse("compact"), Some(BarProfile::Compact));
    assert_eq!(BarProfile::parse("BALANCED"), Some(BarProfile::Balanced));
    assert_eq!(BarProfile::parse("dashboard"), Some(BarProfile::Dashboard));
    assert_eq!(BarProfile::parse("full"), Some(BarProfile::Dashboard));
    assert_eq!(BarProfile::parse("unknown"), None);
}

#[test]
fn all_builtin_metric_modules_stay_hidden_in_every_profile() {
    for profile in [
        BarProfile::Compact,
        BarProfile::Balanced,
        BarProfile::Dashboard,
    ] {
        for spec in MODULES {
            assert!(
                !settings_for_profile(profile, spec).enabled,
                "{} must stay disabled in the {} profile",
                spec.name,
                profile.name(),
            );
        }
    }
}

#[test]
fn no_builtin_sampler_thread_is_needed_when_all_modules_are_disabled() {
    assert!(!has_enabled_modules());
    assert!(Sampler::default().sample_modules().is_empty());
}

#[test]
fn balanced_profile_preserves_module_defaults() {
    for spec in MODULES {
        let settings = settings_for_profile(BarProfile::Balanced, spec);
        assert_eq!(settings.enabled, spec.enabled);
        assert_eq!(settings.alignment, spec.alignment);
        assert_eq!(settings.order, spec.order);
        assert_eq!(settings.priority, spec.priority);
        assert_eq!(settings.interval, spec.interval);
    }
}

#[test]
fn profile_cannot_reenable_a_module_disabled_in_local_config() {
    let disabled = ModuleSpec {
        enabled: false,
        ..MODULES[2]
    };
    assert!(!settings_for_profile(BarProfile::Dashboard, &disabled).enabled);
    assert!(!settings_for_profile(BarProfile::Balanced, &disabled).enabled);
}

#[test]
fn module_templates_support_name_icon_and_value_tokens() {
    let spec = ModuleSpec {
        format: "[{name}] {icon}={value}",
        ..MODULES[0]
    };
    assert_eq!(format_module_text(&spec, "42%"), "[cpu] CPU=42%");
}

#[test]
fn network_throughput_module_is_disabled_by_default() {
    let network = MODULES
        .iter()
        .find(|module| module.name == "network")
        .unwrap();
    assert!(!effective_settings(network).enabled);
    assert_eq!(network.icon, "");
    assert_eq!(
        render_module_value(network, Some("↓10 KiB/s ↑2 KiB/s")).as_deref(),
        Some("↓10 KiB/s ↑2 KiB/s"),
    );
}

#[test]
fn unavailable_module_is_hidden_or_shows_configured_placeholder() {
    let hidden = MODULES[0];
    assert_eq!(render_module_value(&hidden, None), None);
    let visible = ModuleSpec {
        hide_when_empty: false,
        ..hidden
    };
    assert_eq!(
        render_module_value(&visible, None).as_deref(),
        Some("CPU --")
    );
    assert_eq!(
        render_module_value(&visible, Some("42%")).as_deref(),
        Some("CPU 42%")
    );
}

#[test]
fn configured_module_sort_uses_alignment_then_order() {
    let mut values = vec![
        ModuleValue {
            name: "network",
            text: "NET".into(),
            order: 40,
            priority: 70,
            alignment: Alignment::Right,
            foreground: 0,
            background: 0,
            click: None,
            scroll_up: None,
            scroll_down: None,
        },
        ModuleValue {
            name: "battery",
            text: "BAT".into(),
            order: 30,
            priority: 100,
            alignment: Alignment::Right,
            foreground: 0,
            background: 0,
            click: None,
            scroll_up: None,
            scroll_down: None,
        },
        ModuleValue {
            name: "cpu",
            text: "CPU".into(),
            order: 10,
            priority: 20,
            alignment: Alignment::Right,
            foreground: 0,
            background: 0,
            click: None,
            scroll_up: None,
            scroll_down: None,
        },
    ];
    sort_configured_modules(&mut values);
    assert_eq!(
        values.iter().map(|value| value.name).collect::<Vec<_>>(),
        vec!["cpu", "battery", "network"]
    );
}

#[test]
fn dynamic_colors_follow_high_and_low_threshold_directions() {
    let cpu = &MODULES[0];
    assert_eq!(module_foreground(cpu, Some(40)), cpu.foreground);
    assert_eq!(module_foreground(cpu, Some(75)), cpu.warning_foreground);
    assert_eq!(module_foreground(cpu, Some(95)), cpu.critical_foreground);
    let battery = MODULES
        .iter()
        .find(|m| m.name == "battery")
        .expect("battery module");
    assert_eq!(module_foreground(battery, Some(80)), battery.foreground);
    assert_eq!(
        module_foreground(battery, Some(25)),
        battery.warning_foreground
    );
    assert_eq!(
        module_foreground(battery, Some(10)),
        battery.critical_foreground
    );
    assert_eq!(module_foreground(cpu, None), cpu.foreground);
}

#[test]
fn script_percentage_metric_parser_is_bounded() {
    assert_eq!(parse_percent_metric("Volume 42%"), Some(42));
    assert_eq!(parse_percent_metric("99%"), Some(99));
    assert_eq!(parse_percent_metric("101%"), None);
    assert_eq!(parse_percent_metric("no metric"), None);
}

#[test]
fn display_values_are_single_line_and_bounded() {
    let input = format!("  ready\n\x1b[31mred\x1b[0m\t{}  ", "x".repeat(200));
    let output = sanitize_display_value(&input);
    assert!(!output.chars().any(char::is_control));
    assert!(output.chars().count() <= 128);
    assert!(output.starts_with("ready[31mred[0m"));
}

#[test]
fn display_values_collapse_whitespace_and_preserve_unicode() {
    assert_eq!(sanitize_display_value("  café  \n 世界  "), "café 世界");
}

#[test]
fn priority_overflow_hides_low_priority_modules_first_and_restores_them() {
    let widths = [40, 40, 40];
    let alignments = [Alignment::Right, Alignment::Right, Alignment::Right];
    let priorities = [20, 70, 100]; // CPU, network, battery

    let narrow = layout_modules_with_priority(&widths, &alignments, &priorities, 0, 90, 4).unwrap();
    assert_eq!(
        narrow.iter().map(|p| p.index).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert_eq!(narrow[0].x, 6);
    assert_eq!(narrow[1].x, 50);

    let wide = layout_modules_with_priority(&widths, &alignments, &priorities, 0, 140, 4).unwrap();
    assert_eq!(
        wide.iter().map(|p| p.index).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
}

#[test]
fn priority_hidden_modules_have_no_click_hitbox() {
    let cpu_click = ModuleClick {
        button: 1,
        modifiers: 0,
        action: Action::Volume,
    };
    let battery_click = ModuleClick {
        button: 1,
        modifiers: 0,
        action: Action::Battery,
    };
    let modules = [
        ModuleValue {
            name: "cpu",
            text: "CPU".into(),
            order: 10,
            priority: 10,
            alignment: Alignment::Right,
            foreground: 0,
            background: 0,
            click: Some(cpu_click),
            scroll_up: None,
            scroll_down: None,
        },
        ModuleValue {
            name: "battery",
            text: "BAT".into(),
            order: 30,
            priority: 100,
            alignment: Alignment::Right,
            foreground: 0,
            background: 0,
            click: Some(battery_click),
            scroll_up: None,
            scroll_down: None,
        },
    ];
    let widths = [60, 60];
    let alignments = [Alignment::Right, Alignment::Right];
    let priorities = [10, 100];
    let placements =
        layout_modules_with_priority(&widths, &alignments, &priorities, 0, 70, 4).unwrap();
    assert_eq!(
        placements.iter().map(|p| p.index).collect::<Vec<_>>(),
        vec![1]
    );
    assert_eq!(
        module_click_at(&modules, &placements, 10, 1, 0),
        Some(battery_click)
    );
    assert_eq!(
        module_click_at(&modules, &placements, 20, 1, 0),
        Some(battery_click)
    );
}

#[test]
fn priority_overflow_preserves_earlier_module_on_equal_priority() {
    let widths = [50, 50, 50];
    let alignments = [Alignment::Left, Alignment::Left, Alignment::Left];
    let priorities = [10, 10, 10];
    let placements =
        layout_modules_with_priority(&widths, &alignments, &priorities, 0, 105, 4).unwrap();
    assert_eq!(
        placements.iter().map(|p| p.index).collect::<Vec<_>>(),
        vec![0, 1]
    );
}

#[test]
fn priority_layout_rejects_mismatched_priority_slice() {
    assert_eq!(
        layout_modules_with_priority(&[10], &[Alignment::Left], &[], 0, 20, 0),
        None
    );
}

#[test]
fn module_layout_keeps_centered_and_right_groups_disjoint() {
    let widths = [20, 30, 25];
    let alignments = [Alignment::Left, Alignment::Center, Alignment::Right];
    let placements = layout_modules(&widths, &alignments, 10, 210, 5).unwrap();
    assert_eq!(
        placements[0],
        ModulePlacement {
            index: 0,
            x: 10,
            width: 20
        }
    );
    // Center is dynamically balanced between left_end + gap (35) and
    // right_start - gap (180), not blindly fixed to the bar midpoint.
    assert_eq!(
        placements[1],
        ModulePlacement {
            index: 1,
            x: 92,
            width: 30
        }
    );
    assert_eq!(
        placements[2],
        ModulePlacement {
            index: 2,
            x: 185,
            width: 25
        }
    );
}

#[test]
fn module_layout_rejects_overflow_instead_of_overlapping_hitboxes() {
    let widths = [60, 60, 60];
    let alignments = [Alignment::Left, Alignment::Center, Alignment::Right];
    assert_eq!(layout_modules(&widths, &alignments, 0, 100, 4), None);
}

#[test]
fn center_group_rebalances_between_unequal_side_groups() {
    let widths = [40, 50, 80];
    let alignments = [Alignment::Left, Alignment::Center, Alignment::Right];
    let placements = layout_modules(&widths, &alignments, 0, 300, 10).unwrap();
    assert_eq!(placements[0].x, 0);
    assert_eq!(placements[1].x, 105);
    assert_eq!(placements[2].x, 220);
    let left_gap = placements[1].x - (placements[0].x + placements[0].width as i32);
    let right_gap = placements[2].x - (placements[1].x + placements[1].width as i32);
    assert_eq!(left_gap, right_gap);
}

#[test]
fn center_group_stays_balanced_when_its_text_width_changes() {
    let widths = [20, 40, 25];
    let alignments = [Alignment::Left, Alignment::Center, Alignment::Right];
    let narrow = layout_modules(&widths, &alignments, 0, 220, 5).unwrap();
    let wider_widths = [20, 70, 25];
    let wider = layout_modules(&wider_widths, &alignments, 0, 220, 5).unwrap();
    let narrow_center = narrow[1].x + (narrow[1].width / 2) as i32;
    let wider_center = wider[1].x + (wider[1].width / 2) as i32;
    assert_eq!(narrow_center, wider_center);
}

#[test]
fn fixed_center_mode_preserves_absolute_bar_midpoint() {
    let widths = [20, 30, 25];
    let alignments = [Alignment::Left, Alignment::Center, Alignment::Right];
    let placements =
        layout_modules_with_centering(&widths, &alignments, 10, 210, 5, false).unwrap();
    assert_eq!(placements[1].x, 95);
}

#[test]
fn module_layout_rejects_mismatched_inputs() {
    assert_eq!(layout_modules(&[10], &[], 0, 100, 2), None);
}

#[test]
fn module_layout_handles_empty_center_group() {
    let widths = [20, 25];
    let alignments = [Alignment::Left, Alignment::Right];
    let placements = layout_modules(&widths, &alignments, 5, 105, 4).unwrap();
    assert_eq!(placements[0].x, 5);
    assert_eq!(placements[1].x, 80);
}

#[test]
fn module_layout_rejects_invalid_bounds() {
    assert_eq!(layout_modules(&[10], &[Alignment::Left], 10, 9, 0), None);
}

#[test]
fn module_hit_testing_uses_half_open_rendered_rectangles() {
    let placements = [
        ModulePlacement {
            index: 2,
            x: 10,
            width: 20,
        },
        ModulePlacement {
            index: 0,
            x: 35,
            width: 12,
        },
    ];
    assert_eq!(module_at_x(&placements, 9), None);
    assert_eq!(module_at_x(&placements, 10), Some(2));
    assert_eq!(module_at_x(&placements, 29), Some(2));
    assert_eq!(module_at_x(&placements, 30), None);
    assert_eq!(module_at_x(&placements, 35), Some(0));
    assert_eq!(module_at_x(&placements, 47), None);
}

#[test]
fn module_click_binding_requires_exact_button_and_modifiers() {
    static CLICK_ARGV: &[&str] = &["/usr/bin/notify-send", "module clicked"];
    let module = ModuleValue {
        name: "test",
        text: "TEST".into(),
        order: 10,
        priority: 50,
        alignment: Alignment::Left,
        foreground: 0xffffff,
        background: 0,
        click: Some(ModuleClick {
            button: 1,
            modifiers: 4,
            action: Action::Spawn(CLICK_ARGV),
        }),
        scroll_up: Some(Action::Spawn(CLICK_ARGV)),
        scroll_down: None,
    };
    assert_eq!(
        module_click_action(&module, 1, 4),
        Some(Action::Spawn(CLICK_ARGV))
    );
    // Wheel: button 4 resolves the scroll-up action (unmodified only);
    // button 5 has none configured here.
    assert_eq!(
        module_click_action(&module, 4, 0),
        Some(Action::Spawn(CLICK_ARGV))
    );
    assert_eq!(module_click_action(&module, 4, 4), None);
    assert_eq!(module_click_action(&module, 5, 0), None);
    assert_eq!(module_click_action(&module, 1, 0), None);
    assert_eq!(module_click_action(&module, 3, 4), None);
    assert_eq!(module_click_action(&module, 3, 0), None);
    let builtin = ModuleValue {
        click: Some(ModuleClick {
            button: 1,
            modifiers: 0,
            action: Action::Volume,
        }),
        ..module.clone()
    };
    assert_eq!(module_click_action(&builtin, 1, 0), Some(Action::Volume));
}

#[test]
fn module_hit_testing_uses_half_open_rectangles_and_ignores_gaps() {
    let placements = [
        ModulePlacement {
            index: 0,
            x: 10,
            width: 20,
        },
        ModulePlacement {
            index: 1,
            x: 35,
            width: 10,
        },
    ];
    assert_eq!(hit_test_module(&placements, 9), None);
    assert_eq!(hit_test_module(&placements, 10), Some(0));
    assert_eq!(hit_test_module(&placements, 29), Some(0));
    assert_eq!(hit_test_module(&placements, 30), None);
    assert_eq!(hit_test_module(&placements, 34), None);
    assert_eq!(hit_test_module(&placements, 35), Some(1));
    assert_eq!(hit_test_module(&placements, 45), None);
}

#[test]
fn module_click_dispatch_requires_exact_button_and_modifiers() {
    let click = ModuleClick {
        button: 1,
        modifiers: 4,
        action: Action::Spawn(&["/usr/bin/true"]),
    };
    let modules = [ModuleValue {
        name: "test",
        text: "test".into(),
        order: 10,
        priority: 50,
        alignment: Alignment::Left,
        foreground: 0xffffff,
        background: 0,
        click: Some(click),
        scroll_up: None,
        scroll_down: None,
    }];
    let placements = [ModulePlacement {
        index: 0,
        x: 20,
        width: 30,
    }];
    assert_eq!(
        module_click_at(&modules, &placements, 20, 1, 4),
        Some(click)
    );
    assert_eq!(
        module_click_at(&modules, &placements, 49, 1, 4),
        Some(click)
    );
    assert_eq!(module_click_at(&modules, &placements, 50, 1, 4), None);
    assert_eq!(module_click_at(&modules, &placements, 25, 3, 4), None);
    assert_eq!(module_click_at(&modules, &placements, 25, 1, 0), None);
}

#[test]
fn module_click_dispatch_rejects_stale_or_out_of_range_indices() {
    let modules = [ModuleValue {
        name: "test",
        text: "test".into(),
        order: 10,
        priority: 50,
        alignment: Alignment::Left,
        foreground: 0xffffff,
        background: 0,
        click: Some(ModuleClick {
            button: 1,
            modifiers: 0,
            action: Action::Spawn(&["/usr/bin/true"]),
        }),
        scroll_up: None,
        scroll_down: None,
    }];
    let placements = [ModulePlacement {
        index: 5,
        x: 0,
        width: 10,
    }];
    assert_eq!(module_click_at(&modules, &placements, 1, 1, 0), None);
}

#[test]
fn structured_wire_rejects_disabled_metric_modules() {
    let source = ModuleValue {
        name: MODULES[0].name,
        text: "CPU 42%".into(),
        order: 10,
        priority: MODULES[0].priority,
        alignment: MODULES[0].alignment,
        foreground: MODULES[0].foreground,
        background: MODULES[0].background,
        click: MODULES[0].click,
        scroll_up: None,
        scroll_down: None,
    };
    let wire = encode_modules(&[source]);
    assert!(decode_modules(&wire).unwrap().is_empty());
    assert_eq!(decode_modules("legacy status"), None);
}

#[test]
fn structured_wire_ignores_disabled_duplicate_and_unconfigured_records() {
    let name = MODULES[0].name;
    let wire = format!("@dwm-modules-v1\n{name}\tfirst\n{name}\tsecond\nnot-configured\tignored\n");
    assert!(decode_modules(&wire).unwrap().is_empty());
}

#[test]
fn structured_wire_does_not_reenable_disabled_metric_modules() {
    let cpu = &MODULES[0];
    for value in ["CPU 75%", "CPU 95%", "CPU 999%"] {
        let wire = format!("@dwm-modules-v1\n{}\t{value}\n", cpu.name);
        assert!(decode_modules(&wire).unwrap().is_empty());
    }
}

#[test]
fn network_rate_formatting_uses_binary_units() {
    assert_eq!(format_rate(512.0), "512B");
    assert_eq!(format_rate(1536.0), "1.5K");
    assert_eq!(format_rate(2.0 * 1024.0 * 1024.0), "2.0M");
}

#[test]
fn network_counter_reader_can_sample_procfs() {
    // The loopback interface is intentionally excluded from aggregate mode.
    let (rx, tx) =
        network_counters(None).expect("Linux procfs network counters should be readable");
    assert!(rx > 0 || tx > 0 || network_counters(Some("lo")).is_none());
    assert!(network_counters(Some("rwm-no-such-interface")).is_none());
}

#[test]
fn script_modules_pass_arguments_without_shell_interpretation() {
    let output = run_script(&["/bin/printf", "%s", "hello world"], 500);
    assert_eq!(output.as_deref(), Some("hello world"));
}

#[test]
fn script_modules_reject_empty_or_invalid_commands() {
    assert_eq!(run_script(&[], 500), None);
    assert_eq!(run_script(&["/definitely/not/a/real/program"], 500), None);
}

#[test]
fn script_modules_kill_background_descendants_after_parent_exits() {
    // The background sleep inherits stdout. Without process-group cleanup,
    // joining the reader blocks until the descendant exits (five seconds).
    let started = Instant::now();
    let output = run_script(&["/bin/sh", "-c", "printf ok; sleep 5 & exit 0"], 500);
    assert_eq!(output.as_deref(), Some("ok"));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn script_modules_enforce_the_runtime_limit() {
    let started = Instant::now();
    assert_eq!(run_script(&["/bin/sleep", "2"], 100), None);
    assert!(started.elapsed() < Duration::from_secs(1));
}
