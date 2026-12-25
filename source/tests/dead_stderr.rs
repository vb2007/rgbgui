//! A log line that can't be written ends nothing (#408): the app, the fan helper and the library
//! with their stderr on a pipe nobody reads any more, as after closing the terminal.

use std::process::{Command, Stdio};

/// The exit code with a dead stderr. std's `eprintln!` would panic, which is 101.
fn exit_code(command: &mut Command) -> Option<i32> {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let command = command.stdin(Stdio::null()).stdout(Stdio::null());
    command.stderr(writer).status().unwrap().code()
}

/// Both print one line and end, before they look for a window, a device or a driver.
#[test]
fn the_programs_end_as_usual() {
    let app = exit_code(Command::new(env!("CARGO_BIN_EXE_rgbgui")).arg("--scene"));
    assert_eq!(app, Some(2), "the usage line");
    let helper = exit_code(&mut Command::new(env!("CARGO_BIN_EXE_rgbgui-fand")));
    assert_eq!(helper, Some(1), "no socket");
}

const CHILD: &str = "RGBGUI_TEST_DEAD_STDERR";

/// The library's lines, in a process of its own: this test again, with a file to complain about.
#[test]
fn a_line_from_the_library_is_dropped() {
    if std::env::var_os(CHILD).is_some() {
        assert!(rgbgui::scene::load_saved().is_empty());
        return;
    }
    let config = std::env::temp_dir().join(format!("rgbgui-dead-stderr-{}", std::process::id()));
    std::fs::create_dir_all(config.join("rgbgui")).unwrap();
    std::fs::write(
        config.join("rgbgui").join(rgbgui::config::SCENES),
        "[scenes]\nday=nothing the app knows\n",
    )
    .unwrap();
    let code = exit_code(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_line_from_the_library_is_dropped",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("XDG_CONFIG_HOME", &config),
    );
    std::fs::remove_dir_all(&config).unwrap();
    assert_eq!(code, Some(0));
}
