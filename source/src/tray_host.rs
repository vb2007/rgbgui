//! Whether the desktop has a tray: a StatusNotifierItem host, such as waybar's or KDE's.

use std::thread;
use std::time::Duration;
use zbus::blocking::connection::Builder;
use zbus::blocking::fdo::DBusProxy;

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
/// How long the check may take at the start, where a frozen tray holds up the first window.
pub const TIMEOUT: Duration = Duration::from_secs(1);
/// And as the window closes, where nobody waits for a window: a tray that a loaded PC slows down
/// isn't a missing one, which would end the app (#938).
pub const CLOSING: Duration = Duration::from_secs(3);
/// How often `when_ready` asks, and how many times after each change on the bus: a minute.
const AGAIN: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 2000 });
const TRIES: u32 = 30;

/// Whether a tray host is there: the StatusNotifierItem watcher answers on the session bus
/// within `limit` and says a host is registered (a watcher can be up before any host, an
/// exec-once race on Hyprland, and then no icon shows). Asked again when the window closes
/// (#231), since a host can go away while the app runs. Slint registers the tray on the UI
/// thread with blocking D-Bus calls and no timeout, so a watcher that's running but frozen (a
/// hung waybar) would hang startup before the first frame, with the instance lock held. No
/// watcher at all fails fast.
// shortcut: a watcher that freezes between this check and Slint's registration still hangs
// startup; closing that needs Slint to register off the UI thread or with a timeout.
pub fn ready(limit: Duration) -> bool {
    ready_on(Builder::session(), limit)
}

fn ready_on(bus: zbus::Result<Builder>, limit: Duration) -> bool {
    let answer = || -> zbus::Result<bool> {
        let bus = bus?.method_timeout(limit).build()?;
        let reply = bus.call_method(
            Some(WATCHER),
            "/StatusNotifierWatcher",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(WATCHER, "IsStatusNotifierHostRegistered"),
        )?;
        let value: zbus::zvariant::OwnedValue = reply.body().deserialize()?;
        Ok(bool::try_from(value)?)
    };
    answer().unwrap_or(false)
}

/// Calls `came` once, from a thread of its own, when a tray host is there: for an app started
/// before the desktop's bar (#618). It asks for a minute, and for another one each time a
/// watcher comes or goes; in between nothing wakes it.
// shortcut: a host that registers more than a minute after its watcher came is missed; follow
// the watcher's StatusNotifierHostRegistered signal if a desktop turns up that does that.
pub fn when_ready(came: impl FnOnce() + Send + 'static) {
    let spawned = thread::Builder::new().name("tray-host".into()).spawn(|| {
        if let Err(e) = wait(Builder::session, came) {
            eprintln!("rgbgui: a tray that starts later won't be noticed: {e}");
        }
    });
    if let Err(e) = spawned {
        eprintln!("rgbgui: a tray that starts later won't be noticed: {e}");
    }
}

fn wait(bus: impl Fn() -> zbus::Result<Builder<'static>>, came: impl FnOnce()) -> zbus::Result<()> {
    let connection = bus()?.build()?;
    // before the first question, so that no change falls between the two
    let mut changes =
        DBusProxy::new(&connection)?.receive_name_owner_changed_with_args(&[(0, WATCHER)])?;
    loop {
        for _ in 0..TRIES {
            if ready_on(bus(), TIMEOUT) {
                came();
                return Ok(());
            }
            thread::sleep(AGAIN);
        }
        if changes.next().is_none() {
            return Err(zbus::Error::Failure("the session bus closed".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resume::tests::Bus;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Arc, mpsc};

    /// Has a host from the sixth question on: counted, since a slow machine can use up all the
    /// tries before a test that waits some time sets it (#770).
    struct Watcher(Arc<AtomicU32>);

    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl Watcher {
        #[zbus(property)]
        fn is_status_notifier_host_registered(&self) -> bool {
            self.0.fetch_add(1, Ordering::AcqRel) >= 5
        }
    }

    /// A tray on a loaded PC: it answers after a second and a half.
    struct Slow;

    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl Slow {
        #[zbus(property)]
        fn is_status_notifier_host_registered(&self) -> bool {
            thread::sleep(TIMEOUT + TIMEOUT / 2);
            true
        }
    }

    /// #938: the window hides to a slow tray, and doesn't end the app.
    #[test]
    fn a_slow_tray_is_there_as_the_window_closes() {
        let Some(bus) = Bus::start("slow-tray") else {
            eprintln!("skipped: needs dbus-daemon, and an account for this user");
            return;
        };
        let ready = |limit| ready_on(Builder::address(bus.address.as_str()), limit);
        let asked = std::time::Instant::now();
        assert!(!ready(CLOSING), "no tray");
        assert!(asked.elapsed() < CLOSING, "no tray is known at once");
        let bar = bus.connect();
        bar.object_server()
            .at("/StatusNotifierWatcher", Slow)
            .unwrap();
        bar.request_name(WATCHER).unwrap();
        assert!(!ready(TIMEOUT), "the start doesn't wait for it");
        assert!(ready(CLOSING), "closing does");
    }

    #[test]
    fn a_tray_that_comes_later_is_noticed_once() {
        let Some(bus) = Bus::start("tray") else {
            eprintln!("skipped: needs dbus-daemon, and an account for this user");
            return;
        };
        let address = bus.address.clone();
        let connect = move || Builder::address(address.as_str());
        let (tx, rx) = mpsc::channel();
        let waiting = thread::spawn(move || wait(connect, || tx.send(()).unwrap()));
        // no watcher: longer than all the tries, so only the bus can tell it now
        assert!(rx.recv_timeout(AGAIN * TRIES * 2).is_err(), "no tray");
        // a watcher with no host yet, as KDE has it at login: no icon would show
        let asked = Arc::new(AtomicU32::new(0));
        let bar = bus.connect();
        bar.object_server()
            .at("/StatusNotifierWatcher", Watcher(asked.clone()))
            .unwrap();
        bar.request_name(WATCHER).unwrap();
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        waiting.join().unwrap().unwrap();
        assert!(asked.load(Ordering::Acquire) > 5, "no host yet");
    }
}
