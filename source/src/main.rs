// Prevent console window in addition to Slint window in Windows release builds when, e.g., starting the app via file manager. Ignored on other platforms.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use rgbgui::instance;
use std::error::Error;
use std::time::Duration;

// needs Slint debug info, which only debug builds carry (build.rs)
#[cfg(all(test, debug_assertions))]
mod e2e;
mod glue;

slint::include_modules!();

fn main() -> Result<(), Box<dyn Error>> {
    // One instance per user (#105); a mock run gets its own lock, so it never meets a real one.
    let name = match std::env::var_os("RGBGUI_MOCK") {
        Some(_) => "rgbgui-mock",
        None => "rgbgui",
    };
    let guard = match instance::start(&instance::runtime_dir()?, name)? {
        instance::Start::First(guard) => guard,
        instance::Start::Shown => {
            eprintln!("rgbgui is already running: showing its window");
            return Ok(());
        }
    };
    let ui = AppWindow::new()?;
    // Matches the installed .desktop file, so desktops show its name and icon for the window.
    slint::set_xdg_app_id("io.github.vb2007.rgbgui")?;
    let window = ui.as_weak();
    guard.on_show(move || {
        let window = window.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = window.upgrade() {
                let _ = ui.show();
            }
        });
    })?;
    let connection = glue::connect(&ui);
    ui.run()?;
    connection.finish(Duration::from_secs(15));
    // released only now, after the worker has finished with the devices
    drop(guard);
    Ok(())
}
