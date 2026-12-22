// Prevent console window in addition to Slint window in Windows release builds when, e.g., starting the app via file manager. Ignored on other platforms.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use rgbgui::instance;
use slint::winit_030::{WinitWindowAccessor, winit::window::UserAttentionType};
use std::error::Error;
use std::time::Duration;

// needs Slint debug info, which only debug builds carry (build.rs)
#[cfg(all(test, debug_assertions))]
mod e2e;
mod glue;
mod keymap;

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
                eprintln!("rgbgui is already running: asked its window to come forward");
                return Ok(());
            }
        }
    };
    let ui = AppWindow::new()?;
    // Matches the installed .desktop file, so desktops show its name and icon for the window.
    slint::set_xdg_app_id("io.github.vb2007.rgbgui")?;
    if let Some(guard) = &guard {
        let window = ui.as_weak();
        guard.on_show(move |ack| {
            let window = window.clone();
            // If the event loop has stopped, this never runs and the ack goes unsent: the
            // launch then waits for this instance to exit instead of being told it worked.
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = window.upgrade() {
                    eprintln!("rgbgui: another launch asked for the window");
                    ui.window().set_minimized(false);
                    if let Err(e) = ui.show() {
                        // no ack: the launch waits for this instance instead of trusting it
                        eprintln!("rgbgui: couldn't show the window: {e}");
                        return;
                    }
                    // Wayland ignores the above: xdg-activation lets the compositor focus the
                    // window or mark it urgent (Hyprland: misc:focus_on_activate)
                    ui.window().with_winit_window(|w| {
                        w.focus_window();
                        w.request_user_attention(Some(UserAttentionType::Informational));
                    });
                    ack.shown();
                }
            });
        })?;
    }
    let connection = glue::connect(&ui);
    // A visible tray icon keeps the event loop running: `tray` decides what closing the
    // window does (quit, unless the user opted into close-to-tray), so the loop runs here
    // instead of through `ui.run()`.
    let _tray = glue::tray(&ui, &connection);
    let run = ui
        .show()
        .and_then(|()| slint::run_event_loop())
        .and_then(|()| ui.hide());
    // shortcut: a launch in the few ms around the loop's exit can go two ways. If its show
    // never runs, it waits out the 2 s ack timeout and then the lock: only slower. If its
    // show runs after the window closed but before the loop exits, it acks, then run() hides
    // the window and this instance exits: the launch believes it worked and no app is left.
    // Both are rare; launching again recovers. A hook inside the loop (on_close_requested)
    // would fix it, but #104's close-to-tray owns that hook.
    if let Some(guard) = &guard {
        guard.closing();
    }
    run?;
    connection.finish(Duration::from_secs(15));
    // released only now, after the worker has finished with the devices
    drop(guard);
    Ok(())
}
