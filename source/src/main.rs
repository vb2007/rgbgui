#[cfg(not(test))]
#[macro_use(eprintln)] // the one that can't panic (#408)
extern crate rgbgui;

use rgbgui::instance::{self, Request};
use rgbgui::scene::SceneArg;
use rgbgui::tray_host;
use rgbgui::worker::Command;
use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

// needs Slint debug info, which only debug builds carry (build.rs)
mod animation;
#[cfg(all(test, debug_assertions))]
mod e2e;
mod glue;
mod grid;
mod keymap;
mod macros;
mod picture;
mod record;

slint::include_modules!();

/// Keeps this binary's tests away from the user's real files (#291): demo mode, and a private
/// config directory. The library isn't built with cfg(test) here, so its own guard doesn't
/// cover them. In `.init_array`, so it runs before `main`: no test has to ask for it, and no
/// other thread reads the environment while it changes.
#[cfg(test)]
#[used]
#[unsafe(link_section = ".init_array")]
static PRIVATE_TEST_ENV: extern "C" fn() = {
    extern "C" fn set() {
        let pid = std::process::id();
        let config = std::env::temp_dir().join(format!("rgbgui-e2e-config-{pid}"));
        // SAFETY: before main there is only this thread.
        unsafe {
            std::env::set_var("RGBGUI_MOCK", "1");
            std::env::set_var("XDG_CONFIG_HOME", &config);
        }
    }
    set
};

fn main() {
    // not returned: Rust would print the error's debug form (#718)
    if let Err(e) = run() {
        eprintln!("rgbgui: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let mock = std::env::var_os("RGBGUI_MOCK").is_some();
    // `--scene=off` and other near misses get the usage line, not the window
    if args
        .iter()
        .any(|a| a.to_string_lossy().starts_with("--scene"))
    {
        std::process::exit(scene_command(&args, mock, instance::runtime_dir));
    }
    if args
        .iter()
        .any(|a| a.to_string_lossy().starts_with("--apply"))
    {
        let stop = Arc::new(AtomicBool::new(false));
        let hurry = stop.clone();
        // the process ends by itself once the restore is done
        end_on_signals(|| (), move || hurry.store(true, Ordering::Release));
        let here = || rgbgui::worker::apply(rgbgui::devices::detect(), &stop);
        std::process::exit(apply_command(&args, mock, instance::runtime_dir, here));
    }
    // before anything that opens a device or asks a running instance (#472)
    if !args.is_empty() {
        std::process::exit(other_options(&args));
    }
    // One instance per user (#105). Mock runs drive no hardware, so they skip the guard and
    // never meet a real instance or each other.
    let guard = if mock {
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
    let weak = ui.as_weak();
    let text_size = rgbgui::text_size::watch(move |size| {
        let _ = weak.upgrade_in_event_loop(move |ui| ui.set_text_size(size));
    });
    let closer = guard.as_ref().map(|g| g.closer());
    let connection = glue::connect(&ui);
    connection.finish_at_exit(closer.clone());
    // shortcut: the socket is bound in `instance::start`, before the window and the worker
    // exist; a request in that cold start waits in the backlog until this handler runs. A
    // `--scene` client gives up after 2 s ("didn't answer"), yet its scene still applies once
    // served. Binding after this point would let a second launch race the first; keep it.
    if let Some(guard) = &guard {
        guard.on_request(request_handler(
            ui.as_weak(),
            guard.closer(),
            connection.sender(),
            connection.icon_there(),
        ))?;
        // after a suspend, the saved settings come back as at a power-on (#82)
        let send = connection.sender();
        rgbgui::resume::watch(move || send(Command::Restore));
    }
    // The one way the app quits (closing the window, the tray's Quit, a signal): it marks the
    // instance closing inside the loop, before the loop stops, so a launch whose show arrives
    // meanwhile gets no ack and waits for the lock instead of trusting a vanishing window.
    // A visible tray icon keeps the loop running, so closing the window must quit explicitly.
    let quit = move || {
        if let Some(closer) = &closer {
            closer.close();
        }
        let _ = slint::quit_event_loop();
    };
    let ended = quit.clone();
    let ended = move || {
        let _ = slint::invoke_from_event_loop(ended);
    };
    end_on_signals(ended, connection.hurry());
    let tray = glue::tray(&ui, &connection);
    let close_to_tray = tray.as_ref().map(|t| t.as_weak());
    glue::on_close(
        &ui,
        &connection,
        move || {
            let tray = close_to_tray.as_ref().and_then(|t| t.upgrade());
            tray.is_some_and(|t| glue::hides_to_tray(&t, || tray_host::ready(tray_host::CLOSING)))
        },
        quit,
    );
    ui.set_text_size(text_size());
    let run = ui.run();
    // shortcut: a launch whose show is already queued when the loop stops some other way (the
    // last window closed by something other than the close button) waits out the 2 s ack
    // timeout and then the lock: only slower.
    if let Some(guard) = &guard {
        guard.closing();
    }
    // no live menu while the queued writes drain
    drop(tray);
    let ended = end(run, connection, guard);
    // About gives the focus back to a field when it goes; with the window going too, Slint 1.19
    // panics over the field's size in rem (#470). After the writes, so nothing here can cost one.
    glue::close_popups(&ui);
    ended
}

/// After the event loop: lets the queued device writes finish, also when the loop ended with
/// an error (the compositor went away, #427), then returns that error.
fn end(
    run: Result<(), slint::PlatformError>,
    connection: glue::Connection,
    guard: Option<instance::Guard>,
) -> Result<(), Box<dyn Error>> {
    connection.finish(glue::DRAIN);
    // released only now, after the worker has finished with the devices
    drop(guard);
    Ok(run?)
}

fn end_on_signals(ended: impl FnOnce() + Send + 'static, hurry: impl FnOnce() + Send + 'static) {
    if let Err(e) = rgbgui::signals::on_end(ended, hurry) {
        eprintln!("rgbgui: a shutdown or Ctrl+C may cut off a device write: {e}");
    }
}

/// Answers the instance socket's requests (#105, #143, #82): a later launch brings the
/// window forward, a scene or a restore is queued through the Link. Once `closer` is set,
/// they all hear that rgbgui is closing. For `may_hide` see `glue::insist`.
fn request_handler(
    window: slint::Weak<AppWindow>,
    closer: instance::Closer,
    send: impl Fn(Command) -> bool + Send + Sync + 'static,
    may_hide: impl Fn() -> bool + Clone + Send + Sync + 'static,
) -> impl Fn(Request) + Send + Sync + 'static {
    move |request| {
        let ack = match request {
            Request::Show(ack) => ack,
            // quitting already: like a show, the client hears that rgbgui is closing
            Request::Scene(_, ack) | Request::Apply(ack) if closer.is_closing() => {
                return ack.closing();
            }
            Request::Scene(arg, ack) => return handle_scene(&send, arg, ack),
            Request::Apply(ack) => return queue(&send, Command::Restore, ack),
        };
        let window = window.clone();
        let (closer, may_hide) = (closer.clone(), may_hide.clone());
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
                let shown = ui.window().is_visible();
                if let Err(e) = glue::bring_forward(&ui) {
                    // no ack: the launch waits for this instance instead of trusting it
                    eprintln!("rgbgui: couldn't show the window: {e}");
                    return;
                }
                ack.shown();
                if shown {
                    glue::insist(&ui, may_hide);
                }
            }
        });
    }
}

