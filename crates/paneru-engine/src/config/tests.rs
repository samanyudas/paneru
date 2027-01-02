use std::path::PathBuf;

use super::files::*;
use super::keymap::*;
use super::schema::*;
use super::*;
use crate::commands::{MoveFocus, Operation, ResizeDirection, Side};

#[test]
fn test_initial_window_width_config() {
    let config = Config::try_from(
        r#"
[windows.dynamic]
title = ".*"
width = "complement_focused"
"#,
    )
    .expect("dynamic width rule parses");
    let width = config.find_window_properties("Window 1", "", None, None, None)[0]
        .width
        .expect("matched width rule");
    assert_eq!(width.ratio(Some(0.25)), 0.75);
    assert_eq!(width.ratio(Some(0.5)), 0.5);
    assert_eq!(width.ratio(Some(0.95)), 1.0);
    assert_eq!(width.ratio(Some(1.0)), 1.0);
    assert_eq!(width.ratio(None), 1.0);

    let config = Config::try_from(
        r#"
[windows.fixed]
title = ".*"
width = 0.5
"#,
    )
    .expect("fixed width rule still parses");
    let width = config.find_window_properties("Window 1", "", None, None, None)[0]
        .width
        .expect("matched width rule");
    assert_eq!(width.ratio(Some(0.25)), 0.5);
}

/// macOS aborts the process when two threads use the keyboard layout API at
/// once, as tests and a config reload off the main thread can.
#[test]
fn keymaps_built_on_several_threads_at_once_do_not_abort() {
    let threads: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                for _ in 0..5 {
                    generate_virtual_keymap();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("building a keymap");
    }
}

#[test]
fn test_config_parsing() {
    let input = r#"
[options]
focus_follows_mouse = true

[bindings]
quit = "ctrl+alt-q"
window_manage = "ctrl+alt-t"
window_stack = ["ctrl-s", "alt-s"]
window_shrink = "alt-d"
window_snap = "fn-x"

[windows]

[windows.pip]
title = "picture.*picture"
bundle_id = "com.something.apple"
floating = true
index = 1
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("Failed to parse config"),
        )),
        reload_generation: Arc::new(AtomicU64::new(0)),
    };
    let find_key = |k| {
        virtual_keycode()
            .find_map(|(s, v)| (format!("{k}") == *s).then_some(*v))
            .unwrap()
    };

    assert_eq!(config.inner().options.focus_follows_mouse, Some(true));

    // Modifiers: alt = 1<<0, ctrl = 1<<3.
    let ctrl_alt = [
        Modifiers::ALT | Modifiers::CTRL,
        Modifiers::LALT | Modifiers::LCTRL,
        Modifiers::RALT | Modifiers::RCTRL,
    ];
    for mods in ctrl_alt {
        assert!(matches!(
            config.find_keybind(find_key('q'), mods),
            Some(Command::Quit)
        ));
        assert!(matches!(
            config.find_keybind(find_key('t'), mods),
            Some(Command::Window(Operation::Manage))
        ));
    }

    for mods in [
        Modifiers::CTRL,
        Modifiers::LCTRL,
        Modifiers::RCTRL,
        Modifiers::ALT,
        Modifiers::LALT,
        Modifiers::RALT,
    ] {
        assert!(matches!(
            config.find_keybind(find_key('s'), mods),
            Some(Command::Window(Operation::Stack(Side::West)))
        ));
    }

    for mods in [Modifiers::ALT, Modifiers::LALT, Modifiers::RALT] {
        assert!(matches!(
            config.find_keybind(find_key('d'), mods),
            Some(Command::Window(Operation::Resize(ResizeDirection::Shrink)))
        ));
    }

    let props = config.find_window_properties(
        "picture in picture",
        "com.something.apple",
        None,
        None,
        None,
    );
    assert_eq!(props[0].floating, Some(true));
    assert_eq!(props[0].index, Some(1));

    assert!(matches!(
        config.find_keybind(find_key('x'), Modifiers::FN),
        Some(Command::Window(Operation::Snap))
    ));

    let defaults = Config::default();
    assert_eq!(defaults.swipe_sensitivity(), 0.35);
    assert_eq!(defaults.swipe_deceleration(), 4.0);
}

#[test]
fn test_config_parsing_absolute_virtual_workspace_bindings() {
    let input = r#"
[options]

[bindings]
window_virtualnum_3 = "cmd + alt - 3"
window_virtualsendnum_3 = "cmd + alt + shift - 3"
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("Failed to parse config"),
        )),
        reload_generation: Arc::new(AtomicU64::new(0)),
    };
    let find_key = |k| {
        virtual_keycode()
            .find_map(|(s, v)| (format!("{k}") == *s).then_some(*v))
            .unwrap()
    };
    let keycode = find_key('3');
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::CMD | Modifiers::ALT),
        Some(Command::Window(Operation::VirtualNumber(2)))
    ));
    assert!(matches!(
        config.find_keybind(keycode, Modifiers::CMD | Modifiers::ALT | Modifiers::SHIFT),
        Some(Command::Window(Operation::VirtualMoveNumber(
            2,
            MoveFocus::Stay
        )))
    ));
}

/// `window_fullwidth`, the binding older configs use, and `window_maximize`
/// both bind the maximize toggle.
#[test]
fn test_config_parsing_maximize_bindings() {
    let input = r#"
[bindings]
window_fullwidth = "ctrl+alt-f"
window_maximize = "ctrl+alt-m"
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("Failed to parse config"),
        )),
        reload_generation: Arc::new(AtomicU64::new(0)),
    };
    let bound = |name: &str| {
        let keycode = keycode_for_key_name(name, &virtual_keys).unwrap();
        config.find_keybind(keycode, Modifiers::CTRL | Modifiers::ALT)
    };
    let maximize = parse_command(&["window", "maximize"]).ok();
    assert!(maximize.is_some(), "window maximize parses");
    assert_eq!(bound("f"), maximize, "window_fullwidth");
    assert_eq!(bound("m"), maximize, "window_maximize");
}

#[test]
fn test_config_parsing_drops_binding_with_unknown_key() {
    let input = r#"
[bindings]
window_focus_west = ["ctrl+alt-lefarrow", "ctrl+alt-h"]
window_focus_east = "ctrl+alt-rigtharrow"
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("an unknown key must not reject the whole file"),
        )),
        reload_generation: Arc::new(AtomicU64::new(0)),
    };
    let keycode = |name: &str| keycode_for_key_name(name, &virtual_keys).unwrap();
    let chord = Modifiers::CTRL | Modifiers::ALT;

    assert_eq!(
        config.find_keybind(keycode("a"), chord),
        None,
        "a mistyped key name must not bind the A key, whose keycode is 0"
    );
    assert_eq!(
        config.find_keybind(keycode("h"), chord),
        Some(Command::Window(Operation::Focus(
            crate::commands::Direction::West
        ))),
        "the binding's valid chords must still work"
    );
}

#[test]
fn test_config_parsing_drops_binding_with_unknown_command() {
    let input = r#"
[bindings]
window_nonexistent_command = "ctrl+alt-p"
window_focus_west = "ctrl+alt-h"
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("an unknown command must not reject the whole file"),
        )),
        reload_generation: Arc::new(AtomicU64::new(0)),
    };
    let keycode = |name: &str| keycode_for_key_name(name, &virtual_keys).unwrap();
    let chord = Modifiers::LCTRL | Modifiers::LALT;

    assert_eq!(
        config.find_keybind(keycode("p"), chord),
        None,
        "an unknown command binding must be skipped"
    );
    assert_eq!(
        config.find_keybind(keycode("h"), chord),
        Some(Command::Window(Operation::Focus(
            crate::commands::Direction::West
        ))),
        "valid bindings in the same table must still load"
    );

    for invalid_chord in ["hyper-p", "ctrl+alt-h-extra"] {
        let invalid = format!("[bindings]\nwindow_nonexistent_command = \"{invalid_chord}\"\n");
        assert!(
            InnerConfig::parse_config_with_virtual_keys(&invalid, &virtual_keys).is_err(),
            "invalid chord syntax '{invalid_chord}' must still reject the file even on an unknown command"
        );
    }
}

