use super::*;
use crate::config::{DEFAULT_TERMINAL, OPTIONAL_TERMINAL};

#[test]
fn terminal_desktop_entries_use_xterm_or_optional_vexterm() {
    let command = vec!["top".to_owned(), "-b".to_owned()];
    for terminal in [DEFAULT_TERMINAL, OPTIONAL_TERMINAL] {
        assert_eq!(
            terminal_argv_for(terminal, &command),
            vec![
                terminal.to_owned(),
                "-e".to_owned(),
                "top".to_owned(),
                "-b".to_owned()
            ]
        );
    }
}

#[test]
fn parses_cli() {
    let args = vec![
        "--menu".to_owned(),
        "apps".to_owned(),
        "--geometry".to_owned(),
        "10,20,400,500".to_owned(),
        "--anchor-center".to_owned(),
        "1234".to_owned(),
    ];
    let invocation = parse_cli(&args).unwrap().unwrap();
    assert_eq!(invocation.mode, MenuMode::Apps);
    assert_eq!(invocation.geometry, Some(Rect::new(10, 20, 400, 500)));
    assert_eq!(invocation.anchor_center, Some(1234));
    assert_eq!(
        parse_cli(&["--commands".to_owned()]).unwrap().unwrap().mode,
        MenuMode::Commands
    );
    assert!(parse_cli(&[
        "--menu".to_owned(),
        "apps".to_owned(),
        "--anchor-center".to_owned(),
    ])
    .unwrap()
    .is_err());
    assert!(parse_cli(&["--wm".to_owned()]).is_none());
}

#[test]
fn parses_desktop_entry() {
    let entry = r#"
[Desktop Entry]
Type=Application
Name=Firefox
Exec=firefox %u
Keywords=web;browser;
Terminal=false
"#;
    let app = parse_desktop_entry(entry).expect("valid desktop entry");
    assert_eq!(app.name, "Firefox");
    assert_eq!(app.exec, "firefox");
    assert_eq!(app.argv, vec!["firefox"]);
    assert!(app.search.contains("browser"));
    assert!(!app.terminal);
}

#[test]
fn skips_hidden_non_app_and_try_exec_failures() {
    let hidden = "[Desktop Entry]\nName=Hidden\nExec=hidden\nHidden=true\n";
    assert!(parse_desktop_entry(hidden).is_none());
    let missing =
        "[Desktop Entry]\nName=Missing\nExec=missing\nTryExec=definitely-not-a-real-binary\n";
    assert!(parse_desktop_entry(missing).is_none());
    let panel = "[Desktop Entry]\nType=Application\nName=Panel\nExec=panel\nNoDisplay=true\n";
    assert!(parse_desktop_entry(panel).is_none());
}

#[test]
fn expands_field_codes() {
    assert_eq!(expand_exec("app %f %U %% %i"), "app %");
    assert_eq!(expand_exec("env FOO=1 app"), "env FOO=1 app");
}

#[test]
fn splits_exec_without_a_shell() {
    assert_eq!(
        split_exec("app --title=\"My App\" \"two words\" plain\\ space don't"),
        vec!["app", "--title=My App", "two words", "plain space", "don't"]
    );
}

#[test]
fn parses_working_directory() {
    let app = parse_desktop_entry(
        "[Desktop Entry]\nType=Application\nName=Gamma\nExec=gamma\nWorkingDirectory=/tmp/work\n",
    )
    .expect("valid desktop entry");
    assert_eq!(app.workdir, Some(PathBuf::from("/tmp/work")));
}

#[test]
fn loader_recurses_and_dedups_by_desktop_id() {
    let base = std::env::temp_dir().join(format!("rwm-menu-test-{}", std::process::id()));
    let top = base.join("applications");
    let sub = top.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let write = |path: &Path, name: &str| {
        std::fs::write(
            path,
            format!("[Desktop Entry]\nType=Application\nName={name}\nExec=run-{name}\n"),
        )
        .unwrap();
    };
    write(&top.join("same.desktop"), "Top");
    write(&sub.join("same.desktop"), "Sub");
    write(&top.join("other.desktop"), "Top");

    let apps = load_apps_from_dirs(&[top]);
    let _ = std::fs::remove_dir_all(&base);
    assert_eq!(apps.iter().filter(|a| a.name == "Top").count(), 2);
    assert_eq!(apps.iter().filter(|a| a.name == "Sub").count(), 1);
    assert_eq!(apps.len(), 3);
}

#[test]
fn fuzzy_score_prefers_prefix_matches() {
    let fir: Vec<char> = "fir".chars().collect();
    let web: Vec<char> = "web".chars().collect();
    let firefox: Vec<char> = "firefox web browser".chars().collect();

    let prefix = fuzzy_score(&firefox, &fir).unwrap();
    let middle = fuzzy_score(&firefox, &web).unwrap();
    assert!(prefix > middle);

    let zzz: Vec<char> = "zzz".chars().collect();
    assert!(fuzzy_score(&firefox, &zzz).is_none());
}

