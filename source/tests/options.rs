//! What the program prints: options that never open the app (#472), and a start that fails.

use std::process::{Command, Output};

/// Should the app open after all, it's a mock run that finds no display and no other instance.
fn rgbgui(args: &[&str]) -> Output {
    let dir = std::env::temp_dir().join(format!("rgbgui-options-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_rgbgui"));
    for display in ["DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"] {
        command.env_remove(display);
    }
    command
        .args(args)
        .env("RGBGUI_MOCK", "1")
        .env("XDG_RUNTIME_DIR", &dir)
        .env("XDG_CONFIG_HOME", &dir)
        .output()
        .unwrap()
}

#[test]
fn version_and_help_are_printed_and_anything_else_is_refused() {
    let version = rgbgui(&["--version"]);
    assert_eq!(version.status.code(), Some(0));
    let text = concat!("rgbgui ", env!("CARGO_PKG_VERSION"), "\n");
    assert_eq!(String::from_utf8(version.stdout).unwrap(), text);

    let help = rgbgui(&["--help"]);
    assert_eq!(help.status.code(), Some(0));
    let usage = String::from_utf8(help.stdout).unwrap();
    for option in ["--scene <scene>", "--apply", "--version", "--help"] {
        assert!(usage.contains(option), "{option}: {usage}");
    }

    for args in [
        &["--versoin"][..],
        &["-h"],
        &["--version", "x"],
        &["x", "--help"],
        &["off"],
        &["--"],
        &[""],
    ] {
        let refused = rgbgui(args);
        assert_eq!(refused.status.code(), Some(2), "{args:?}");
        assert!(refused.stdout.is_empty(), "{args:?}");
        let error = String::from_utf8(refused.stderr).unwrap();
        assert!(error.starts_with("rgbgui: unknown option: "), "{error}");
        assert!(error.ends_with(&usage), "{error}");
    }
}

/// With no display the start fails: a plain sentence, not Rust's debug form (#718).
#[test]
fn a_failed_start_is_told_in_plain_words() {
    let failed = rgbgui(&[]);
    assert_eq!(failed.status.code(), Some(1));
    let error = String::from_utf8(failed.stderr).unwrap();
    assert!(error.lines().any(|l| l.starts_with("rgbgui: ")), "{error}");
    assert!(!error.contains("Error: "), "{error}");
}