#[test]
fn test_digit_names_bind_the_top_row_when_only_the_keypad_types_digits() {
    // AZERTY's top row types these characters without Shift.
    let azerty = [
        (0x12, "&"),
        (0x13, "é"),
        (0x14, "\""),
        (0x15, "'"),
        (0x16, "§"),
        (0x17, "("),
        (0x19, "ç"),
        (0x1a, "è"),
        (0x1c, "!"),
        (0x1d, "à"),
        (0x43, "*"),
        (0x52, "0"),
        (0x53, "1"),
        (0x54, "2"),
        (0x55, "3"),
        (0x56, "4"),
        (0x57, "5"),
        (0x58, "6"),
        (0x59, "7"),
        (0x5b, "8"),
        (0x5c, "9"),
    ];
    let virtual_keys = test_virtual_keymap()
        .into_iter()
        .map(
            |(name, code)| match azerty.iter().find(|(c, _)| *c == code) {
                Some((_, character)) => ((*character).to_string(), code),
                None => (name, code),
            },
        )
        .collect::<Vec<_>>();
    let keycode = |name: &str| keycode_for_key_name(name, &virtual_keys);

    for (digit, top_row) in [
        ("1", 0x12),
        ("2", 0x13),
        ("3", 0x14),
        ("4", 0x15),
        ("5", 0x17),
        ("6", 0x16),
        ("7", 0x1a),
        ("8", 0x1c),
        ("9", 0x19),
        ("0", 0x1d),
    ] {
        assert_eq!(
            keycode(digit),
            Some(top_row),
            "{digit} must bind the top-row key"
        );
    }
    assert_eq!(keycode("&"), Some(0x12));
    assert_eq!(
        keycode("keypad1"),
        Some(0x53),
        "keypad names must still bind the keypad"
    );
    assert_eq!(
        keycode("*"),
        Some(0x43),
        "a character that only a keypad key types must still bind that key"
    );
}

#[test]
fn test_config_parsing_stack_bindings() {
    let input = r#"
[options]

[bindings]
window_stack = "alt - 1"
window_stack_west = "alt - 2"
window_stack_east = "alt - 3"
window_unstack = "alt - 4"
window_unstack_east = "alt - 5"
window_unstack_west = "alt - 6"
"#;
    let virtual_keys = test_virtual_keymap();
    let config = Config {
        inner: Arc::new(ArcSwap::from_pointee(
            InnerConfig::parse_config_with_virtual_keys(input, &virtual_keys)
                .expect("Failed to parse config"),
        )),
        reload_generation: Arc::new(AtomicU64::new(0)),
    };
    let bound = |key: char| {
        let keycode = virtual_keycode()
            .find_map(|(s, v)| (format!("{key}") == *s).then_some(*v))
            .unwrap();
        config.find_keybind(keycode, Modifiers::ALT)
    };
    let expected = [
        ('1', Operation::Stack(Side::West)),
        ('2', Operation::Stack(Side::West)),
        ('3', Operation::Stack(Side::East)),
        ('4', Operation::Unstack(Side::East)),
        ('5', Operation::Unstack(Side::East)),
        ('6', Operation::Unstack(Side::West)),
    ];
    for (key, operation) in expected {
        assert_eq!(bound(key), Some(Command::Window(operation)), "alt - {key}");
    }
}

#[test]
fn test_parse_resize_commands() {
    assert!(matches!(
        parse_command(&["window", "resize"]).unwrap(),
        Command::Window(Operation::Resize(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "grow"]).unwrap(),
        Command::Window(Operation::Resize(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "resize", "shrink"]).unwrap(),
        Command::Window(Operation::Resize(ResizeDirection::Shrink))
    ));
    assert!(matches!(
        parse_command(&["window", "shrink"]).unwrap(),
        Command::Window(Operation::Resize(ResizeDirection::Shrink))
    ));
}

