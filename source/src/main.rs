// Prevent console window in addition to Slint window in Windows release builds when, e.g., starting the app via file manager. Ignored on other platforms.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::error::Error;
use std::time::Duration;

// needs Slint debug info, which only debug builds carry (build.rs)
#[cfg(all(test, debug_assertions))]
mod e2e;
mod glue;

slint::include_modules!();

fn main() -> Result<(), Box<dyn Error>> {
    let ui = AppWindow::new()?;
    let connection = glue::connect(&ui);
    ui.run()?;
    connection.finish(Duration::from_secs(15));
    Ok(())
}