/// A `rgbgui --scene` request: a saved scene's name is looked up now, so one saved a moment
/// ago works; an unknown name is answered as such.
fn handle_scene(send: &impl Fn(Command) -> bool, arg: SceneArg, ack: instance::Ack) {
    let scene = match arg {
        SceneArg::Scene(scene) => Some(scene),
        SceneArg::Name(name) => match rgbgui::scene::try_load_saved() {
            Ok(saved) => saved
                .into_iter()
                .find(|(n, _)| *n == name)
                .map(|(_, scene)| scene),
            // not "no such scene": the file is the problem, and the reason goes on stderr
            Err(e) => {
                eprintln!("rgbgui: saved scenes not read: {e}");
                return ack.refused();
            }
        },
    };
    match scene {
        Some(scene) => queue(send, Command::Scene(scene), ack),
        None => ack.unknown(),
    }
}

/// Queues a request's command through the Link, like the tray's scenes, and answers once it
/// is queued. Once `finish` has closed the channel nothing is queued or answered, so the
/// client reports no answer instead of success.
fn queue(send: &impl Fn(Command) -> bool, command: Command, ack: instance::Ack) {
    if send(command) {
        ack.queued();
    }
}

/// `rgbgui --apply` (#82): restores the saved settings of each device whose restore switch
/// is on, and returns the exit code. A running instance is asked to, so no second
/// worker starts beside it; with none, `here` restores them in this process, holding the
/// instance lock meanwhile. Mock runs drive no hardware and skip the lock, as the window does.
/// A second `--apply` meanwhile, as from an autostart entry beside the systemd user unit
/// (#756), leaves the work to this one.
fn apply_command(
    args: &[std::ffi::OsString],
    mock: bool,
    runtime_dir: impl FnOnce() -> std::io::Result<std::path::PathBuf>,
    here: impl FnOnce(),
) -> i32 {
    if args != ["--apply"] {
        eprintln!("usage: rgbgui --apply");
        return 2;
    }
    if mock {
        here();
        return 0;
    }
    let dir = match runtime_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("rgbgui: {e}");
            return 1;
        }
    };
    let started = std::time::Instant::now();
    loop {
        match instance::try_start(&dir, "rgbgui") {
            Ok(Some(guard)) => {
                // a launch meanwhile hears that rgbgui is closing, and waits for the lock
                let answer = |request| match request {
                    Request::Apply(ack) => ack.queued(),
                    Request::Show(ack) | Request::Scene(_, ack) => ack.closing(),
                };
                if let Err(e) = guard.on_request(answer) {
                    eprintln!("rgbgui: {e}");
                }
                here();
                // too late to leave it to this one
                guard.closing();
                return 0;
            }
            Ok(None) => match instance::send(&dir, "rgbgui", "apply\n") {
                Ok(()) => {
                    eprintln!("rgbgui: asked the running rgbgui to restore the saved settings");
                    return 0;
                }
                // one that only just took the lock isn't listening yet, or it has just ended; one
                // that hangs has used up the time with its first try
                Err(_) if started.elapsed().as_millis() < 200 => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                // these messages already name rgbgui
                Err(e) => {
                    eprintln!("{e}");
                    return 1;
                }
            },
            Err(e) => {
                eprintln!("rgbgui: {e}");
                return 1;
            }
        }
    }
}