#[test]
fn test_parse_vertical_resize_commands() {
    assert!(matches!(
        parse_command(&["window", "vertical"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "vertical", "resize"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "vertical", "grow"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse_command(&["window", "vertical", "shrink"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Shrink))
    ));
    assert!(matches!(
        parse_command(&["window", "vertical", "resize", "shrink"]).unwrap(),
        Command::Window(Operation::ResizeVertical(ResizeDirection::Shrink))
    ));
    assert!(parse_command(&["window", "vertical", "wider"]).is_err());
}

#[test]
fn test_parse_restart_command() {
    assert!(matches!(
        parse_command(&["restart"]).unwrap(),
        Command::Restart
    ));
}

#[test]
fn test_parse_absolute_virtual_workspace_commands() {
    assert!(matches!(
        parse_command(&["window", "virtualnum", "3"]).unwrap(),
        Command::Window(Operation::VirtualNumber(2))
    ));
    assert!(parse_command(&["workspace", "virtual", "3"]).is_err());
    assert!(matches!(
        parse_command(&["window", "virtualmove", "3"]).unwrap(),
        Command::Window(Operation::VirtualMoveNumber(2, MoveFocus::Follow))
    ));
    assert!(matches!(
        parse_command(&["window", "virtualsend", "3"]).unwrap(),
        Command::Window(Operation::VirtualMoveNumber(2, MoveFocus::Stay))
    ));
    assert!(matches!(
        parse_command(&["window", "virtualmovenum", "3"]).unwrap(),
        Command::Window(Operation::VirtualMoveNumber(2, MoveFocus::Follow))
    ));
    assert!(matches!(
        parse_command(&["window", "virtualsendnum", "3"]).unwrap(),
        Command::Window(Operation::VirtualMoveNumber(2, MoveFocus::Stay))
    ));
    assert!(matches!(
        parse_command(&["window", "virtualadd"]).unwrap(),
        Command::Window(Operation::VirtualAdd)
    ));
}

#[test]
fn test_default_workspaces() {
    let base = "[options]\n[bindings]\n";
    let config = Config::try_from(base).unwrap();
    assert_eq!(config.default_workspaces(), 1);

    let config = Config::try_from(&*format!("default_workspaces = 4\n{base}")).unwrap();
    assert_eq!(config.default_workspaces(), 4);

    // Zero is clamped up to 1 (the physical space always exists).
    let config = Config::try_from(&*format!("default_workspaces = 0\n{base}")).unwrap();
    assert_eq!(config.default_workspaces(), 1);
}

#[test]
fn test_grid_ratios() {
    use regex::Regex;

    let make = |grid: Option<&str>| WindowParams {
        title: Regex::new(".*").unwrap(),
        bundle_id: None,
        role: None,
        subrole: None,
        identifier: None,
        floating: None,
        manage: None,
        index: None,
        vertical_padding: None,
        horizontal_padding: None,
        dont_focus: None,
        width: None,
        grid: grid.map(Into::into),
        border_radius: None,
        display: None,
        virtual_workspace: None,
        bindings_passthrough: vec![],
        parsed_passthrough: vec![],
    };

    // Standard 2x2 grid, cell (1,1), span 1x1 → bottom-right quarter.
    assert_eq!(
        make(Some("2:2:1:1:1:1")).grid_ratios(),
        Some((0.5, 0.5, 0.5, 0.5))
    );

    // 3x3 grid, cell (0,0), span 2x1 → top-left, 2/3 width, 1/3 height.
    assert_eq!(
        make(Some("3:3:0:0:2:1")).grid_ratios(),
        Some((0.0, 0.0, 2.0 / 3.0, 1.0 / 3.0))
    );

    // Full screen: 1x1 grid, cell (0,0), span 1x1.
    assert_eq!(
        make(Some("1:1:0:0:1:1")).grid_ratios(),
        Some((0.0, 0.0, 1.0, 1.0))
    );

    // Invalid: too few parts.
    assert_eq!(make(Some("2:2:1:1")).grid_ratios(), None);

    // Invalid: zero columns.
    assert_eq!(make(Some("0:2:0:0:1:1")).grid_ratios(), None);

    // No grid set.
    assert_eq!(make(None).grid_ratios(), None);
}

#[test]
fn test_parse_hex_color_valid() {
    assert_eq!(
        parse_hex_color("#89b4fa"),
        (
            f64::from(0x89) / 255.0,
            f64::from(0xb4) / 255.0,
            f64::from(0xfa) / 255.0
        )
    );
    assert_eq!(parse_hex_color("#000000"), (0.0, 0.0, 0.0));
    assert_eq!(parse_hex_color("#FFFFFF"), (1.0, 1.0, 1.0));
    assert_eq!(parse_hex_color("#FF0000"), (1.0, 0.0, 0.0));
}

#[test]
fn test_parse_hex_color_no_hash() {
    assert_eq!(
        parse_hex_color("89b4fa"),
        (
            f64::from(0x89) / 255.0,
            f64::from(0xb4) / 255.0,
            f64::from(0xfa) / 255.0
        )
    );
    assert_eq!(parse_hex_color("FF0000"), (1.0, 0.0, 0.0));
}

#[test]
fn test_parse_hex_color_invalid_length() {
    // Short strings fall back to white.
    assert_eq!(parse_hex_color("#FFF"), (1.0, 1.0, 1.0));
    assert_eq!(parse_hex_color(""), (1.0, 1.0, 1.0));
    assert_eq!(parse_hex_color("#FF"), (1.0, 1.0, 1.0));
}

#[test]
fn test_parse_hex_color_malformed_hex() {
    // Non-hex digits fall back to 255 per channel.
    assert_eq!(parse_hex_color("ZZZZZZ"), (1.0, 1.0, 1.0));
    assert_eq!(parse_hex_color("GG0000"), (1.0, 0.0, 0.0));
}

#[test]
fn test_border_color_night_fallback() {
    const RED: (f64, f64, f64) = (1.0, 0.0, 0.0);
    const GREEN: (f64, f64, f64) = (0.0, 1.0, 0.0);
    const BLUE: (f64, f64, f64) = (0.0, 0.0, 1.0);
    const WHITE: (f64, f64, f64) = (1.0, 1.0, 1.0);
    let cases = [
        ("color = '#FF0000'\ncolor_night = '#00FF00'", "", RED, GREEN),
        ("color = '#FF0000'", "border_color = '#0000FF'", RED, RED),
        (
            "color_night = '#00FF00'",
            "border_color = '#0000FF'",
            BLUE,
            GREEN,
        ),
        ("color_night = '#00FF00'", "", WHITE, GREEN),
        ("", "border_color = '#0000FF'", BLUE, BLUE),
        ("", "", WHITE, WHITE),
    ];
    for (border, legacy, light, dark) in cases {
        let config = Config::try_from(&*format!(
            "[options]\n{legacy}\n[bindings]\n[decorations.active.border]\n{border}"
        ))
        .unwrap();
        assert_eq!(
            config.border_color(false),
            light,
            "light: {border} {legacy}"
        );
        assert_eq!(config.border_color(true), dark, "dark: {border} {legacy}");
    }
}

#[test]
fn test_config_defaults() {
    let config = Config::default();
    assert_eq!(config.dim_inactive_opacity(), 0.0);
    assert_eq!(config.dim_inactive_color(), (0.0, 0.0, 0.0));
    assert!(!config.border_active_window());
    assert_eq!(config.border_color(false), (1.0, 1.0, 1.0));
    assert_eq!(config.border_color(true), (1.0, 1.0, 1.0));
    assert_eq!(config.border_opacity(), 1.0);
    assert_eq!(config.border_width(), 2.0);
    // Automatic radius detection is enabled on macOS 26 and newer; earlier
    // releases use the fixed-radius fallback.
    let expected_radius = if macos_major_version() >= 26 {
        BorderRadiusOption::Auto
    } else {
        BorderRadiusOption::Value(10.0)
    };
    assert_eq!(config.border_radius(), expected_radius);
    assert_eq!(config.menubar_height(), None);
    assert!(config.menubar_enabled());
}

#[test]
fn test_menubar_enabled_is_independent_of_workspace_indicator() {
    for menu_options in [
        "",
        "[decorations.menu]\n",
        "[decorations.menu]\nenabled = true",
    ] {
        let config = Config::try_from(
            format!(
                "[options]\n[bindings]\n[decorations]\nworkspace_menu_status = false\n{menu_options}"
            )
            .as_str(),
        )
        .expect("config should parse");
        assert!(config.menubar_enabled());
        assert!(!config.workspace_menu_status());
    }

    let config = Config::try_from("[options]\n[bindings]\n[decorations.menu]\nenabled = false")
        .expect("config should parse");
    assert!(!config.menubar_enabled());
    assert!(config.workspace_menu_status());
}

#[test]
fn test_first_launch_creates_parseable_config_without_overwriting_it() {
    let unique = format!(
        "paneru-first-launch-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let directory = std::env::temp_dir().join(unique);
    let path = directory.join("paneru.toml");

    assert!(create_configuration_file_at(&path).unwrap());
    Config::new(&path).expect("generated configuration should parse");

    let custom = "[options]\nauto_center = false\n\n[bindings]\n";
    std::fs::write(&path, custom).unwrap();
    assert!(!create_configuration_file_at(&path).unwrap());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);

    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn defaults_config_matches_the_generated_stub() {
    let stub = InnerConfig::new(DEFAULT_CONFIGURATION).expect("the stub should parse");
    let defaults = Config::defaults().expect("defaults should always build");
    assert_eq!(
        format!("{stub:?}"),
        format!("{:?}", defaults.inner.load()),
        "a missing TOML should behave exactly like the generated stub"
    );
}

#[test]
fn test_window_rules_manage() {
    let input = r#"
[options]

[bindings]

[windows.btt_main]
bundle_id = "com.hegenberg.BetterTouchTool"
title = "BetterTouchTool"
manage = true

[windows.btt_floating]
bundle_id = "com.hegenberg.BetterTouchTool"
title = "Screenshot.*"
floating = true
"#;
    let config = Config::try_from(input).expect("config should parse");

    // Main window should match the manage rule.
    let props = config.find_window_properties(
        "BetterTouchTool",
        "com.hegenberg.BetterTouchTool",
        None,
        None,
        None,
    );
    assert_eq!(props.len(), 1);
    assert_eq!(props[0].manage, Some(true));

    // Screenshot window matches the floating rule.
    let props = config.find_window_properties(
        "Screenshot 1",
        "com.hegenberg.BetterTouchTool",
        None,
        None,
        None,
    );
    assert_eq!(props.len(), 1);
    assert_eq!(props[0].floating, Some(true));
}

#[test]
fn test_window_rules_match_role_and_subrole() {
    let input = r#"
[options]

[bindings]

[windows.dialogs]
title = ".*"
subrole = "AXDialog"
floating = true

[windows.sheets]
title = ".*"
role = "AXSheet"
index = 3

[windows.app_standard]
bundle_id = "com.example.app"
title = ".*"
role = "AXWindow"
subrole = "AXStandardWindow"
width = 0.5

[windows.plain]
bundle_id = "com.example.plain"
title = ".*"
dont_focus = true
"#;
    let config = Config::try_from(input).expect("config should parse");
    let matched = |title, bundle_id, role, subrole| {
        let mut names = config
            .find_window_properties(title, bundle_id, role, subrole, None)
            .iter()
            .map(|params| {
                if params.floating == Some(true) {
                    "dialogs"
                } else if params.index == Some(3) {
                    "sheets"
                } else if matches!(params.width, Some(InitialWindowWidth::Ratio(0.5))) {
                    "app_standard"
                } else {
                    "plain"
                }
            })
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    };

    // A subrole-only rule matches any app's dialog, and nothing else.
    assert_eq!(
        matched("Save", "com.other", Some("AXWindow"), Some("AXDialog")),
        vec!["dialogs"]
    );
    assert_eq!(
        matched(
            "Main",
            "com.other",
            Some("AXWindow"),
            Some("AXStandardWindow")
        ),
        Vec::<&str>::new()
    );
    // A rule's subrole never matches a window that reports none.
    assert_eq!(
        matched("Save", "com.other", Some("AXWindow"), None),
        Vec::<&str>::new()
    );

    // A role-only rule: the role must match.
    assert_eq!(
        matched("Sheet", "com.other", Some("AXSheet"), None),
        vec!["sheets"]
    );
    assert_eq!(
        matched("Sheet", "com.other", None, None),
        Vec::<&str>::new()
    );

    // Role and subrole together: both must match, alongside bundle_id.
    assert_eq!(
        matched(
            "Main",
            "com.example.app",
            Some("AXWindow"),
            Some("AXStandardWindow")
        ),
        vec!["app_standard"]
    );
    assert_eq!(
        matched(
            "Save",
            "com.example.app",
            Some("AXWindow"),
            Some("AXDialog")
        ),
        vec!["dialogs"],
        "app_standard's subrole excludes the app's dialog"
    );

    // A rule without role/subrole matches as before, whatever the window reports.
    assert_eq!(
        matched("Main", "com.example.plain", None, None),
        vec!["plain"]
    );
    assert_eq!(
        matched(
            "Save",
            "com.example.plain",
            Some("AXWindow"),
            Some("AXDialog")
        ),
        vec!["dialogs", "plain"]
    );
}

#[test]
fn test_restore_config_defaults() {
    let config = Config::try_from("[options]\n\n[bindings]\n").expect("config should parse");

    assert!(config.restore_enabled());
    assert_eq!(config.restore_startup_grace(), Duration::from_secs(2));
    assert_eq!(
        config.restore_missing_windows(),
        MissingWindowBehavior::Ignore
    );
}

#[test]
fn test_restore_config_explicit_values() {
    let config = Config::try_from(
        r#"
[options]

[restore]
enabled = false
startup_grace_ms = 750
missing_windows = "ignore"

[bindings]
"#,
    )
    .expect("config should parse");

    assert!(!config.restore_enabled());
    assert_eq!(config.restore_startup_grace(), Duration::from_millis(750));
    assert_eq!(
        config.restore_missing_windows(),
        MissingWindowBehavior::Ignore
    );
}

#[test]
fn test_restore_config_rejects_unsupported_missing_window_policy() {
    let err = Config::try_from(
        r#"
[options]

[restore]
missing_windows = "reserve"

[bindings]
"#,
    )
    .expect_err("unsupported restore missing-window policy should fail");

    assert!(err.to_string().contains("unknown variant"));
}

#[test]
fn test_static_virtual_key_names_can_be_bound() {
    let config = Config::try_from(
        r#"
[options]

[bindings]
window_grow = "alt - minus"
"#,
    )
    .unwrap();
    let minus_keycode = virtual_keycode()
        .find_map(|(key, code)| (*key == "minus").then_some(*code))
        .unwrap();

    assert!(matches!(
        config.find_keybind(minus_keycode, Modifiers::ALT),
        Some(Command::Window(Operation::Resize(ResizeDirection::Grow)))
    ));
}

#[cfg(test)]
#[cfg(feature = "lua")]
mod lua_setup_tests {
    use std::num::NonZeroUsize;

    use super::*;
    use mlua::Lua;

    /// Runs a `paneru.setup`-style table (as a Lua chunk that returns it) through
    /// the same `config_from_lua` path `paneru.setup` uses.
    fn config_from_source(source: &str) -> Config {
        let lua = Lua::new();
        let value: mlua::Value = lua.load(source).eval().expect("lua chunk should evaluate");
        config_from_lua(&lua, value).expect("config_from_lua should succeed")
    }

    #[test]
    fn setup_table_populates_accessors() {
        let config = config_from_source(
            r"return {
                default_workspaces = 3,
                options = {
                    sliver_width = 9,
                    focus_follows_mouse = false,
                    preset_stack_heights = { 0.3, 0.7 },
                },
                padding = { top = 10, bottom = 4 },
            }",
        );
        assert_eq!(config.default_workspaces(), 3);
        assert_eq!(config.sliver_width(), 9);
        assert!(!config.focus_follows_mouse());
        assert_eq!(config.preset_stack_heights(), vec![0.3, 0.7]);
        let (top, _right, bottom, _left) = config.edge_padding();
        assert_eq!((top, bottom), (10, 4));
    }

    #[test]
    fn missing_options_and_bindings_are_ok() {
        // Regression guard for the `#[serde(default)]` fix: a table that omits
        // `options` and `bindings` must still deserialize.
        let config = config_from_source(r"return { padding = { top = 4 } }");
        assert_eq!(config.default_workspaces(), 1);
        assert_eq!(config.edge_padding().0, 4);
    }

    #[test]
    fn window_rule_passthrough_is_resolved() {
        let config = config_from_source(
            r#"return {
                windows = { term = { title = "kitty", bindings_passthrough = { "ctrl+alt-h" } } },
            }"#,
        );
        let rules = config.find_window_properties("kitty", "", None, None, None);
        assert_eq!(rules.len(), 1);
        assert!(
            !rules[0].passthrough_keys().is_empty(),
            "passthrough chords should resolve to keycodes"
        );
    }

    #[test]
    fn setup_table_sets_the_stack_limit() {
        let limit = |value: &str| {
            config_from_source(&format!(
                "return {{ options = {{ stack_limit = {value} }} }}"
            ))
            .stack_limit()
        };
        assert_eq!(limit("3"), StackLimit::Count(NonZeroUsize::new(3).unwrap()));
        assert_eq!(limit("\"fit\""), StackLimit::Fit);

        let lua = Lua::new();
        let zero = lua
            .load("return { options = { stack_limit = 0 } }")
            .eval()
            .expect("lua chunk should evaluate");
        assert!(config_from_lua(&lua, zero).is_err());
    }

    #[test]
    fn setup_table_sets_stack_layout() {
        let layout = |value: &str| {
            config_from_source(&format!(
                "return {{ options = {{ stack_layout = {value} }} }}"
            ))
            .stack_layout()
        };
        assert_eq!(layout("\"split\""), StackLayout::Split);
        assert_eq!(layout("\"full_height\""), StackLayout::FullHeight);

        let lua = Lua::new();
        let invalid = lua
            .load("return { options = { stack_layout = \"tabbed\" } }")
            .eval()
            .expect("lua chunk should evaluate");
        assert!(config_from_lua(&lua, invalid).is_err());
    }

    #[test]
    fn setup_table_sets_auto_center_modes() {
        let mode = |value: &str| {
            config_from_source(&format!(
                "return {{ options = {{ auto_center = {value} }} }}"
            ))
            .auto_center_mode()
        };
        assert_eq!(mode("false"), AutoCenter::Off);
        assert_eq!(mode("\"wide\""), AutoCenter::Wide);
        assert_eq!(mode("true"), AutoCenter::Always);

        let lua = Lua::new();
        let invalid = lua
            .load("return { options = { auto_center = \"never\" } }")
            .eval()
            .expect("lua chunk should evaluate");
        assert!(config_from_lua(&lua, invalid).is_err());
    }

    #[test]
    fn window_rule_role_and_subrole_are_matched() {
        let config = config_from_source(
            r#"return {
                windows = {
                    dialogs = { title = ".*", subrole = "AXDialog", floating = true },
                    sheets = { title = ".*", role = "AXSheet", index = 2 },
                },
            }"#,
        );

        let rules =
            config.find_window_properties("Save", "", Some("AXWindow"), Some("AXDialog"), None);
        assert_eq!(rules.len(), 1, "only the subrole rule matches a dialog");
        assert_eq!(rules[0].floating, Some(true));

        let rules = config.find_window_properties("Sheet", "", Some("AXSheet"), None, None);
        assert_eq!(rules.len(), 1, "only the role rule matches a sheet");
        assert_eq!(rules[0].index, Some(2));

        assert!(
            config
                .find_window_properties(
                    "Main",
                    "",
                    Some("AXWindow"),
                    Some("AXStandardWindow"),
                    None,
                )
                .is_empty(),
            "neither rule matches a standard window"
        );
    }

    #[test]
    fn setup_table_sets_virtual_workspace() {
        for (value, expected) in [
            ("1", Some(1)),
            ("16", Some(16)),
            ("17", None),
            ("0", None),
            ("-1", None),
            ("2.5", None),
            ("nil", None),
            ("\"2\"", None),
            ("true", None),
            ("{ 2 }", None),
        ] {
            let config = config_from_source(&format!(
                r#"return {{
                    windows = {{
                        rule = {{ title = ".*", index = 3, virtual_workspace = {value} }},
                    }},
                }}"#
            ));
            let rules = config.find_window_properties("Window", "", None, None, None);
            assert_eq!(rules[0].virtual_workspace, expected, "{value}");
            assert_eq!(rules[0].index, Some(3), "{value}");
        }
    }

    #[test]
    fn non_table_argument_is_rejected() {
        let lua = Lua::new();
        assert!(config_from_lua(&lua, mlua::Value::Integer(3)).is_err());
    }
}

