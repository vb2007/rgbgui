// Prevent console window in addition to Slint window in Windows release builds when, e.g., starting the app via file manager. Ignored on other platforms.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use rgbgui::instance::{self, Request};
use rgbgui::worker::Command;
use std::error::Error;
use std::rc::Rc;
use std::time::Duration;

// needs Slint debug info, which only debug builds carry (build.rs)
#[cfg(all(test, debug_assertions))]
mod e2e;
mod glue;
mod keymap;
mod picture;
mod macros;

slint::include_modules!();

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // `--scene=off` and other near misses get the usage line, not the window
    if args
        .iter()
        .any(|a| a.to_string_lossy().starts_with("--scene"))
    {
        std::process::exit(scene_command(&args));
    }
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
    let closer = guard.as_ref().map(|g| g.closer());
    let connection = glue::connect(&ui);
    // shortcut: the socket is bound in `instance::start`, before the window and the worker
    // exist; a request in that cold start waits in the backlog until this handler runs. A
    // `--scene` client gives up after 2 s ("didn't answer"), yet its scene still applies once
    // served. Binding after this point would let a second launch race the first; keep it.
    if let Some(guard) = &guard {
        let window = ui.as_weak();
        let closer = guard.closer();
        let send = connection.sender();
        guard.on_request(move |request| {
            let ack = match request {
                Request::Show(ack) => ack,
                // quitting already: like a show, the client hears that rgbgui is closing
                Request::Scene(_, ack) if closer.is_closing() => return ack.closing(),
                Request::Scene(scene, ack) => return queue_scene(&send, scene, ack),
            };
            let window = window.clone();
            let closer = closer.clone();
            // If the event loop has stopped, this never runs and the ack goes unsent: the
            // launch then waits for this instance to exit instead of being told it worked.
            let _ = slint::invoke_from_event_loop(move || {
                // quitting already (see `quit`): the launch hears so and waits for the lock
                if closer.is_closing() {
                    ack.closing();
                    return;
                }
                if let Some(ui) = window.upgrade() {
                    eprintln!("rgbgui: another launch asked for the window");
                    if let Err(e) = glue::bring_forward(&ui) {
                        // no ack: the launch waits for this instance instead of trusting it
                        eprintln!("rgbgui: couldn't show the window: {e}");
                        return;
                    }
                    ack.shown();
                }
            });
        })?;
    }
    // The one way the app quits (closing the window, the tray's Quit): it marks the instance
    // closing inside the loop, before the loop stops, so a launch whose show arrives
    // meanwhile gets no ack and waits for the lock instead of trusting a vanishing window.
    // A visible tray icon keeps the loop running, so closing the window must quit explicitly.
    let quit: Rc<dyn Fn()> = Rc::new(move || {
        if let Some(closer) = &closer {
            closer.close();
        }
        let _ = slint::quit_event_loop();
    });
    let tray = glue::tray(&ui, &connection, quit.clone());
    let close_to_tray = tray.as_ref().map(|t| t.as_weak());
    glue::on_close(
        &ui,
        &connection,
        move || {
            let tray = close_to_tray.as_ref().and_then(|t| t.upgrade());
            tray.is_some_and(|t| t.get_close_to_tray())
        },
        move || quit(),
    );
    let run = ui.run();
    // shortcut: a launch whose show is already queued when the loop stops some other way (the
    // last window closed by something other than the close button) waits out the 2 s ack
    // timeout and then the lock: only slower.
    if let Some(guard) = &guard {
        guard.closing();
    }
    // no live menu while the queued writes drain
    drop(tray);
    run?;
    connection.finish(Duration::from_secs(15));
    // released only now, after the worker has finished with the devices
    drop(guard);
    Ok(())
}

/// Queues a `rgbgui --scene` request through the Link, like the tray's scenes, and answers
/// once it is queued. Once `finish` has closed the channel nothing is queued or answered, so
/// the client reports no answer instead of success.
fn queue_scene(send: &impl Fn(Command) -> bool, scene: rgbgui::model::Scene, ack: instance::Ack) {
    if send(Command::Scene(scene)) {
        ack.queued();
    }
}

/// `rgbgui --scene <scene>` (#143): hands the scene to the running instance and returns the
/// exit code. It never starts a worker of its own.
fn scene_command(args: &[std::ffi::OsString]) -> i32 {
    let arg = match args {
        [flag, arg] if flag == "--scene" => arg.to_str(),
        _ => None,
    };
    let Some(arg) = arg else {
        eprintln!("usage: rgbgui --scene <{}>", rgbgui::scene::FORMS);
        return 2;
    };
    if let Err(e) = rgbgui::scene::parse(arg) {
        eprintln!("rgbgui: {e}");
        return 2;
    }
    let sent = instance::runtime_dir()
        .map_err(|e| e.to_string())
        .and_then(|dir| instance::send(&dir, "rgbgui", &format!("scene {arg}\n")));
    match sent {
        Ok(()) => 0,
        // these messages already name rgbgui
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}