/// `--version`, `--help`, or anything rgbgui doesn't know, which must not open the app (#472).
fn other_options(args: &[std::ffi::OsString]) -> i32 {
    use std::io::Write;
    let usage = format!(
        "usage: rgbgui [--scene <scene> | --apply | --version | --help]

Without an option, rgbgui opens the app.

  --scene <scene>  show a scene on every device through the running app:
                   {},
                   or {}
  --apply          write back the saved settings of each device whose restore switch
                   is on
  --version        print the version
  --help           print this text",
        rgbgui::scene::FORMS,
        rgbgui::scene::NAME_RULE
    );
    let text = match args {
        [arg] if arg == "--version" => concat!("rgbgui ", env!("CARGO_PKG_VERSION")).to_string(),
        [arg] if arg == "--help" => usage,
        _ => {
            let args: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
            eprintln!("rgbgui: unknown option: {}\n{usage}", args.join(" "));
            return 2;
        }
    };
    // not println!, which panics if nobody reads it any more
    let _ = writeln!(std::io::stdout(), "{text}");
    0
}

/// `rgbgui --scene <scene>` (#143): hands the scene to the running instance in `runtime_dir`
/// and returns the exit code. It never starts a worker of its own. In demo mode it sends nothing:
/// the running instance would show the scene on the real devices (#584).
fn scene_command(
    args: &[std::ffi::OsString],
    mock: bool,
    runtime_dir: impl FnOnce() -> std::io::Result<std::path::PathBuf>,
) -> i32 {
    let arg = match args {
        [flag, arg] if flag == "--scene" => arg.to_str(),
        _ => None,
    };
    let Some(arg) = arg else {
        eprintln!(
            "usage: rgbgui --scene <scene>, where <scene> is one of {}, or {}",
            rgbgui::scene::FORMS,
            rgbgui::scene::NAME_RULE
        );
        return 2;
    };
    if let Err(e) = rgbgui::scene::parse_arg(arg) {
        eprintln!("rgbgui: {e}");
        return 2;
    }
    if mock {
        eprintln!("rgbgui: demo mode takes no scenes from the command line");
        return 1;
    }
    let sent = runtime_dir()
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    fn args(a: &[&str]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rgbgui-cli-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn running(dir: &Path) -> instance::Guard {
        match instance::start(dir, "rgbgui").unwrap() {
            instance::Start::First(guard) => guard,
            instance::Start::Shown => panic!("a private dir has no other instance"),
        }
    }

    /// No setup call here, on purpose: this is the test that forgot it (#291). It checks where
    /// a save would go before it saves, so without the guard it fails with no file touched.
    #[test]
    fn a_test_without_any_setup_gets_a_private_config() {
        let temp = std::env::temp_dir();
        assert!(std::env::var_os("RGBGUI_MOCK").is_some());
        let xdg = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap());
        assert!(xdg.starts_with(&temp), "{}", xdg.display());
        let one = rgbgui::config::Settings::from([("a".to_string(), "1".to_string())]);
        // demo mode's own directory, which comes before XDG_CONFIG_HOME
        let demo = rgbgui::config::file_path("forgot.conf").unwrap();
        assert!(demo.starts_with(&temp) && !demo.starts_with(&xdg));
        rgbgui::config::save_in("forgot.conf", "test", &one).unwrap();
        assert!(demo.exists());
        // and a driver's backups (#371)
        let backup = rgbgui::devices::backup_root();
        assert!(backup.starts_with(&temp), "{}", backup.display());
    }

    #[test]
    fn scene_command_exit_codes() {
        let never = || -> std::io::Result<PathBuf> { panic!("looked for the instance") };
        // usage and unknown scenes: 2, before looking for an instance
        for bad in [
            &["--scene"][..],
            &["--scene=off"],
            &["--scene", "off", "extra"],
            &["foo", "--scene", "off"],
            &["--scene", "Off"],
            &["--scene", "static:#ff0000"],
        ] {
            assert_eq!(scene_command(&args(bad), false, never), 2, "{bad:?}");
            assert_eq!(scene_command(&args(bad), true, never), 2, "{bad:?}");
        }
        let off = args(&["--scene", "off"]);
        // demo mode: 1, and the instance that drives the real devices isn't asked (#584)
        assert_eq!(scene_command(&off, true, never), 1);
        // no runtime dir, or nothing running in it: 1
        let no_dir = || Err(std::io::Error::other("no runtime dir"));
        assert_eq!(scene_command(&off, false, no_dir), 1);
        let dir = temp_dir("exit-codes");
        assert_eq!(
            scene_command(&off, false, || Ok(dir.clone())),
            1,
            "not running"
        );
        // queued: 0
        let guard = running(&dir);
        let (tx, rx) = std::sync::mpsc::channel();
        guard
            .on_request(move |request| match request {
                Request::Scene(arg, ack) => handle_scene(&|c| tx.send(c).is_ok(), arg, ack),
                Request::Show(_) | Request::Apply(_) => panic!("not the scene expected"),
            })
            .unwrap();
        let rainbow = args(&["--scene", "rainbow"]);
        assert_eq!(scene_command(&rainbow, false, || Ok(dir.clone())), 0);
        assert_eq!(
            rx.try_recv().unwrap(),
            Command::Scene(rgbgui::model::Scene::Rainbow)
        );
        // closing: 1
        guard.closing();
        assert_eq!(scene_command(&off, false, || Ok(dir.clone())), 1, "closing");
        drop(guard);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn apply_command_asks_a_running_instance_or_restores_here() {
        let never = || -> std::io::Result<PathBuf> { panic!("looked for the instance") };
        for bad in [&["--apply", "x"][..], &["--apply=1"], &["x", "--apply"]] {
            assert_eq!(apply_command(&args(bad), false, never, || ()), 2, "{bad:?}");
        }
        let apply = args(&["--apply"]);
        let ran = std::cell::Cell::new(false);
        assert_eq!(apply_command(&apply, true, never, || ran.set(true)), 0);
        assert!(ran.take(), "mock: restored here, with no lock");
        // nothing running: restored here, holding the lock meanwhile
        let dir = temp_dir("apply");
        let here = || {
            assert!(instance::try_start(&dir, "rgbgui").unwrap().is_none());
            // a second one meanwhile leaves it to this one (#756); a scene hears it's closing
            let second = || panic!("restored twice at once");
            assert_eq!(apply_command(&apply, false, || Ok(dir.clone()), second), 0);
            assert!(instance::send(&dir, "rgbgui", "scene white\n").is_err());
            ran.set(true);
        };
        assert_eq!(apply_command(&apply, false, || Ok(dir.clone()), here), 0);
        assert!(ran.take());
        // running: asked to restore through the Link, never restored here
        let guard = match instance::start(&dir, "rgbgui").unwrap() {
            instance::Start::First(guard) => guard,
            instance::Start::Shown => panic!("the lock was released"),
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let (window_closer, closer) = (guard.closer(), guard.closer());
        let send = move |c| tx.send(c).is_ok();
        guard
            .on_request(request_handler(
                slint::Weak::default(),
                closer,
                send,
                || false,
            ))
            .unwrap();
        let here = || panic!("restored beside a running instance");
        assert_eq!(apply_command(&apply, false, || Ok(dir.clone()), here), 0);
        assert_eq!(rx.try_recv(), Ok(Command::Restore));
        // closing: 1
        window_closer.close();
        assert_eq!(apply_command(&apply, false, || Ok(dir.clone()), here), 1);
        drop(guard);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// #841: each try waits 2 s for an answer. The connections are counted, not the time, so a
    /// slow machine changes nothing.
    #[test]
    fn apply_command_asks_an_app_that_hangs_once() {
        let dir = temp_dir("apply-hangs");
        let lock = std::fs::File::create(dir.join("rgbgui.lock")).unwrap();
        lock.lock().unwrap();
        // never accepted while it runs: the connections wait in the listener, as with a hung app
        let app = std::os::unix::net::UnixListener::bind(dir.join("rgbgui.sock")).unwrap();
        let here = || panic!("restored beside a running instance");
        let code = apply_command(&args(&["--apply"]), false, || Ok(dir.clone()), here);
        app.set_nonblocking(true).unwrap();
        let asked = std::iter::from_fn(|| app.accept().ok()).count();
        assert_eq!((asked, code), (1, 1));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