#[test]
fn test_window_rules_match_identifier_and_precedence() {
    let input = r#"
[windows.global_gaps]
title = ".*"
horizontal_padding = 4

[windows.app_wide]
bundle_id = "com.example.editor"
title = ".*"
floating = true
dont_focus = true

[windows.preview_kind]
bundle_id = "com.example.editor"
identifier = "preview-panel"
title = ".*"
floating = false
"#;
    let config = Config::try_from(input).expect("config should parse");

    // Narrower identifier rule wins for `floating` (false), while falling back
    // to the app-wide rule for `dont_focus` (true) and global rule for padding.
    let preview = config.find_window_properties(
        "Preview — Draft.md",
        "com.example.editor",
        Some("AXWindow"),
        Some("AXStandardWindow"),
        Some("preview-panel"),
    );
    assert_eq!(preview.len(), 3);
    assert_eq!(preview.iter().find_map(|p| p.floating), Some(false));
    assert_eq!(preview.iter().find_map(|p| p.dont_focus), Some(true));
    assert_eq!(preview.iter().find_map(|p| p.horizontal_padding), Some(4));

    // A document window without the preview identifier misses the narrower rule
    // and gets the app-wide floating = true rule.
    let doc = config.find_window_properties(
        "Draft.md",
        "com.example.editor",
        Some("AXWindow"),
        Some("AXStandardWindow"),
        Some("document-window"),
    );
    assert_eq!(doc.len(), 2);
    assert_eq!(doc.iter().find_map(|p| p.floating), Some(true));

    // A window with no identifier never matches a rule that requires one.
    let no_id = config.find_window_properties(
        "Untitled",
        "com.example.editor",
        Some("AXWindow"),
        Some("AXStandardWindow"),
        None,
    );
    assert_eq!(no_id.len(), 2);
    assert_eq!(no_id.iter().find_map(|p| p.floating), Some(true));
}

