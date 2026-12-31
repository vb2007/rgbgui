//! Low-battery desktop notifications (#83), from the "battery" readouts drivers already show.
//!
//! The worker calls [`BatteryWatch::check`] after each refresh. A device notifies once when it
//! stays below [`LOW`] for [`HOLD`] (so one noisy reading doesn't fire), and again only after
//! it charged or climbed back to [`LOW`] + [`HYSTERESIS`]. A device that notified says so once
//! more when it starts charging.

use crate::model::{Control, Kind};
use crate::worker::{DeviceState, Status};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, connection::Builder};
use zbus::zvariant::Value;

/// Percent below which a device counts as low.
pub const LOW: u8 = 15;
/// Points above `LOW` a device must reach (or charge) before it can notify again: 10, so a
/// device that reports in 10 % steps (the G502's estimate) bouncing between 10 % and 20 %
/// doesn't notify on each dip (#136).
pub const HYSTERESIS: u8 = 10;
/// How long a device must stay low: two 30 s refreshes.
pub const HOLD: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    /// `None` when the readout shows no percentage (for example "full").
    pub percent: Option<u8>,
    /// Charging, or full on external power.
    pub charging: bool,
}

/// Reads a device's "battery" readout, such as "57 % (estimate, 3912 mV), charging",
/// "87 %, full" or "Full (4215 mV)".
pub fn battery(controls: &[Control]) -> Option<Battery> {
    let text = controls.iter().find_map(|c| match (&*c.id, &c.kind) {
        ("battery", Kind::Readout(t)) => Some(t.to_lowercase()),
        _ => None,
    })?;
    let charging =
        (text.contains("charging") && !text.contains("not charging")) || text.contains("full");
    let percent = text.split('%').next().and_then(|head| {
        let digits: String = head
            .trim_end()
            .chars()
            .rev()
            .take_while(char::is_ascii_digit)
            .collect();
        let n: u32 = digits.chars().rev().collect::<String>().parse().ok()?;
        (text.contains('%') && n <= 100).then_some(n as u8)
    });
    Some(Battery { percent, charging })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    /// A name from the freedesktop icon naming specification.
    pub icon: &'static str,
    pub summary: String,
    pub body: String,
}

#[derive(Default)]
struct Watch {
    low_since: Option<Instant>,
    notified: bool,
}

#[derive(Default)]
pub struct BatteryWatch {
    devices: HashMap<String, Watch>,
}

impl BatteryWatch {
    /// The notifications due after a refresh at `now`.
    pub fn check(&mut self, devices: &[DeviceState], now: Instant) -> Vec<Notification> {
        let mut out = Vec::new();
        for d in devices {
            // A failed read resends the cached controls: an old reading, not a new one.
            if d.status != Status::Ok {
                continue;
            }
            // No readout (device off, out of range, or wired): nothing changes.
            let Some(b) = battery(&d.controls) else {
                continue;
            };
            let w = self.devices.entry(d.id.clone()).or_default();
            match b.percent {
                _ if b.charging => {
                    // After a low warning, say that it's charging now. Accepted trade-off: a
                    // device whose charging flag flaps at low battery gets two notifications
                    // per cycle (low, then charging) where it used to get one; rare, and fine.
                    if w.notified {
                        out.push(Notification {
                            icon: "battery",
                            summary: format!("{}: charging", d.name),
                            body: match b.percent {
                                Some(p) => format!("Charging from {p} %."),
                                None => "Charging.".into(),
                            },
                        });
                    }
                    *w = Watch::default();
                }
                Some(p) if p >= LOW + HYSTERESIS => *w = Watch::default(),
                Some(p) if p < LOW => {
                    let since = *w.low_since.get_or_insert(now);
                    if !w.notified && now.duration_since(since) >= HOLD {
                        w.notified = true;
                        out.push(Notification {
                            icon: "battery-low",
                            summary: format!("{}: battery low", d.name),
                            body: format!("{p} % left. Charge it soon."),
                        });
                    }
                }
                // Between LOW and LOW + HYSTERESIS, or no percentage: not low, not reset.
                _ => w.low_since = None,
            }
        }
        out
    }
}

