// Prevent console window in addition to Slint window in Windows release builds when, e.g., starting the app via file manager. Ignored on other platforms.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::error::Error;

// shortcut: inline module until #3's devices/mod.rs lands; replace with its drivers! entry on rebase.
#[allow(dead_code)]
mod devices {
    pub mod g733;
}

slint::include_modules!();

fn main() -> Result<(), Box<dyn Error>> {
    let ui = AppWindow::new()?;

    // shortcut: logs detected devices until the UI (#5) renders them.
    let _commands = rgbgui::worker::spawn(|update| {
        if let rgbgui::worker::Update::Devices(list) = update {
            for d in list {
                eprintln!("{} ({}): {:?}", d.name, d.id, d.status);
            }
        }
    });

    let ui_handle = ui.as_weak();
    ui.on_request_increase_value(move || {
        let ui = ui_handle.unwrap();
        ui.set_counter(ui.get_counter() + 1);
    });

    ui.run()?;

    Ok(())
}
