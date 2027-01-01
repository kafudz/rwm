use super::{draw_bordered_box, output_with_timeout};
use crate::font::Canvas;
use crate::util::Rect;
use std::io::ErrorKind;
use std::process::Command;
use std::time::Duration;

#[test]
fn textual_status_labels_keep_their_popup_actions_and_state_colors() {
    use super::{
        status_label_foreground, status_label_kind, StatusIcon, ICON_VOL_MID, ICON_VOL_OFF,
    };

    assert_eq!(status_label_kind("WIFI"), Some(StatusIcon::Network));
    assert_eq!(status_label_kind("LAN"), Some(StatusIcon::Network));
    assert_eq!(status_label_kind("WAIT"), Some(StatusIcon::Network));
    assert_eq!(status_label_kind("OFF"), Some(StatusIcon::Network));
    assert_eq!(status_label_kind("VOL"), Some(StatusIcon::Volume));
    assert_eq!(status_label_kind("MUTE"), Some(StatusIcon::Volume));
    assert_eq!(status_label_kind("PWR"), Some(StatusIcon::Battery));
    assert_eq!(status_label_kind("BT"), Some(StatusIcon::Bluetooth));
    assert_eq!(status_label_kind("CPU"), None);
    assert_eq!(status_label_foreground("OFF", 0xffffff), 0xff5f5f);
    assert_eq!(status_label_foreground("WAIT", 0xffffff), 0xffd75f);
    assert_eq!(status_label_foreground("MUTE", 0xffffff), 0x808080);
    assert_eq!(status_label_foreground("WIFI", 0x123456), 0x123456);
    assert_eq!(
        status_label_foreground(&format!("{}50%", ICON_VOL_OFF), 0x123456),
        0x808080
    );
    assert_eq!(
        status_label_foreground(&format!("{}50%", ICON_VOL_MID), 0x123456),
        0x123456
    );
}

#[test]
fn bar_status_items_are_icons_only() {
    use super::*;
    // One glyph per item: no network name and no percentages.
    for label in status_labels(&status_text()) {
        assert_eq!(label.chars().count(), 1, "not icon only: {label:?}");
        assert!(status_label_kind(label).is_some());
    }

    let volume = Volume {
        percent: 42,
        muted: false,
    };
    assert_eq!(
        status_label_kind(volume_icon(volume)),
        Some(StatusIcon::Volume)
    );
    let battery = parse_battery("73", "Charging").expect("battery");
    assert_eq!(
        status_label_kind(battery_icon(battery)),
        Some(StatusIcon::Battery)
    );

    // Every battery icon variant and the muted volume icon keep their popup.
    for icon in BATTERY_LEVELS
        .iter()
        .chain(BATTERY_CHARGING.iter())
        .chain([&BATTERY_FULL, &BATTERY_CHARGING_FULL])
    {
        assert_eq!(
            status_label_kind(&format!("{icon} 100%")),
            Some(StatusIcon::Battery)
        );
    }
    assert_eq!(
        status_label_kind(&format!("{} 0%", ICON_VOL_OFF)),
        Some(StatusIcon::Volume)
    );
    // The right-edge power button opens the power popup on its own cell.
    assert_eq!(status_label_kind(ICON_POWER), Some(StatusIcon::Power));
}

#[test]
fn status_icons_follow_state_and_open_the_right_popup() {
    use super::*;
    assert_eq!(wifi_strength_icon(0), WIFI_LEVELS[0]);
    assert_eq!(wifi_strength_icon(100), WIFI_LEVELS[3]);
    assert_eq!(parse_active_signal(" :40\n*:72\n"), Some(72));
    assert_eq!(parse_active_signal(" :40\n"), None);
    for (icon, kind) in [
        (ICON_WIFI, StatusIcon::Network),
        (WIFI_LEVELS[1], StatusIcon::Network),
        (ICON_OFFLINE, StatusIcon::Network),
        (ICON_VOL_MID, StatusIcon::Volume),
        (BATTERY_CHARGING[3], StatusIcon::Battery),
        (ICON_POWER, StatusIcon::Power),
    ] {
        assert_eq!(status_label_kind(icon), Some(kind));
    }
}
#[test]
fn battery_capacity_prefers_energy_and_converts_charge() {
    use super::battery_capacity_uwh as cap;
    assert_eq!(
        cap(Some(41_600_000), Some(45_000_000), None, None, None),
        (Some(41_600_000), Some(45_000_000))
    );
    // 3 000 000 µAh at 11.4 V = 34.2 Wh.
    assert_eq!(
        cap(
            None,
            None,
            Some(3_000_000),
            Some(3_500_000),
            Some(11_400_000)
        ),
        (Some(34_200_000), Some(39_900_000))
    );
    assert_eq!(cap(None, None, Some(3_000_000), None, None), (None, None));
    assert_eq!(cap(Some(0), Some(0), None, None, None), (None, None));
}

