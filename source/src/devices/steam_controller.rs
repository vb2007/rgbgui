//! Valve Steam Controller (2026) through its wireless puck, `28de:1304` (#12).
//!
//! Read-only battery and connection display, plus Steam-button LED dimming that is offered
//! only while the Steam client isn't running. The protocol facts come from SDL's (zlib)
//! `SDL_hidapi_steam_triton.c` / `controller_structs.h` and the feasibility notes on #12;
//! the kernel's `hid-steam` (GPL) was read only to learn how it shares the nodes.
//!
//! How the nodes are shared (kernel 7.3.8 `hid-steam`):
//! - The puck has one HID interface per controller slot (interfaces 2–5). `hid-steam` puts a
//!   virtual hidraw node in front of each and counts who has it open. While anyone does, it
//!   steps back and forwards every input report to every reader.
//! - While Steam runs it holds those nodes, so a second reader changes nothing; we listen for a
//!   moment on each poll and never write.
//! - While Steam doesn't run, opening a node would make `hid-steam` drop its gamepad, so reads
//!   come from the battery it registers in sysfs instead, and the LED write is
//!   open, send, close.

use crate::model::{Control, Device, DeviceKind, Kind, Value, apply};
use crate::transport::hidraw::{self, Hidraw, HidrawNode};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const VENDOR_ID: u16 = 0x28de;
pub const PUCK_PRODUCT_ID: u16 = 0x1304;
/// Controller slots: one HID interface each.
const SLOT_INTERFACES: std::ops::RangeInclusive<u8> = 2..=5;

const REPORT_BATTERY: u8 = 0x43;
const REPORT_WIRELESS: u8 = 0x79;
const FEATURE_REPORT_ID: u8 = 0x01;
const FEATURE_LEN: usize = 64;
const ID_SET_SETTINGS_VALUES: u8 = 0x87;
/// `SETTING_LED_USER_BRIGHTNESS`, entry 45 of the controller's settings enum.
const SETTING_LED_USER_BRIGHTNESS: u8 = 0x2d;
pub const MAX_LED_BRIGHTNESS: u16 = 100;

/// The first LED write waits for a byte check and the user's go (#12); until then the control
/// stays disabled and `set` refuses it.
pub const LED_WRITE_VERIFIED: bool = false;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Charge {
    Discharging,
    Charging,
    Full,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    /// 0–100 %.
    pub level: u8,
    pub charge: Charge,
    /// Battery voltage in mV, when known.
    pub millivolts: Option<u16>,
}

/// Input report `0x43`: `[43, charge state, level %, battery mV (u16 LE), …]`.
/// Charge states (SDL `EChargeState`): 0 reset, 1 discharging, 2 charging, 3 source
/// validation, 4 charging done.
pub fn parse_battery(report: &[u8]) -> Option<Battery> {
    if report.len() < 15 || report[0] != REPORT_BATTERY {
        return None;
    }
    let charge = match report[1] {
        1 => Charge::Discharging,
        2 => Charge::Charging,
        4 => Charge::Full,
        _ => Charge::Unknown,
    };
    Some(Battery {
        level: report[2].min(100),
        charge,
        millivolts: Some(u16::from_le_bytes([report[3], report[4]])),
    })
}

/// Input report `0x79`: 1 = the controller disconnected, 2 = it connected.
pub fn parse_wireless(report: &[u8]) -> Option<bool> {
    match report {
        [REPORT_WIRELESS, 1, ..] => Some(false),
        [REPORT_WIRELESS, 2, ..] => Some(true),
        _ => None,
    }
}

/// Feature report `0x01`, `SET_SETTINGS_VALUES` with one setting:
/// `[01, 87, 03 (payload length), 2d, value u16 LE, 0…]`, 64 bytes.
pub fn encode_led_brightness(percent: u16) -> [u8; FEATURE_LEN] {
    let mut p = [0; FEATURE_LEN];
    let [lo, hi] = percent.min(MAX_LED_BRIGHTNESS).to_le_bytes();
    p[..6].copy_from_slice(&[
        FEATURE_REPORT_ID,
        ID_SET_SETTINGS_VALUES,
        3,
        SETTING_LED_USER_BRIGHTNESS,
        lo,
        hi,
    ]);
    p
}