#[test]
fn test_window_rules_equal_specificity_uses_config_order() {
    let input = r#"
[windows.first_rule]
bundle_id = "com.example.app"
title = "Preview"
floating = true

[windows.second_rule]
bundle_id = "com.example.app"
subrole = "AXDialog"
title = ".*"
floating = false
dont_focus = true
"#;
    let config = Config::try_from(input).expect("config should parse");
    // Both rules have specificity 2 (bundle_id + one window-kind matcher).
    // `first_rule` appears earlier so its `floating = true` wins; `second_rule`
    // still supplies `dont_focus = true` because `first_rule` left it unset.
    let props = config.find_window_properties(
        "Preview",
        "com.example.app",
        Some("AXWindow"),
        Some("AXDialog"),
        None,
    );
    assert_eq!(props.len(), 2);
    assert_eq!(props.iter().find_map(|p| p.floating), Some(true));
    assert_eq!(props.iter().find_map(|p| p.dont_focus), Some(true));

    // Reversing their order flips the tie-breaker.
    let reversed = r#"
[windows.second_rule]
bundle_id = "com.example.app"
subrole = "AXDialog"
title = ".*"
floating = false
dont_focus = true

[windows.first_rule]
bundle_id = "com.example.app"
title = "Preview"
floating = true
"#;
    let config = Config::try_from(reversed).expect("config should parse");
    let props = config.find_window_properties(
        "Preview",
        "com.example.app",
        Some("AXWindow"),
        Some("AXDialog"),
        None,
    );
    assert_eq!(props.iter().find_map(|p| p.floating), Some(false));
    assert_eq!(props.iter().find_map(|p| p.dont_focus), Some(true));
}

#[test]
fn menubar_visibility_defaults_to_shown_and_can_be_turned_off() {
    let shown = Config::try_from("").expect("an empty config parses");
    assert!(shown.menubar_visible());
    let hidden =
        Config::try_from("[decorations.menu]\nvisible = false\n").expect("the menu config parses");
    assert!(!hidden.menubar_visible());
}

#[test]
fn an_explicit_configuration_path_is_used_only_when_not_empty() {
    assert_eq!(explicit_configuration_path(None), None);
    assert_eq!(explicit_configuration_path(Some("".into())), None);
    assert_eq!(
        explicit_configuration_path(Some("/tmp/miri/config.toml".into())),
        Some(PathBuf::from("/tmp/miri/config.toml"))
    );
}

