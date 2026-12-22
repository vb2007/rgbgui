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
    // One instance per user (#105). Mock runs drive no hardware, so they skip the guard and
    // never meet a real instance or each other.
    let guard = if std::env::var_os("RGBGUI_MOCK").is_some() {
        None
    } else {
        match instance::start(&instance::runtime_dir()?, "rgbgui")? {
            instance::Start::First(guard) => Some(guard),
            instance::Start::Shown => {
                eprintln!("rgbgui is already running: showed its window");
                return Ok(());
            }
        }
    };
    let ui = AppWindow::new()?;
    // Matches the installed .desktop file, so desktops show its name and icon for the window.
    slint::set_xdg_app_id("io.github.vb2007.rgbgui")?;
    if let Some(guard) = &guard {
        let window = ui.as_weak();
        guard.on_show(move || {
            let window = window.clone();
            slint::invoke_from_event_loop(move || {
                if let Some(ui) = window.upgrade() {
                    eprintln!("rgbgui: another launch asked for the window");
                    ui.window().set_minimized(false);
                    let _ = ui.show();
                }
            })
            .is_ok()
        })?;
    }
    let connection = glue::connect(&ui);
    ui.run()?;
    connection.finish(Duration::from_secs(15));
    // released only now, after the worker has finished with the devices
    drop(guard);
    Ok(())
}