#[test]
fn battery_health_and_size_text() {
    let mut b = super::parse_battery("80", "Discharging").expect("battery");
    assert_eq!(super::battery_health_text(b), "Health unavailable");
    assert_eq!(super::battery_size_text(b), "Size unavailable");
    b.full_uwh = Some(41_600_000);
    b.design_uwh = Some(45_000_000);
    b.cycles = Some(312);
    assert_eq!(super::battery_health_percent(b), Some(92));
    assert_eq!(
        super::battery_health_text(b),
        "Health 92% \u{b7} 312 cycles"
    );
    assert_eq!(super::battery_size_text(b), "Size 41.6 Wh (design 45.0 Wh)");
    b.design_uwh = Some(0);
    assert_eq!(super::battery_health_percent(b), None);
}

#[test]
fn bluetooth_device_battery_warning_uses_twenty_percent_threshold() {
    assert!(super::bt_battery_is_low(Some(0)));
    assert!(super::bt_battery_is_low(Some(20)));
    assert!(!super::bt_battery_is_low(Some(21)));
    assert!(!super::bt_battery_is_low(None));
}

#[test]
fn command_output_is_captured_without_a_reader_thread() {
    let output = output_with_timeout(
        Command::new("sh").args(["-c", "printf 'rwm'"]),
        Duration::from_secs(2),
    )
    .expect("short command should complete");

    assert!(output.status.success());
    assert_eq!(output.stdout.as_slice(), b"rwm");
    assert!(output.stderr.is_empty());
}

#[test]
fn command_timeout_kills_and_reaps_the_child() {
    let error = output_with_timeout(
        Command::new("sh").args(["-c", "exec sleep 5"]),
        Duration::from_millis(30),
    )
    .expect_err("long-running command should time out");

    assert_eq!(error.kind(), ErrorKind::TimedOut);
}

#[test]
fn command_output_is_rejected_after_the_configured_limit() {
    let error = output_with_timeout(
        Command::new("sh").args(["-c", "exec yes x"]),
        Duration::from_secs(2),
    )
    .expect_err("unbounded command output should be rejected");

    assert_eq!(error.kind(), ErrorKind::InvalidData);
}

fn proc_state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let end = stat.rfind(')')?;
    stat[end + 1..].split_whitespace().next()?.chars().next()
}

#[test]
fn exited_helper_cannot_leave_a_descendant_holding_stdout_open() {
    use std::time::{SystemTime, UNIX_EPOCH};

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock should be after epoch")
        .as_nanos();
    let pid_file = std::env::temp_dir().join(format!(
        "rwm-command-descendant-{}-{nonce}.pid",
        std::process::id()
    ));
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            "sleep 30 & echo $! > \"$RWM_TEST_CHILD_PID_FILE\"; exit 0",
        ])
        .env("RWM_TEST_CHILD_PID_FILE", &pid_file);

    let error = output_with_timeout(&mut command, Duration::from_secs(2))
        .expect_err("an inherited pipe should be closed after its grace period");
    assert_eq!(error.kind(), ErrorKind::TimedOut);

    let pid_text = std::fs::read_to_string(&pid_file).expect("child PID was recorded");
    let child_pid = pid_text.trim().parse::<u32>().expect("valid child PID");
    let _ = std::fs::remove_file(&pid_file);

    // A killed grandchild may briefly remain as a zombie until the system
    // reaper adopts it. It must not remain runnable after this call.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        match proc_state(child_pid) {
            None | Some('Z') => break,
            Some(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Some(state) => {
                panic!("helper descendant {child_pid} is still running (state {state})");
            }
        }
    }
}

#[test]
fn bordered_box_has_an_outline_a_face_and_cut_corners() {
    const BG: u32 = 0x0010_1010;
    const EDGE: u32 = 0x00aa_aaaa;
    const FACE: u32 = 0x0033_3333;
    let (w, h) = (24u32, 20u32);
    let mut px = vec![BG; (w * h) as usize];
    draw_bordered_box(
        Canvas::new(&mut px, w, h),
        Rect::new(2, 2, 20, 16),
        1,
        FACE,
        EDGE,
        BG,
    );
    let at = |x: u32, y: u32| px[(y * w + x) as usize];
    // Outline on all four sides, face inside, background outside.
    assert_eq!(at(12, 2), EDGE, "top edge");
    assert_eq!(at(12, 17), EDGE, "bottom edge");
    assert_eq!(at(2, 10), EDGE, "left edge");
    assert_eq!(at(21, 10), EDGE, "right edge");
    assert_eq!(at(12, 10), FACE, "face");
    assert_eq!(at(1, 10), BG, "outside left");
    assert_eq!(at(12, 1), BG, "outside above");
    // The outer corner pixel is cut to the background.
    assert_eq!(at(2, 2), BG, "corner");
    // The face does not reach the outline.
    assert_eq!(at(3, 3), EDGE, "inner corner blends into the outline");
    // A thicker outline grows inward.
    let mut px = vec![BG; (w * h) as usize];
    draw_bordered_box(
        Canvas::new(&mut px, w, h),
        Rect::new(2, 2, 20, 16),
        2,
        FACE,
        EDGE,
        BG,
    );
    assert_eq!(px[(3 * w + 12) as usize], EDGE);
    assert_eq!(px[(4 * w + 12) as usize], FACE);
}