#[test]
fn a_missing_explicit_configuration_is_created_at_that_path() {
    let directory = std::env::temp_dir().join(format!("paneru-explicit-{}", std::process::id()));
    let path = directory.join("nested").join("config.toml");
    let _ = std::fs::remove_dir_all(&directory);
    assert!(create_configuration_file_at(&path).expect("the file is created"));
    assert_eq!(
        std::fs::read_to_string(&path).expect("the file is readable"),
        DEFAULT_CONFIGURATION
    );
    assert!(!create_configuration_file_at(&path).expect("an existing file is kept"));
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn gesture_paging_defaults_and_overrides_are_resolved() {
    let defaults = Config::default();
    assert!(!defaults.swipe_gesture_paging());
    assert_eq!(defaults.swipe_gesture_page_distance_cm(), 2.0);
    assert!(defaults.swipe_gesture_haptics());

    let enabled = Config::try_from(
        "[swipe.gesture]\npaging = true\npage_distance_cm = 3.5\nhaptics = false\n",
    )
    .unwrap();
    assert!(enabled.swipe_gesture_paging());
    assert_eq!(enabled.swipe_gesture_page_distance_cm(), 3.5);
    assert!(!enabled.swipe_gesture_haptics());

    let disabled = Config::try_from("[swipe.gesture]\npaging = false\nhaptics = true\n").unwrap();
    assert!(!disabled.swipe_gesture_paging());
    assert!(disabled.swipe_gesture_haptics());
}

#[test]
fn gesture_target_defaults_to_the_pointer_and_rejects_unknown_values() {
    assert_eq!(
        Config::default().swipe_gesture_target(),
        SwipeTarget::Pointer
    );
    for (value, target) in [
        ("pointer", SwipeTarget::Pointer),
        ("focused", SwipeTarget::Focused),
    ] {
        let source = format!("[swipe.gesture]\ntarget = \"{value}\"\n");
        assert_eq!(
            Config::try_from(source.as_str())
                .unwrap()
                .swipe_gesture_target(),
            target
        );
    }
    assert!(Config::try_from("[swipe.gesture]\ntarget = \"display\"\n").is_err());
}

#[test]
fn gesture_page_distance_rejects_nonpositive_and_nonfinite_values() {
    for value in ["0", "-1", "nan", "inf", "-inf"] {
        let source = format!("[swipe.gesture]\npage_distance_cm = {value}\n");
        assert!(
            Config::try_from(source.as_str()).is_err(),
            "accepted {value}"
        );
    }
}

#[test]
fn new_window_width_reads_a_ratio_above_zero_and_up_to_one() {
    let width = |value: &str| {
        Config::try_from(format!("[options]\nnew_window_width = {value}\n").as_str())
            .unwrap()
            .new_window_width()
    };
    assert_eq!(Config::default().new_window_width(), None);
    assert_eq!(width("0.5"), Some(0.5));
    assert_eq!(width("1"), Some(1.0));
    for value in ["0", "-0.5", "1.5", "nan", "inf"] {
        assert_eq!(width(value), None, "accepted {value}");
    }
}

#[test]
fn display_layout_policy_reads_restore_keep_or_rules() {
    let policy = |value: &str| {
        Config::try_from(format!("[options]\ndisplay_layout_policy = {value}\n").as_str())
            .map(|config| config.display_layout_policy())
    };
    assert_eq!(
        Config::default().display_layout_policy(),
        DisplayLayoutPolicy::Restore
    );
    assert_eq!(policy("\"restore\"").unwrap(), DisplayLayoutPolicy::Restore);
    assert_eq!(policy("\"keep\"").unwrap(), DisplayLayoutPolicy::Keep);
    assert_eq!(policy("\"rules\"").unwrap(), DisplayLayoutPolicy::Rules);
    assert!(policy("\"forget\"").is_err());
    assert!(policy("1").is_err());
}

#[test]
fn portable_display_transfer_is_off_unless_set() {
    let transfer = |value: &str| {
        Config::try_from(format!("[options]\nportable_display_transfer = {value}\n").as_str())
            .unwrap()
            .portable_display_transfer()
    };
    assert!(!Config::default().portable_display_transfer());
    assert!(transfer("true"));
    assert!(!transfer("false"));
}

#[test]
fn window_rule_display_names_a_kind_or_a_display() {
    let target = |value: &str| {
        Config::try_from(format!("[windows.rule]\ntitle = \".*\"\ndisplay = {value}\n").as_str())
            .map(|config| {
                config.find_window_properties("Window", "", None, None, None)[0]
                    .display
                    .clone()
            })
    };
    for (value, expected) in [
        ("\"built-in\"", DisplayTarget::BuiltIn),
        ("\"Builtin\"", DisplayTarget::BuiltIn),
        ("\"external\"", DisplayTarget::External),
        ("\"main\"", DisplayTarget::Main),
        ("\"PRIMARY\"", DisplayTarget::Main),
        (
            "\" DELL U2720Q \"",
            DisplayTarget::Named("DELL U2720Q".into()),
        ),
        (
            "\"37D8832A-2D66-02CA-B9F7-8F30A301B230\"",
            DisplayTarget::Named("37D8832A-2D66-02CA-B9F7-8F30A301B230".into()),
        ),
    ] {
        assert_eq!(target(value).unwrap(), Some(expected), "{value}");
    }
    assert!(target("\"\"").is_err());
    assert!(target("\"   \"").is_err());
    let unset = Config::try_from("[windows.rule]\ntitle = \".*\"\n").unwrap();
    assert_eq!(
        unset.find_window_properties("Window", "", None, None, None)[0].display,
        None
    );
}

/// A value that is no desktop leaves the file and the rest of its rule valid.
#[test]
fn a_window_rule_names_a_desktop_from_1_to_16() {
    for (value, expected) in [
        ("1", Some(1)),
        ("2", Some(2)),
        ("16", Some(16)),
        ("17", None),
        ("0", None),
        ("-1", None),
        ("4294967298", None),
        ("9223372036854775807", None),
        ("2.0", None),
        ("2.5", None),
        ("nan", None),
        ("true", None),
        ("\"2\"", None),
        ("[2]", None),
        ("{ number = 2 }", None),
    ] {
        let rule = "[windows.rule]\ntitle = \".*\"\nindex = 3\n";
        let config = Config::try_from(format!("{rule}virtual_workspace = {value}\n").as_str());
        let config = config.unwrap_or_else(|err| panic!("{value}: {err}"));
        let rules = config.find_window_properties("Window", "", None, None, None);
        assert_eq!(rules[0].virtual_workspace, expected, "{value}");
        assert_eq!(rules[0].index, Some(3), "{value}");
    }
}

#[test]
fn test_window_params_targets_window_kind() {
    let parse_first = |toml: &str| {
        Config::try_from(toml)
            .expect("config should parse")
            .inner()
            .windows
            .as_ref()
            .expect("windows table present")[0]
            .1
            .clone()
    };

    for title in [".*", "^.*$", ""] {
        let global = parse_first(&format!("[windows.rule]\ntitle = \"{title}\"\n"));
        assert!(!global.targets_window_kind(), "global {title:?}");
        assert_eq!(global.specificity(), 0, "global {title:?}");

        let app_wide = parse_first(&format!(
            "[windows.rule]\nbundle_id = \"notion.id\"\ntitle = \"{title}\"\n"
        ));
        assert!(!app_wide.targets_window_kind(), "app-wide {title:?}");
        assert_eq!(app_wide.specificity(), 1, "app-wide {title:?}");
    }

    let by_identifier = parse_first(
        "[windows.rule]\nbundle_id = \"notion.id\"\nidentifier = \"fixed-panel\"\ntitle = \".*\"\n",
    );
    assert!(by_identifier.targets_window_kind());
    assert_eq!(by_identifier.specificity(), 2);

    let by_role = parse_first("[windows.rule]\nrole = \"AXWindow\"\ntitle = \".*\"\n");
    assert!(by_role.targets_window_kind());
    assert_eq!(by_role.specificity(), 1);

    let by_subrole = parse_first(
        "[windows.rule]\nbundle_id = \"com.example.tools\"\nsubrole = \"AXFloatingWindow\"\ntitle = \".*\"\n",
    );
    assert!(by_subrole.targets_window_kind());
    assert_eq!(by_subrole.specificity(), 2);

    let by_exact_title = parse_first(
        "[windows.rule]\nbundle_id = \"com.example.tools\"\ntitle = \"^Fixed Tool$\"\n",
    );
    assert!(by_exact_title.targets_window_kind());
    assert_eq!(by_exact_title.specificity(), 2);

    let by_partial_title = parse_first("[windows.rule]\ntitle = \"Preview\"\n");
    assert!(by_partial_title.targets_window_kind());
    assert_eq!(by_partial_title.specificity(), 1);
}

#[test]
fn non_finite_numeric_options_and_unsorted_presets_are_sanitized() {
    let config = Config::try_from(
        r"
[options]
animation_speed = nan
sliver_height = nan
window_hidden_ratio = nan
border_opacity = nan
border_width = inf
border_radius = inf
dim_inactive_windows = nan
dim_inactive_color = '#000000'
preset_column_widths = [0.75, nan, -0.5, 0.0, inf, 0.25, 0.5, 0.5]
preset_stack_heights = [0.8, nan, 0.2, 0.5, 0.2]

[swipe]
sensitivity = nan
deceleration = nan
",
    )
    .expect("TOML 1.1 accepts nan/inf floats");

    assert!(!config.has_animation_speed());
    assert!(config.animation_speed().is_finite() && config.animation_speed() > 0.0);
    assert!(!crate::ecs::ease::animates(crate::ecs::ease::duration(
        &config
    )));
    assert_eq!(config.sliver_height(), 1.0);
    assert_eq!(config.window_hidden_ratio(), 0.0);
    assert_eq!(config.border_opacity(), 1.0);
    assert_eq!(config.border_width(), 2.0);
    assert_eq!(config.border_radius(), BorderRadiusOption::Value(10.0));
    assert_eq!(config.dim_inactive_opacity(), 0.0);
    assert_eq!(config.swipe_sensitivity(), 0.35);
    assert_eq!(config.swipe_deceleration(), 4.0);
    assert_eq!(config.preset_column_widths(), vec![0.25, 0.5, 0.75]);
    assert_eq!(config.preset_stack_heights(), vec![0.2, 0.5, 0.8]);

    let zero_speed = Config::try_from("[options]\nanimation_speed = 0.0\n").unwrap();
    assert!(!zero_speed.has_animation_speed());
    assert!(!crate::ecs::ease::animates(crate::ecs::ease::duration(
        &zero_speed
    )));
}

#[test]
fn auto_center_parses_bool_wide_and_rejects_invalid() {
    let default_cfg = Config::try_from("[options]\n").unwrap();
    assert_eq!(default_cfg.auto_center_mode(), AutoCenter::Off);

    let off = Config::try_from("[options]\nauto_center = false\n").unwrap();
    assert_eq!(off.auto_center_mode(), AutoCenter::Off);

    let wide = Config::try_from("[options]\nauto_center = \"wide\"\n").unwrap();
    assert_eq!(wide.auto_center_mode(), AutoCenter::Wide);

    let always = Config::try_from("[options]\nauto_center = true\n").unwrap();
    assert_eq!(always.auto_center_mode(), AutoCenter::Always);

    for invalid in [
        "[options]\nauto_center = \"never\"\n",
        "[options]\nauto_center = \"always\"\n",
        "[options]\nauto_center = 1\n",
    ] {
        assert!(
            Config::try_from(invalid).is_err(),
            "expected invalid auto_center config to fail: {invalid}"
        );
    }
}

#[test]
fn auto_center_wide_display_qualification_uses_two_to_one_aspect_ratio() {
    use bevy::math::IRect;

    // 16:10 built-in MacBook displays (even at high logical width like 2048x1332) are not wide.
    assert!(!AutoCenter::is_wide_display(IRect::new(0, 0, 2048, 1332)));
    assert!(!AutoCenter::is_wide_display(IRect::new(0, 0, 1440, 900)));
    // 16:9 standard displays are not wide.
    assert!(!AutoCenter::is_wide_display(IRect::new(0, 0, 1920, 1080)));
    assert!(!AutoCenter::is_wide_display(IRect::new(0, 0, 2560, 1440)));
    assert!(!AutoCenter::is_wide_display(IRect::new(0, 0, 3840, 2160)));
    // Portrait displays and degenerate zero/overflow heights are not wide.
    assert!(!AutoCenter::is_wide_display(IRect::new(0, 0, 1440, 2560)));
    assert!(!AutoCenter::is_wide_display(IRect::new(0, 0, 3440, 0)));
    assert!(!AutoCenter::is_wide_display(IRect::new(
        0,
        0,
        3440,
        i32::MAX
    )));

    // 2:1, 21:9, and 32:9 displays qualify, including with non-zero display origins.
    assert!(AutoCenter::is_wide_display(IRect::new(0, 0, 2880, 1440)));
    assert!(AutoCenter::is_wide_display(IRect::new(0, 0, 2560, 1080)));
    assert!(AutoCenter::is_wide_display(IRect::new(
        2048,
        0,
        2048 + 3440,
        1440
    )));
    assert!(AutoCenter::is_wide_display(IRect::new(0, 0, 3840, 1600)));
    assert!(AutoCenter::is_wide_display(IRect::new(0, 0, 5120, 1440)));

    let narrow = IRect::new(0, 0, 2048, 1332);
    let wide = IRect::new(2048, 0, 2048 + 3440, 1440);
    assert!(!AutoCenter::Off.applies_to(narrow));
    assert!(!AutoCenter::Off.applies_to(wide));
    assert!(!AutoCenter::Wide.applies_to(narrow));
    assert!(AutoCenter::Wide.applies_to(wide));
    assert!(AutoCenter::Always.applies_to(narrow));
    assert!(AutoCenter::Always.applies_to(wide));
}

#[test]
fn toml_parses_stack_layout_and_effective_stack_limit() {
    use crate::ecs::layout::effective_stack_limit;

    let default_cfg = Config::default();
    assert_eq!(default_cfg.stack_layout(), StackLayout::Split);
    assert_eq!(effective_stack_limit(&default_cfg, 740), 3);

    let split_fit =
        Config::try_from("[options]\nstack_layout = \"split\"\nstack_limit = \"fit\"\n")
            .expect("split fit config");
    assert_eq!(split_fit.stack_layout(), StackLayout::Split);
    assert_eq!(effective_stack_limit(&split_fit, 740), 3);

    let full_count =
        Config::try_from("[options]\nstack_layout = \"full_height\"\nstack_limit = 5\n")
            .expect("full_height count config");
    assert_eq!(full_count.stack_layout(), StackLayout::FullHeight);
    assert_eq!(effective_stack_limit(&full_count, 740), 5);

    let full_fit =
        Config::try_from("[options]\nstack_layout = \"full_height\"\nstack_limit = \"fit\"\n")
            .expect("full_height fit config");
    assert_eq!(full_fit.stack_layout(), StackLayout::FullHeight);
    assert_eq!(effective_stack_limit(&full_fit, 740), usize::MAX);

    for invalid in [
        "[options]\nstack_layout = \"tabbed\"\n",
        "[options]\nstack_layout = true\n",
        "[options]\nstack_layout = 1\n",
    ] {
        assert!(
            Config::try_from(invalid).is_err(),
            "expected invalid stack_layout config to fail: {invalid}"
        );
    }
}

#[test]
fn test_parse_step_resize_commands() {
    let parse = |key: &str| parse_command(&key.split('_').collect::<Vec<_>>()).unwrap();
    assert!(matches!(
        parse("window_step"),
        Command::Window(Operation::ResizeStep(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse("window_step_grow"),
        Command::Window(Operation::ResizeStep(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse("window_step_shrink"),
        Command::Window(Operation::ResizeStep(ResizeDirection::Shrink))
    ));
    assert!(matches!(
        parse("window_vertical_step"),
        Command::Window(Operation::ResizeVerticalStep(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse("window_vertical_step_grow"),
        Command::Window(Operation::ResizeVerticalStep(ResizeDirection::Grow))
    ));
    assert!(matches!(
        parse("window_vertical_step_shrink"),
        Command::Window(Operation::ResizeVerticalStep(ResizeDirection::Shrink))
    ));
    assert!(parse_command(&["window", "step", "wider"]).is_err());
}

#[test]
fn test_window_resize_step_falls_back_to_five_points() {
    let step = |options: &str| {
        Config::try_from(format!("[options]\n{options}\n[bindings]\n").as_str())
            .unwrap()
            .window_resize_step()
    };
    assert!((step("") - 0.05).abs() < f64::EPSILON);
    assert!((step("window_resize_step = 0.1") - 0.1).abs() < f64::EPSILON);
    assert!((step("window_resize_step = 1.0") - 1.0).abs() < f64::EPSILON);
    for invalid in ["0.0", "-0.1", "1.5"] {
        assert!(
            (step(&format!("window_resize_step = {invalid}")) - 0.05).abs() < f64::EPSILON,
            "window_resize_step = {invalid} must fall back to the default"
        );
    }
}

/// Resolves the startup configuration against a synthetic environment whose
/// `HOME`, XDG directories, and `$PANERU_CONFIG` all point into `root`.
fn startup_config_lookup(root: &Path, explicit: &Path) -> Option<PathBuf> {
    let env_lookup = |key: &str| -> Option<std::ffi::OsString> {
        match key {
            "HOME" => Some(root.join("home").into_os_string()),
            "XDG_CONFIG_HOME" => Some(root.join("xdg").into_os_string()),
            "XDG_CONFIG_DIRS" => Some(root.join("xdg-dirs").into_os_string()),
            "PANERU_CONFIG" => Some(explicit.as_os_str().to_os_string()),
            _ => None,
        }
    };
    // Same order as `setup_bevy_app`.
    #[cfg(feature = "lua")]
    ensure_lua_file_with(&env_lookup, root).unwrap();
    resolve_startup_configuration(&env_lookup, root).unwrap()
}

fn scratch_config_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "paneru-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("home")).unwrap();
    root
}

#[test]
fn test_explicit_config_path_wins_over_a_config_in_home() {
    let root = scratch_config_root("explicit-over-home");
    let standalone = root.join("home").join(".paneru.toml");
    let custom = "[options]\nauto_center = false\n\n[bindings]\n";
    std::fs::write(&standalone, custom).unwrap();
    let explicit = root.join("app").join("paneru.toml");

    assert_eq!(
        startup_config_lookup(&root, &explicit),
        Some(explicit.clone())
    );
    assert_eq!(
        std::fs::read_to_string(&explicit).unwrap(),
        DEFAULT_CONFIGURATION
    );
    assert_eq!(std::fs::read_to_string(&standalone).unwrap(), custom);

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_missing_explicit_config_is_created_at_that_path() {
    let root = scratch_config_root("explicit-missing");
    let explicit = root.join("app").join("paneru.toml");

    assert_eq!(
        startup_config_lookup(&root, &explicit),
        Some(explicit.clone())
    );
    assert_eq!(
        std::fs::read_to_string(&explicit).unwrap(),
        DEFAULT_CONFIGURATION
    );
    assert!(
        !root.join("xdg").exists(),
        "nothing should be created in the XDG configuration directory"
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_bare_relative_explicit_config_is_created_in_working_directory() {
    let root = scratch_config_root("explicit-bare-relative");
    let explicit = Path::new("paneru.toml");

    assert_eq!(
        startup_config_lookup(&root, explicit),
        Some(explicit.to_path_buf())
    );
    assert_eq!(
        std::fs::read_to_string(root.join(explicit)).unwrap(),
        DEFAULT_CONFIGURATION
    );
    assert!(
        !root.join("xdg").exists(),
        "nothing should be created in the XDG configuration directory"
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_empty_explicit_config_falls_back_to_standard_locations() {
    let root = scratch_config_root("explicit-empty");
    let standalone = root.join("home").join(".paneru.toml");
    let custom = "[options]\nauto_center = false\n\n[bindings]\n";
    std::fs::write(&standalone, custom).unwrap();

    assert_eq!(
        startup_config_lookup(&root, Path::new("")),
        Some(standalone.clone())
    );
    assert_eq!(std::fs::read_to_string(&standalone).unwrap(), custom);

    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(feature = "lua")]
#[test]
fn test_existing_lua_script_takes_precedence_over_missing_explicit_config() {
    let root = scratch_config_root("explicit-under-lua");
    let lua_dir = root.join("xdg").join("paneru");
    std::fs::create_dir_all(&lua_dir).unwrap();
    std::fs::write(lua_dir.join("init.lua"), "-- custom lua\n").unwrap();
    let explicit = root.join("app").join("paneru.toml");

    assert_eq!(startup_config_lookup(&root, &explicit), None);
    assert!(
        !explicit.exists(),
        "explicit TOML must not be created when an init.lua already exists"
    );

    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_animation_speed_nonpositive_and_nonfinite_snap_instantly() {
    let empty = Config::try_from("").expect("empty config parses");
    let instant = empty.animation_speed();
    assert_eq!(instant.to_bits(), 1_000_000.0_f64.to_bits());
    assert!(!empty.has_animation_speed());

    for value in [0.0, -0.0, -5.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let config: Config = (
            MainOptions {
                animation_speed: Some(value),
                ..Default::default()
            },
            vec![],
        )
            .into();
        assert_eq!(
            config.animation_speed().to_bits(),
            instant.to_bits(),
            "animation_speed {value:?} should snap instantly instead of stalling"
        );
        assert!(
            !config.has_animation_speed(),
            "animation_speed {value:?} should report animation disabled"
        );
    }

    let smooth = Config::try_from("[options]\nanimation_speed = 12.5\n").expect("parses");
    assert_eq!(smooth.animation_speed().to_bits(), 12.5_f64.to_bits());
    assert!(smooth.has_animation_speed());
}

#[test]
fn the_overview_shows_pictures_and_has_no_swipe_by_default() {
    let empty = Config::try_from("").expect("empty config parses");
    assert!(empty.overview_previews());
    assert_eq!(empty.overview_live_previews(), 4);
    assert_eq!(empty.overview_swipe_fingers(), None);

    let set = Config::try_from(
        "[overview]\npreviews = false\nlive_previews = 2\n\
         [swipe.gesture]\nfingers_count = 3\noverview_fingers = 4\n",
    )
    .expect("parses");
    assert!(!set.overview_previews());
    assert_eq!(set.overview_live_previews(), 2);
    assert_eq!(set.overview_swipe_fingers(), Some(4));
}

/// One swipe cannot both move the strip and open the overview.
#[test]
fn the_strip_swipe_keeps_its_fingers() {
    for text in [
        "[swipe.gesture]\nfingers_count = 3\noverview_fingers = 3\n",
        "[options]\nswipe_gesture_fingers = 3\n[swipe.gesture]\noverview_fingers = 3\n",
    ] {
        let config = Config::try_from(text).expect("parses");
        assert_eq!(config.swipe_gesture_fingers(), Some(3));
        assert_eq!(config.overview_swipe_fingers(), None);
    }
}

#[test]
fn select_startup_configuration_is_pure_and_preserves_xdg_default_path() {
    let root = scratch_config_root("pure-xdg-default");
    for (xdg_value, expected) in [
        (
            "relative-xdg",
            PathBuf::from("relative-xdg/paneru/paneru.toml"),
        ),
        ("", PathBuf::from("paneru/paneru.toml")),
    ] {
        let env_lookup = |key: &str| -> Option<std::ffi::OsString> {
            match key {
                "HOME" => Some(root.join("home").into_os_string()),
                "XDG_CONFIG_HOME" => Some(std::ffi::OsString::from(xdg_value)),
                "XDG_CONFIG_DIRS" => Some(root.join("xdg-dirs").into_os_string()),
                _ => None,
            }
        };
        let selection = select_startup_configuration(&env_lookup, &root).unwrap();
        assert_eq!(
            selection,
            StartupConfiguration::CreateDefault {
                reported: expected.clone(),
                target: root.join(&expected),
            }
        );
        assert!(
            !root.join(&expected).exists(),
            "pure selection must not create files"
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn swipe_vertical_defaults_to_lua_feature_and_honors_explicit_override() {
    let default_cfg = Config::try_from("").expect("parses");
    assert_eq!(default_cfg.swipe_vertical(), cfg!(feature = "lua"));

    let enabled = Config::try_from("[swipe.gesture]\nvertical = true\n").expect("parses");
    assert!(enabled.swipe_vertical());

    let disabled = Config::try_from("[swipe.gesture]\nvertical = false\n").expect("parses");
    assert!(!disabled.swipe_vertical());
}
