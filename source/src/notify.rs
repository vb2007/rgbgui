//! Low-battery desktop notifications (#83), from the "battery" readouts drivers already show.
//!
//! The worker calls [`BatteryWatch::check`] after each refresh. A device notifies once when it
//! stays below [`LOW`] for [`HOLD`] (so one noisy reading doesn't fire), and again only after
//! it charged or climbed back to [`LOW`] + [`HYSTERESIS`].

use crate::model::{Control, Kind};
use crate::worker::{DeviceState, Status};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Percent below which a device counts as low.
pub const LOW: u8 = 15;
/// Points above `LOW` a device must reach (or charge) before it can notify again.
pub const HYSTERESIS: u8 = 5;
/// How long a device must stay low: two 30 s refreshes.
pub const HOLD: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    /// `None` when the readout shows no percentage (for example "full").
    pub percent: Option<u8>,
    /// Charging, or full on external power.
    pub charging: bool,
}

/// Reads a device's "battery" readout, such as "57% (estimate, 3912 mV), charging",
/// "87 %, full" or "full (4215 mV)".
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
                _ if b.charging => *w = Watch::default(),
                Some(p) if p >= LOW + HYSTERESIS => *w = Watch::default(),
                Some(p) if p < LOW => {
                    let since = *w.low_since.get_or_insert(now);
                    if !w.notified && now.duration_since(since) >= HOLD {
                        w.notified = true;
                        out.push(Notification {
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

fn show_dbus(n: &Notification) -> zbus::Result<()> {
    let conn = zbus::blocking::connection::Builder::session()?
        .method_timeout(TIMEOUT)
        .build()?;
    let hints: HashMap<&str, zbus::zvariant::Value> = HashMap::new();
    conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "RGB GUI",
            0u32,
            "battery-low",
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

    fn device(id: &str, readout: Option<&str>) -> DeviceState {
        DeviceState {
            id: id.into(),
            name: format!("Device {id}"),
            kind: DeviceKind::Headset,
            status: Status::Ok,
            controls: readout
                .map(|t| vec![Control::new("battery", "Battery", Kind::Readout(t.into()))])
                .unwrap_or_default(),
            seq: 0,
        }
    }

    #[test]
    fn reads_every_drivers_readout() {
        let b = |t: &str| battery(&device("x", Some(t)).controls).unwrap();
        // G733
        assert_eq!(
            b("57% (estimate, 3912 mV)"),
            Battery {
                percent: Some(57),
                charging: false
            }
        );
        assert_eq!(
            b("12% (estimate, 3700 mV), charging"),
            Battery {
                percent: Some(12),
                charging: true
            }
        );
        // G502: only its cable is driven today; the percentage form is for its receiver later
        assert_eq!(
            b("50 % (3825 mV)"),
            Battery {
                percent: Some(50),
                charging: false
            }
        );
        assert_eq!(
            b("full (4215 mV)"),
            Battery {
                percent: None,
                charging: true
            }
        );
        assert_eq!(
            b("not charging (4000 mV)"),
            Battery {
                percent: None,
                charging: false
            }
        );
        assert_eq!(
            b("trickle charging (4000 mV)"),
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
            (210, Some("16%")), // still below 20: no reset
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
            (60, Some("10%")), // notify
            (90, Some("10% (estimate), charging")),
            (120, Some("10%")),
            (180, Some("9%")),  // a new episode: notify again
            (210, Some("25%")), // recovered past 20: rearmed
            (240, Some("14%")),
            (300, Some("14%")), // notify again
        ];
        assert_eq!(run(&series), [60, 180, 300]);
    }

    #[test]
    fn missing_readouts_and_wired_mice_stay_quiet() {
        let series = [
            (0, Some("10%")),
            (30, None),        // headset off or out of range: nothing changes
            (60, Some("10%")), // still the same low streak: notify
            (90, Some("full (4215 mV)")),
            (999, Some("full (4215 mV)")),
        ];
        assert_eq!(run(&series), [60]);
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
            summary: "RGB GUI: battery low".into(),
            body: "A test notification (#83). 12 % left. Charge it soon.".into(),
        };
        show_dbus(&n).expect("D-Bus notification");
    }
}