#[test]
fn bordered_box_survives_tiny_sizes() {
    let (w, h) = (8u32, 8u32);
    let mut px = vec![0u32; (w * h) as usize];
    // Thicker than the box: everything becomes outline, nothing panics.
    draw_bordered_box(
        Canvas::new(&mut px, w, h),
        Rect::new(1, 1, 3, 3),
        5,
        1,
        2,
        0,
    );
    draw_bordered_box(
        Canvas::new(&mut px, w, h),
        Rect::new(6, 6, 5, 5),
        1,
        1,
        2,
        0,
    );
    draw_bordered_box(
        Canvas::new(&mut px, w, h),
        Rect::new(-3, -3, 4, 4),
        1,
        1,
        2,
        0,
    );
    // A 3 px box has a 1 px outline around a single face pixel.
    assert_eq!(px[(w + 1) as usize], 2);
    assert_eq!(px[(2 * w + 2) as usize], 1);
}

#[test]
fn connection_status_includes_the_active_connection_name() {
    use super::*;
    let devices =
        parse_devices("wlan0:wifi:connected:Home Network\neth0:ethernet:connected:Wired Office\n");
    assert_eq!(summarize(&devices), ICON_WIFI);
    assert_eq!(
        summarize_connection(&devices),
        (ICON_WIFI, Some("Home Network".to_owned()))
    );
    assert_eq!(
        status_label_kind(&format!("{} Home Network", ICON_WIFI)),
        Some(StatusIcon::Network)
    );

    let wired = parse_devices("wlan0:wifi:disconnected:\neth0:ethernet:connected:Wired Office\n");
    assert_eq!(summarize(&wired), ICON_WIRED);
    assert_eq!(
        summarize_connection(&wired),
        (ICON_WIRED, Some("Wired Office".to_owned()))
    );

    let offline = parse_devices("wlan0:wifi:disconnected:\neth0:ethernet:unavailable:\n");
    assert_eq!(summarize_connection(&offline), (ICON_OFFLINE, None));

    let connecting = parse_devices("wlan0:wifi:connecting:Home Network\n");
    assert_eq!(summarize_connection(&connecting), (ICON_CONNECTING, None));

    let unnamed = parse_devices("eth0:ethernet:connected:\n");
    assert_eq!(summarize_connection(&unnamed), (ICON_WIRED, None));
}

#[test]
fn connection_names_are_sanitized_and_bounded_for_the_bar() {
    use super::*;
    assert_eq!(display_connection_name(""), None);
    assert_eq!(display_connection_name("   "), None);
    assert_eq!(display_connection_name("--"), None);
    assert_eq!(
        display_connection_name("  Home\tNetwork\n5G  "),
        Some("Home Network 5G".to_owned())
    );
    assert_eq!(
        display_connection_name("Office\u{1f}Fiber\u{7f}Net"),
        Some("Office Fiber Net".to_owned())
    );
    let long = display_connection_name(&"x".repeat(80)).expect("long name");
    assert_eq!(long.chars().count(), 32);
    assert!(long.ends_with("..."));
    assert!(!long.chars().any(|c| c == STATUS_LABEL_SEP));
}

#[test]
fn status_labels_preserve_spaces_inside_one_composite_label() {
    use super::*;
    let text = format!(
        "{} Home Network{}{} 42%{}{} 73%{}{}",
        ICON_WIFI,
        STATUS_LABEL_SEP,
        ICON_VOL_MID,
        STATUS_LABEL_SEP,
        BATTERY_FULL,
        STATUS_LABEL_SEP,
        ICON_POWER,
    );
    let labels: Vec<&str> = status_labels(&text).collect();
    assert_eq!(labels.len(), 4);
    assert_eq!(labels[0], format!("{} Home Network", ICON_WIFI));
    assert_eq!(labels[1], format!("{} 42%", ICON_VOL_MID));
    assert_eq!(labels[2], format!("{} 73%", BATTERY_FULL));
    assert_eq!(labels[3], ICON_POWER);
    assert_eq!(
        status_labels("WIFI VOL PWR").collect::<Vec<_>>(),
        vec!["WIFI", "VOL", "PWR"]
    );
}
