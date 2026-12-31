//! Restoring the saved settings after a suspend (#82). logind's `PrepareForSleep(false)` on the
//! system bus says the machine woke up. Without logind, the time asleep says so within 30 s:
//! `CLOCK_BOOTTIME` counts it and `CLOCK_MONOTONIC` doesn't, while a clock set by hand or by
//! NTP moves neither apart. Only one of the two runs, so one resume is one restore.

use std::thread;
use std::time::Duration;
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Message;

/// How long after a wake-up the restore waits, for USB devices to come back.
// shortcut: a guess, not measured, and no test with a suspend is planned (#84); measure it if a
// device misses its restore after a wake-up.
const SETTLE: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 2 });
/// How often the fallback compares the clocks.
const TICK: Duration = Duration::from_secs(30);

/// Calls `resumed` after each resume from suspend, on a thread of its own, until it returns
/// false (the app is closing).
pub fn watch(resumed: impl Fn() -> bool + Send + 'static) {
    let spawned = thread::Builder::new().name("resume".into()).spawn(move || {
        let signals = Connection::system().and_then(|bus| sleep_signals(&bus));
        let why = match signals.and_then(|signals| follow(signals, &resumed)) {
            Ok(()) => return,
            Err(e) => e,
        };
        eprintln!("rgbgui: no resume signal from logind ({why}); comparing clocks every 30 s");
        clocks(&resumed);
    });
    if let Err(e) = spawned {
        eprintln!("rgbgui: settings won't be restored after a suspend: {e}");
    }
}

/// logind's `PrepareForSleep` signals on `bus`, subscribed before this returns. An error when
/// nothing owns logind's name (a seatd system, elogind not running): the bus accepts the
/// subscription anyway, and no signal would ever come.
fn sleep_signals(bus: &Connection) -> zbus::Result<MessageIterator> {
    const LOGIND: &str = "org.freedesktop.login1";
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(LOGIND)?
        .path("/org/freedesktop/login1")?
        .interface("org.freedesktop.login1.Manager")?
        .member("PrepareForSleep")?
        .build();
    let signals = MessageIterator::for_match_rule(rule, bus, None)?;
    // after subscribing, so a logind that starts in between isn't missed
    if !zbus::blocking::fdo::DBusProxy::new(bus)?.name_has_owner(LOGIND.try_into()?)? {
        return Err(zbus::Error::Failure(format!("nothing owns {LOGIND}")));
    }
    Ok(signals)
}

/// Calls `resumed` for each `PrepareForSleep(false)` in `signals`: Ok once it returns false,
/// an error when the signals end (the bus went away).
fn follow(
    signals: impl IntoIterator<Item = zbus::Result<Message>>,
    resumed: &impl Fn() -> bool,
) -> zbus::Result<()> {
    for signal in signals {
        let signal = signal?;
        // logind broadcasts it: one sent to this app alone is someone else's, and so is a body
        // that isn't a bool
        if signal.header().destination().is_some() {
            continue;
        }
        let Ok(sleeping) = signal.body().deserialize::<bool>() else {
            continue;
        };
        if !sleeping {
            thread::sleep(SETTLE);
            if !resumed() {
                return Ok(());
            }
        }
    }
    Err(zbus::Error::Failure("the system bus closed".into()))
}

/// The fallback: compares the clocks every `TICK`, until `resumed` returns false.
fn clocks(resumed: &impl Fn() -> bool) {
    let mut before = asleep();
    loop {
        thread::sleep(TICK);
        let now = asleep();
        if woke(before, now) {
            thread::sleep(SETTLE);
            if !resumed() {
                return;
            }
        }
        before = now;
    }
}

/// Whether the machine slept between two readings of `asleep`: more than reading jitter.
pub(crate) fn woke(before: Duration, now: Duration) -> bool {
    now.saturating_sub(before) > Duration::from_secs(1)
}

/// The time spent asleep since boot.
pub(crate) fn asleep() -> Duration {
    clock(libc::CLOCK_BOOTTIME).saturating_sub(clock(libc::CLOCK_MONOTONIC))
}