/// The battery `hid-steam` registers while Steam isn't running (`steam-<serial>`).
fn read_power_supply(dir: &Path) -> Option<Battery> {
    let get = |f: &str| {
        fs::read_to_string(dir.join(f))
            .ok()
            .map(|s| s.trim().to_string())
    };
    let level = get("capacity")?.parse::<u8>().ok()?.min(100);
    let charge = match get("status").as_deref() {
        Some("Charging") => Charge::Charging,
        Some("Discharging") | Some("Not charging") => Charge::Discharging,
        Some("Full") => Charge::Full,
        _ => Charge::Unknown,
    };
    let millivolts = get("voltage_now")
        .and_then(|v| v.parse::<u32>().ok())
        .map(|uv| (uv / 1000).min(u16::MAX as u32) as u16);
    Some(Battery {
        level,
        charge,
        millivolts,
    })
}

/// The puck's `steam-*` power supply, if `hid-steam` registered one (the controller is
/// connected and Steam doesn't hold the nodes).
fn find_power_supply(sys: &Path) -> Option<PathBuf> {
    fs::read_dir(sys.join("class/power_supply"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("steam-"))
                && fs::canonicalize(p.join("device"))
                    .is_ok_and(|d| d.to_string_lossy().contains("28DE:1304"))
        })
}

/// True when the Steam client runs (a process named `steam`) or any process other than `me`
/// holds one of `nodes` open.
fn steam_running(proc: &Path, nodes: &[PathBuf], me: u32) -> bool {
    let Ok(entries) = fs::read_dir(proc) else {
        return false;
    };
    entries.flatten().any(|e| {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            return false;
        };
        if pid == me {
            return false;
        }
        let is_steam = fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == "steam");
        is_steam
            || fs::read_dir(e.path().join("fd")).is_ok_and(|fds| {
                fds.flatten()
                    .filter_map(|fd| fs::read_link(fd.path()).ok())
                    .any(|target| nodes.contains(&target))
            })
    })
}

/// What the last poll found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Status {
    steam: bool,
    connected: Option<bool>,
    battery: Option<Battery>,
}

pub struct SteamController {
    /// The slot nodes (interfaces 2–5).
    slots: Vec<HidrawNode>,
    status: Status,
    led: Option<u16>,
}

pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    let slots: Vec<_> = hidraw::find(VENDOR_ID, PUCK_PRODUCT_ID)
        .into_iter()
        .filter(|n| n.interface.is_some_and(|i| SLOT_INTERFACES.contains(&i)))
        .collect();
    if slots.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![Box::new(SteamController {
        slots,
        status: Status::default(),
        led: None,
    })])
}

/// Listens on the slot nodes while Steam holds them: a slot with traffic has the controller;
/// on it, wait up to `window` for a battery report. Reads only, then closes.
fn listen(slots: &[HidrawNode], window: Duration) -> io::Result<(Option<bool>, Option<Battery>)> {
    let mut buf = [0u8; 128];
    for node in slots {
        let dev = Hidraw::open(node)?;
        let Ok(n) = dev.read_timeout(&mut buf, Duration::from_millis(100)) else {
            continue;
        };
        if n == 0 {
            continue; // nothing on this slot
        }
        let mut connected = Some(true);
        let end = Instant::now() + window;
        let mut report = buf[..n].to_vec();
        loop {
            if let Some(c) = parse_wireless(&report) {
                connected = Some(c);
            }
            if let Some(b) = parse_battery(&report) {
                return Ok((connected, Some(b)));
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok((connected, None));
            }
            match dev.read_timeout(&mut buf, left) {
                Ok(0) | Err(_) => return Ok((connected, None)),
                Ok(n) => report = buf[..n].to_vec(),
            }
        }
    }
    Ok((Some(false), None))
}

impl SteamController {
    fn node_paths(&self) -> Vec<PathBuf> {
        self.slots.iter().map(|n| n.dev.clone()).collect()
    }

    fn poll(&mut self) -> io::Result<()> {
        let steam = steam_running(Path::new("/proc"), &self.node_paths(), std::process::id());
        if steam {
            let (connected, battery) = listen(&self.slots, Duration::from_millis(1500))?;
            self.status = Status {
                steam,
                connected,
                // A battery report may not arrive in every window: keep the last one.
                battery: battery.or(self.status.battery.filter(|_| connected == Some(true))),
            };
        } else {
            let psy = find_power_supply(Path::new("/sys"));
            self.status = Status {
                steam,
                connected: Some(psy.is_some()),
                battery: psy.as_deref().and_then(read_power_supply),
            };
        }
        Ok(())
    }