/// Shows a desktop notification over D-Bus (org.freedesktop.Notifications), on a thread of
/// its own: a hung notification daemon must never stall device I/O or quitting. Errors are
/// only logged: a missed notification is harmless.
pub fn show(n: &Notification) {
    let n = n.clone();
    let summary = n.summary.clone();
    // shortcut: TIMEOUT bounds the Notify call, not connecting; a bus that never finishes the
    // handshake only parks this detached thread. Bound the connect if that ever shows up.
    let spawned = std::thread::Builder::new()
        .name("notify".into())
        .spawn(move || {
            if let Err(e) = show_dbus(&n) {
                eprintln!("notify: couldn't show \"{}\": {e}", n.summary);
            }
        });
    if let Err(e) = spawned {
        eprintln!("notify: couldn't start a thread for \"{summary}\": {e}");
    }
}

/// How long to wait for the notification daemon before giving up.
const TIMEOUT: Duration = Duration::from_secs(3);

/// The connection every notification goes out on, kept until the app ends: GNOME takes back what
/// an app shows once its sender leaves the bus (#979).
static BUS: Mutex<Option<Connection>> = Mutex::new(None);

fn show_dbus(n: &Notification) -> zbus::Result<()> {
    show_on(&BUS, Builder::session, n)
}

fn show_on(
    kept: &Mutex<Option<Connection>>,
    bus: impl Fn() -> zbus::Result<Builder<'static>>,
    n: &Notification,
) -> zbus::Result<()> {
    let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(conn) = &*kept {
        match notify(conn, n) {
            // the bus is gone; a restarted one needs a new connection
            Err(zbus::Error::InputOutput(e)) if e.kind() != ErrorKind::TimedOut => {}
            sent => return sent,
        }
    }
    notify(kept.insert(bus()?.method_timeout(TIMEOUT).build()?), n)
}