fn clock(id: libc::clockid_t) -> Duration {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `t` is a valid timespec to write to; Linux has both clocks
    unsafe { libc::clock_gettime(id, &mut t) };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;

    #[test]
    fn only_time_asleep_counts_as_a_wake_up() {
        let s = Duration::from_secs;
        assert!(!woke(s(5), s(5)), "awake all along");
        assert!(!woke(s(5), s(5) + Duration::from_millis(3)), "jitter");
        assert!(woke(s(5), s(65)), "a minute asleep");
        assert!(!woke(s(65), s(5)), "never backwards");
        // awake now: the clocks barely move apart over a short wait
        let before = asleep();
        thread::sleep(Duration::from_millis(20));
        assert!(!woke(before, asleep()));
    }

    /// A private dbus-daemon with no service directories, so nothing on it can start a real
    /// service; killed by its own PID on drop.
    pub(crate) struct Bus {
        daemon: Child,
        pub(crate) address: String,
        dir: std::path::PathBuf,
    }

    impl Bus {
        /// `name` keeps the buses of tests that run at the same time apart.
        pub(crate) fn start(name: &str) -> Option<Bus> {
            // the daemon hangs up on a user without an account (`docker run --user 1000`)
            // SAFETY: the entry is only compared with null, never read
            if unsafe { libc::getpwuid(libc::geteuid()) }.is_null() {
                return None;
            }
            let dir = std::env::temp_dir().join(format!("rgbgui-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let config = dir.join("bus.conf");
            let policy = r#"<policy context="default"><allow send_destination="*"/>
                <allow receive_sender="*"/><allow own="*"/></policy>"#;
            let text = format!(
                "<busconfig><type>session</type><listen>unix:dir={}</listen>\
                 <auth>EXTERNAL</auth>{policy}</busconfig>",
                dir.display()
            );
            std::fs::write(&config, text).unwrap();
            let daemon = Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--print-address", "--nofork"])
                .stdout(Stdio::piped())
                .spawn();
            let Ok(mut daemon) = daemon else {
                std::fs::remove_dir_all(&dir).unwrap();
                return None;
            };
            let mut address = String::new();
            let stdout = daemon.stdout.take().unwrap();
            BufReader::new(stdout).read_line(&mut address).unwrap();
            let address = address.trim().to_string();
            Some(Bus {
                daemon,
                address,
                dir,
            })
        }

        pub(crate) fn connect(&self) -> Connection {
            zbus::blocking::connection::Builder::address(self.address.as_str())
                .unwrap()
                .build()
                .unwrap()
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_resume_from_logind_is_one_call_and_going_to_sleep_none() {
        let Some(bus) = Bus::start("resume") else {
            eprintln!("skipped: needs dbus-daemon, and an account for this user");
            return;
        };
        let app = bus.connect();
        let Err(e) = sleep_signals(&app) else {
            panic!("subscribed with no logind")
        };
        assert!(e.to_string().contains("nothing owns"), "{e}");
        let logind = bus.connect();
        logind.request_name("org.freedesktop.login1").unwrap();
        let impostor = bus.connect();
        let signals = sleep_signals(&app).unwrap();
        let (tx, rx) = mpsc::channel();
        let follower = thread::spawn(move || {
            // the second resume says the app is closing
            let calls = std::cell::Cell::new(0);
            follow(signals, &|| {
                calls.set(calls.get() + 1);
                tx.send(()).unwrap();
                calls.get() < 2
            })
        });
        let emit = |from: &Connection, sleeping: bool| {
            let path = "/org/freedesktop/login1";
            let interface = "org.freedesktop.login1.Manager";
            from.emit_signal(None::<&str>, path, interface, "PrepareForSleep", &sleeping)
                .unwrap();
        };
        let wait = Duration::from_secs(5);
        let path = "/org/freedesktop/login1";
        let interface = "org.freedesktop.login1.Manager";
        // sent to the app alone, as anyone may: ignored, and so is a body that isn't a bool
        let to_app = app.unique_name().unwrap().to_owned();
        impostor
            .emit_signal(Some(&to_app), path, interface, "PrepareForSleep", &false)
            .unwrap();
        logind
            .emit_signal(Some(&to_app), path, interface, "PrepareForSleep", &false)
            .unwrap();
        logind
            .emit_signal(None::<&str>, path, interface, "PrepareForSleep", &"no")
            .unwrap();
        emit(&logind, true);
        emit(&impostor, false);
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "asleep, or not logind"
        );
        emit(&logind, false);
        rx.recv_timeout(wait).expect("the resume");
        emit(&logind, true);
        emit(&logind, false);
        rx.recv_timeout(wait).expect("the second resume");
        assert!(follower.join().unwrap().is_ok(), "stopped once told to");
    }
}