    /// Why the LED can't be dimmed right now, if it can't.
    fn led_blocked(&self) -> Option<&'static str> {
        if self.status.steam {
            Some("Steam is running and owns the controller")
        } else if self.status.connected != Some(true) {
            Some("the controller isn't connected")
        } else if !LED_WRITE_VERIFIED {
            Some("waiting for its first hardware check")
        } else {
            None
        }
    }

    fn build_controls(&self) -> Vec<Control> {
        let s = self.status;
        let steam = if s.steam {
            "Running (it owns the controller; this app only reads)"
        } else {
            "Not running"
        };
        let connection = match s.connected {
            Some(true) => "Connected",
            Some(false) => "Not connected (off or out of range)",
            None => "Unknown",
        };
        let battery = match s.battery {
            Some(b) => {
                let charge = match b.charge {
                    Charge::Charging => ", charging",
                    Charge::Full => ", full",
                    Charge::Discharging => "",
                    Charge::Unknown => ", charge state unknown",
                };
                format!("{} %{charge}", b.level)
            }
            None => "Unknown".into(),
        };
        let blocked = self.led_blocked();
        let label = match blocked {
            Some(why) => format!("Steam-button LED brightness (unavailable: {why})"),
            None => "Steam-button LED brightness".into(),
        };
        let mut led = Control::new(
            "led_brightness",
            &label,
            Kind::Slider {
                // Can't be read back: unknown until this app sets it.
                value: self.led.map_or(f32::NAN, f32::from),
                min: 0.0,
                max: MAX_LED_BRIGHTNESS as f32,
                step: 1.0,
                unit: "%".into(),
            },
        );
        led.enabled = blocked.is_none();
        vec![
            Control::new("steam", "Steam client", Kind::Readout(steam.into())),
            Control::new("connection", "Controller", Kind::Readout(connection.into())),
            Control::new("battery", "Battery", Kind::Readout(battery)),
            led,
        ]
    }

    /// The slot node that carries the connected controller, from the power supply's device.
    fn connected_slot(&self) -> Option<&HidrawNode> {
        let psy = find_power_supply(Path::new("/sys"))?;
        let hid = fs::canonicalize(psy.join("device")).ok()?;
        self.slots.iter().find(|n| {
            let name = n.dev.file_name().unwrap_or_default();
            fs::canonicalize(Path::new("/sys/class/hidraw").join(name).join("device"))
                .is_ok_and(|d| d == hid)
        })
    }
}

impl Device for SteamController {
    fn id(&self) -> String {
        format!("steam_controller:{VENDOR_ID:04x}:{PUCK_PRODUCT_ID:04x}")
    }

    fn name(&self) -> String {
        "Steam Controller (wireless puck)".into()
    }

    fn kind(&self) -> DeviceKind {
        DeviceKind::Other
    }

    fn controls(&mut self) -> io::Result<Vec<Control>> {
        self.poll()?;
        Ok(self.build_controls())
    }

    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        apply(&mut self.build_controls(), control, value)?;
        // Check again right before writing: Steam may have started since the last poll.
        self.poll()?;
        if let Some(why) = self.led_blocked() {
            return Err(io::Error::other(format!(
                "LED brightness unavailable: {why}"
            )));
        }
        let Value::Number(v) = value else {
            unreachable!("apply accepted {value:?} for {control}")
        };
        let node = self
            .connected_slot()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no connected slot"))?;
        let percent = *v as u16;
        // Open, send, close: hid-steam steps back only while the node is open.
        Hidraw::open(node)?.send_feature(&encode_led_brightness(percent))?;
        self.led = Some(percent.min(MAX_LED_BRIGHTNESS));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rgbgui-steam-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn battery_report() {
        // charge 2 (charging), 87 %, 3950 mV, then system/input voltages, currents, temperature.
        let r = [0x43, 2, 87, 0x6e, 0x0f, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            parse_battery(&r),
            Some(Battery {
                level: 87,
                charge: Charge::Charging,
                millivolts: Some(3950)
            })
        );
        let mut done = r;
        done[1] = 4;
        assert_eq!(parse_battery(&done).unwrap().charge, Charge::Full);
        let mut odd = r;
        odd[1] = 3; // source validation
        odd[2] = 250;
        let b = parse_battery(&odd).unwrap();
        assert_eq!((b.charge, b.level), (Charge::Unknown, 100));
        assert_eq!(parse_battery(&r[..14]), None, "short report");
        assert_eq!(parse_battery(&[0x42; 15]), None, "other report");
    }