#[test]
fn maps_only_real_text_keysyms() {
    assert_eq!(keysym_to_char(0x0061), Some('a'));
    assert_eq!(keysym_to_char(XK_KP_0 + 7), Some('7'));
    assert_eq!(keysym_to_char(0x0101_f600), Some('😀'));
    assert_eq!(keysym_to_char(XK_UP), None);
}

#[test]
fn empty_query_lists_everything_alphabetically() {
    let apps = vec![
        DesktopApp::new("zebra".into(), "z".into(), "zebra".into(), false),
        DesktopApp::new("alpha".into(), "a".into(), "alpha".into(), false),
    ];
    let ranked = ranked_indices(&apps, &[]);
    assert_eq!(ranked, vec![1, 0]);
}

#[test]
fn mix_blends_channels() {
    assert_eq!(mix(0x00_0000, 0xff_ffff, 0.0), 0x00_0000);
    assert_eq!(mix(0x00_0000, 0xff_ffff, 1.0), 0xff_ffff);
    assert_eq!(mix(0x10_2030, 0x10_2030, 0.5), 0x10_2030);
    assert_eq!(mix(0x00_0000, 0x64_c8_fa, 0.5), 0x32_64_7d);
}

#[test]
fn rounded_corners_only_touch_the_corners() {
    let mut px = vec![1u32; 10 * 10];
    round_corners(Canvas::new(&mut px, 10, 10), Rect::new(0, 0, 10, 10), 9);
    assert_eq!(px[0], 9);
    assert_eq!(px[9], 9);
    assert_eq!(px[90], 9);
    assert_eq!(px[99], 9);
    assert_eq!(px[5 * 10 + 5], 1);
}

#[test]
fn names_sort_case_insensitively() {
    let apps = vec![
        DesktopApp::new("Zeta".into(), "z".into(), "zeta".into(), false),
        DesktopApp::new("alpha".into(), "a".into(), "alpha".into(), false),
        DesktopApp::new("Beta".into(), "b".into(), "beta".into(), false),
    ];
    assert_eq!(ranked_indices(&apps, &[]), vec![1, 2, 0]);
}

#[test]
fn menu_window_is_400_pixels_wide() {
    let (x, y, width, _) = menu_rect(Rect::new(0, 30, 1920, 1050), 1920, 1080, None);
    assert_eq!(width, 400);
    assert_eq!(x, 760);
    // The launcher popup is top-centred, with the established 80 px
    // breathing room below the top edge / bar region.
    assert_eq!(y, 110);

    // On a monitor with a non-zero root origin, centring remains relative
    // to that monitor rather than the full desktop's left edge.
    let (second_x, second_y, _, _) = menu_rect(Rect::new(1920, 0, 1280, 1024), 3200, 1080, None);
    assert_eq!(second_x, 2360);
    assert_eq!(second_y, 80);

    let (anchored_x, _, _, _) = menu_rect(Rect::new(0, 30, 1920, 1050), 1920, 1080, Some(1000));
    assert_eq!(anchored_x, 800);

    let (left_x, _, _, _) = menu_rect(Rect::new(0, 30, 1920, 1050), 1920, 1080, Some(20));
    let (right_x, _, _, _) = menu_rect(Rect::new(0, 30, 1920, 1050), 1920, 1080, Some(1910));
    assert_eq!(left_x, 0);
    assert_eq!(right_x, 1520);
}

#[test]
fn menu_height_tracks_result_count() {
    let three = desired_height(3, 50, 40, 560);
    let one = desired_height(1, 50, 40, 560);
    let none = desired_height(0, 50, 40, 560);
    let many = desired_height(100, 50, 40, 560);
    assert_eq!(three, 50 + 4 + 3 * 40);
    assert_eq!(one, 50 + 4 + 40);
    assert_eq!(none, one);
    assert_eq!(many, 560);
    assert_eq!(desired_height(3, 50, 40, 70), 70);
    assert!(one < three && three < many);
}

#[test]
fn prompt_text_edits_at_the_caret() {
    let mut state = MenuState::new(&[]);
    state.insert('f', &[], 1);
    state.insert('i', &[], 1);
    state.move_cursor(-1);
    state.insert('r', &[], 1);
    assert_eq!(state.query, "fri");
    assert_eq!(state.prefix(), "fr");
    state.backspace(&[], 1);
    assert_eq!(state.query, "fi");
    state.move_cursor(i32::MAX);
    state.delete(&[], 1);
    state.clear_before(&[], 1);
    assert_eq!(state.query, "");
}

#[test]
fn prompt_edit_helpers_handle_words_and_tails() {
    let mut state = MenuState::new(&[]);
    for c in "alpha beta".chars() {
        state.insert(c, &[], 1);
    }
    assert_eq!(state.query, "alpha beta");
    state.delete_word_before(&[], 1);
    assert_eq!(state.query, "alpha ");
    state.clear_after(&[], 1);
    assert_eq!(state.query, "alpha ");
    state.move_cursor(i32::MIN);
    state.clear_after(&[], 1);
    assert_eq!(state.query, "");
}