fn notify(conn: &Connection, n: &Notification) -> zbus::Result<()> {
    // whose it is: its icon and settings, and what a click opens on GNOME
    let hints = HashMap::from([("desktop-entry", Value::from("io.github.vb2007.rgbgui"))]);
    conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "RGB GUI",
            0u32,
            n.icon,
            &n.summary,
            &n.body,
            Vec::<&str>::new(),
            hints,
            -1i32,
        ),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Control, DeviceKind};
    use crate::resume::tests::Bus;
    use std::sync::mpsc;

    fn device(id: &str, readout: Option<&str>) -> DeviceState {
        DeviceState {
            id: id.into(),
            name: format!("Device {id}"),
            kind: DeviceKind::Headset,
            status: Status::Ok,
            unsent: false,
            unsaved: None,
            controls: readout
                .map(|t| vec![Control::new("battery", "Battery", Kind::Readout(t.into()))])
                .unwrap_or_default(),
            seq: 0,
            version: 0,
        }
    }

    #[test]
    fn reads_every_drivers_readout() {
        let b = |t: &str| battery(&device("x", Some(t)).controls).unwrap();
        // G733
        assert_eq!(
            b("57 % (estimate, 3912 mV)"),
            Battery {
                percent: Some(57),
                charging: false
            }
        );
        assert_eq!(
            b("12 % (estimate, 3700 mV), charging"),
            Battery {
                percent: Some(12),
                charging: true
            }
        );
        // G502: on its cable, external power; through its receiver, the kernel's percentage
        assert_eq!(
            b("50 % (3825 mV)"),
            Battery {
                percent: Some(50),
                charging: false
            }
        );
        assert_eq!(
            b("Full (4215 mV)"),
            Battery {
                percent: None,
                charging: true
            }
        );
        assert_eq!(
            b("Not charging (4000 mV)"),
            Battery {
                percent: None,
                charging: false
            }
        );
        assert_eq!(
            b("Trickle charging (4000 mV)"),
            Battery {
                percent: None,
                charging: true
            }
        );
        // Steam Controller
        assert_eq!(
            b("87 %, charging"),
            Battery {
                percent: Some(87),
                charging: true
            }
        );
        assert_eq!(
            b("100 %, full"),
            Battery {
                percent: Some(100),
                charging: true
            }
        );
        assert_eq!(
            b("9 %, charge state unknown"),
            Battery {
                percent: Some(9),
                charging: false
            }
        );
        // mock
        assert_eq!(
            b("85 %"),
            Battery {
                percent: Some(85),
                charging: false
            }
        );
        assert_eq!(battery(&device("x", None).controls), None);
    }

    /// Feeds a series of (seconds, readout) refreshes; returns the times that notified.
    fn run(series: &[(u64, Option<&str>)]) -> Vec<u64> {
        let start = Instant::now();
        let mut w = BatteryWatch::default();
        series
            .iter()
            .filter(|(t, r)| {
                !w.check(&[device("a", *r)], start + Duration::from_secs(*t))
                    .is_empty()
            })
            .map(|(t, _)| *t)
            .collect()
    }

    #[test]
    fn notifies_once_after_staying_low() {
        // 30 s polls drifting around the threshold, as a voltage estimate does.
        let noisy = [
            (0, Some("16%")),
            (30, Some("14%")),
            (60, Some("15%")), // back at the threshold: the low streak restarts
            (90, Some("14%")),
            (120, Some("13%")),
            (150, Some("14%")), // 60 s low: notify
            (180, Some("12%")),
            (210, Some("16%")), // still below 25: no reset
            (240, Some("13%")),
            (270, Some("12%")),
            (300, Some("11%")),
        ];
        assert_eq!(run(&noisy), [150]);
    }

    #[test]
    fn a_single_dip_never_notifies() {
        assert_eq!(
            run(&[(0, Some("40%")), (30, Some("9%")), (60, Some("40%"))]),
            Vec::<u64>::new()
        );
    }

    #[test]
    fn charging_or_recovering_rearms_it() {
        let series = [
            (0, Some("10%")),
            (60, Some("10%")),                      // notify
            (90, Some("10% (estimate), charging")), // "charging" after the warning
            (120, Some("10%")),
            (180, Some("9%")),  // a new episode: notify again
            (210, Some("25%")), // recovered to 25: rearmed
            (240, Some("14%")),
            (300, Some("14%")), // notify again
        ];
        assert_eq!(run(&series), [60, 90, 180, 300]);
    }

    /// The G502's estimate moves in 10 % steps, so it never lands in [15, 25): a level bouncing
    /// between 10 % and 20 % notifies once, and only 30 % (or a charge) rearms it (#136).
    #[test]
    fn a_ten_percent_step_bounce_notifies_once() {
        let series = [
            (0, Some("10 % (3560 mV)")),
            (60, Some("10 % (3560 mV)")), // notify
            (90, Some("20 % (3630 mV)")),
            (120, Some("10 % (3560 mV)")),
            (180, Some("10 % (3560 mV)")),
            (210, Some("20 % (3630 mV)")),
            (240, Some("10 % (3560 mV)")),
            (300, Some("10 % (3560 mV)")),
            (330, Some("30 % (3700 mV)")), // rearmed
            (360, Some("10 % (3560 mV)")),
            (420, Some("10 % (3560 mV)")), // notify again
        ];
        assert_eq!(run(&series), [60, 420]);
    }

    /// After a low warning, the start of charging is said once; charging without a warning
    /// before it says nothing.
    #[test]
    fn charging_after_a_warning_is_said_once() {
        let start = Instant::now();
        let mut w = BatteryWatch::default();
        let mut at = |s, r| w.check(&[device("a", Some(r))], start + Duration::from_secs(s));
        assert!(at(0, "40%, charging").is_empty(), "no warning before it");
        assert!(at(30, "10%").is_empty());
        assert_eq!(at(90, "10%").len(), 1, "the low warning");
        assert_eq!(
            at(120, "11% (estimate, 3600 mV), charging"),
            [Notification {
                icon: "battery",
                summary: "Device a: charging".into(),
                body: "Charging from 11 %.".into()
            }]
        );
        assert!(at(150, "12% (estimate), charging").is_empty(), "said once");
        assert!(at(180, "full (4215 mV)").is_empty());
    }

    #[test]
    fn missing_readouts_and_wired_mice_stay_quiet() {
        let series = [
            (0, Some("10%")),
            (30, None),                   // headset off or out of range: nothing changes
            (60, Some("10%")),            // still the same low streak: notify
            (90, Some("full (4215 mV)")), // on external power after the warning: said once
            (999, Some("full (4215 mV)")),
        ];
        assert_eq!(run(&series), [60, 90]);
    }

    #[test]
    fn failed_reads_are_not_new_readings() {
        let start = Instant::now();
        let mut w = BatteryWatch::default();
        let low = device("a", Some("10%"));
        assert!(w.check(std::slice::from_ref(&low), start).is_empty());
        for (s, status) in [
            (60, Status::Disconnected),
            (90, Status::Error("timeout".into())),
        ] {
            let stale = DeviceState {
                status,
                unsent: false,
                ..low.clone()
            };
            let n = w.check(&[stale], start + Duration::from_secs(s));
            assert!(n.is_empty(), "the cached 10 % fired at {s} s");
        }
    }

    #[test]
    fn devices_are_watched_separately() {
        let start = Instant::now();
        let mut w = BatteryWatch::default();
        let at = |s| start + Duration::from_secs(s);
        assert!(
            w.check(&[device("a", Some("10%")), device("b", Some("50%"))], at(0))
                .is_empty()
        );
        let n = w.check(
            &[device("a", Some("10%")), device("b", Some("10%"))],
            at(60),
        );
        assert_eq!(
            n,
            [Notification {
                icon: "battery-low",
                summary: "Device a: battery low".into(),
                body: "10 % left. Charge it soon.".into()
            }]
        );
        let n = w.check(
            &[device("a", Some("10%")), device("b", Some("10%"))],
            at(120),
        );
        assert_eq!(n.len(), 1, "only b now");
        assert_eq!(n[0].summary, "Device b: battery low");
    }

    /// Tells the sender and the desktop entry of each notification.
    struct Desktop(mpsc::Sender<(String, String)>);

    #[zbus::interface(name = "org.freedesktop.Notifications")]
    impl Desktop {
        #[allow(clippy::too_many_arguments)] // the specification's
        fn notify(
            &self,
            #[zbus(header)] header: zbus::message::Header<'_>,
            _app: &str,
            _replaces: u32,
            _icon: &str,
            _summary: &str,
            _body: &str,
            _actions: Vec<String>,
            hints: HashMap<String, zbus::zvariant::OwnedValue>,
            _expires: i32,
        ) -> u32 {
            let entry = hints["desktop-entry"].downcast_ref::<&str>().unwrap();
            let sender = header.sender().unwrap().to_string();
            self.0.send((sender, entry.into())).unwrap();
            1
        }
    }

    /// #979: GNOME takes a notification back once its sender leaves the bus.
    #[test]
    fn the_sender_stays_on_the_bus_and_a_new_bus_gets_a_new_one() {
        let (tx, rx) = mpsc::channel();
        let desktop = |bus: &Bus| {
            let c = bus.connect();
            c.object_server()
                .at("/org/freedesktop/Notifications", Desktop(tx.clone()))
                .unwrap();
            c.request_name("org.freedesktop.Notifications").unwrap();
            c
        };
        let kept = Mutex::new(None);
        let n = Notification {
            icon: "battery-low",
            summary: "Device a: battery low".into(),
            body: "10 % left. Charge it soon.".into(),
        };
        let show = |bus: &Bus| {
            let address = bus.address.clone();
            show_on(&kept, || Builder::address(address.as_str()), &n)
        };
        let Some(bus) = Bus::start("notify") else {
            eprintln!("skipped: needs dbus-daemon, and an account for this user");
            return;
        };
        let c = desktop(&bus);
        show(&bus).unwrap();
        let (sender, entry) = rx.recv().unwrap();
        assert_eq!(entry, "io.github.vb2007.rgbgui");
        show(&bus).unwrap();
        assert_eq!(rx.recv().unwrap().0, sender, "the same connection");
        let dbus = zbus::blocking::fdo::DBusProxy::new(&c).unwrap();
        let there = |s: &str| dbus.name_has_owner(s.try_into().unwrap()).unwrap();
        assert!(there(&sender), "it hasn't left");
        drop(dbus);
        drop(bus);
        let bus = Bus::start("notify-2").unwrap();
        assert!(show(&bus).is_err(), "nobody shows notifications there yet");
        let _c = desktop(&bus);
        show(&bus).unwrap();
        rx.recv().unwrap();
        assert!(rx.try_recv().is_err(), "once each");
    }

    /// Shows one real notification through the same path as the app. Opt-in, so a blanket
    /// `--ignored` run doesn't pop one up:
    /// `RGBGUI_LIVE_WRITE=notify::tests::live_notification cargo test notify::tests::live_notification -- --ignored --exact`
    #[test]
    #[ignore = "shows a desktop notification; needs RGBGUI_LIVE_WRITE=<this test>"]
    fn live_notification() {
        if !crate::devices::live_write_opt_in("notify::tests::live_notification") {
            return;
        }
        let n = Notification {
            icon: "battery-low",
            summary: "RGB GUI: battery low".into(),
            body: "A test notification (#83). 12 % left. Charge it soon.".into(),
        };
        show_dbus(&n).expect("D-Bus notification");
    }
}