    #[test]
    fn wireless_report() {
        assert_eq!(parse_wireless(&[0x79, 2]), Some(true));
        assert_eq!(parse_wireless(&[0x79, 1]), Some(false));
        assert_eq!(parse_wireless(&[0x79, 0]), None);
        assert_eq!(parse_wireless(&[0x43, 2]), None);
    }

    #[test]
    fn led_brightness_frame() {
        let p = encode_led_brightness(40);
        assert_eq!(p.len(), 64);
        assert_eq!(p[..6], [0x01, 0x87, 0x03, 0x2d, 40, 0]);
        assert!(p[6..].iter().all(|&b| b == 0));
        assert_eq!(encode_led_brightness(500)[4..6], [100, 0], "clamped to 100");
    }

    #[test]
    fn power_supply_fixture() {
        let d = tmp("psy");
        fs::write(d.join("capacity"), "64\n").unwrap();
        fs::write(d.join("status"), "Discharging\n").unwrap();
        fs::write(d.join("voltage_now"), "3812000\n").unwrap();
        assert_eq!(
            read_power_supply(&d),
            Some(Battery {
                level: 64,
                charge: Charge::Discharging,
                millivolts: Some(3812)
            })
        );
        fs::write(d.join("status"), "Full\n").unwrap();
        fs::remove_file(d.join("voltage_now")).unwrap();
        assert_eq!(read_power_supply(&d).unwrap().millivolts, None);
        assert_eq!(read_power_supply(&d).unwrap().charge, Charge::Full);
        fs::remove_file(d.join("capacity")).unwrap();
        assert_eq!(read_power_supply(&d), None);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn steam_detection_by_name_or_held_node() {
        let proc = tmp("proc");
        let node = proc.join("hidraw8");
        fs::write(&node, "").unwrap();
        let add = |pid: u32, comm: &str, holds: bool| {
            let p = proc.join(pid.to_string());
            fs::create_dir_all(p.join("fd")).unwrap();
            fs::write(p.join("comm"), format!("{comm}\n")).unwrap();
            if holds {
                std::os::unix::fs::symlink(&node, p.join("fd/7")).unwrap();
            }
        };
        add(10, "bash", false);
        assert!(!steam_running(&proc, std::slice::from_ref(&node), 99));
        add(11, "rgbgui", true); // ourselves
        assert!(
            !steam_running(&proc, std::slice::from_ref(&node), 11),
            "our own handle doesn't count"
        );
        assert!(
            steam_running(&proc, std::slice::from_ref(&node), 99),
            "another holder counts"
        );
        add(12, "steam", false);
        assert!(steam_running(&proc, &[], 11), "the client itself counts");
        fs::remove_dir_all(&proc).unwrap();
    }

    fn device(status: Status) -> SteamController {
        SteamController {
            slots: Vec::new(),
            status,
            led: None,
        }
    }

    #[test]
    fn controls_show_status_and_grey_out_the_led_with_a_reason() {
        let battery = Some(Battery {
            level: 87,
            charge: Charge::Charging,
            millivolts: None,
        });
        let c = device(Status {
            steam: true,
            connected: Some(true),
            battery,
        })
        .build_controls();
        assert_eq!(c[2].kind, Kind::Readout("87 %, charging".into()));
        assert!(!c[3].enabled);
        assert!(c[3].label.contains("Steam is running"));
        assert!(matches!(c[3].kind, Kind::Slider { value, .. } if value.is_nan()));
        let c = device(Status {
            steam: false,
            connected: Some(false),
            battery: None,
        })
        .build_controls();
        assert_eq!(
            c[1].kind,
            Kind::Readout("Not connected (off or out of range)".into())
        );
        assert!(c[3].label.contains("isn't connected"));
        let c = device(Status {
            steam: false,
            connected: Some(true),
            battery,
        })
        .build_controls();
        assert_eq!(c[3].enabled, LED_WRITE_VERIFIED);
    }

    /// Live, read-only: while Steam runs it only listens on the slot nodes; otherwise it reads
    /// sysfs. `cargo test --lib live_status -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_status() {
        for mut d in probe().unwrap() {
            for c in d.controls().unwrap() {
                println!("{} = {:?} (enabled: {})", c.label, c.kind, c.enabled);
            }
        }
    }
}
