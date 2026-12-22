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
/// Pinned on purpose: one bit away are 0x86 (factory reset) and 0xA7 (calibrate trackpads).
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

/// Pids other than `me` under `proc`.
fn other_pids(proc: &Path, me: u32) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(proc)
        .into_iter()
        .flatten()
        .flatten()
        .filter(move |e| {
            e.file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
                .is_some_and(|pid| pid != me)
        })
        .map(|e| e.path())
}

/// A process named `steam` (the client or its launcher) runs.
fn steam_process(proc: &Path, me: u32) -> bool {
    other_pids(proc, me)
        .any(|p| fs::read_to_string(p.join("comm")).is_ok_and(|c| c.trim() == "steam"))
}

/// Another process holds `node` open: only then may we open it too, because our open and
/// close would otherwise make hid-steam drop and re-register the controller, which sends it
/// default mappings and settings.
fn held_by_other(proc: &Path, node: &Path, me: u32) -> bool {
    other_pids(proc, me).any(|p| {
        fs::read_dir(p.join("fd")).is_ok_and(|fds| {
            fds.flatten()
                .filter_map(|fd| fs::read_link(fd.path()).ok())
                .any(|target| target == node)
        })
    })
}

/// The slot whose client node shares a USB interface with the HID device under `psy`.
/// hid-steam puts its battery on the real HID device; the hidraw node we see belongs to its
/// client sibling, so they only meet at the interface (e.g. `1-5:1.2`).
fn slot_for_power_supply(sys: &Path, psy: &Path, nodes: &[PathBuf]) -> Option<usize> {
    let interface = fs::canonicalize(psy.join("device"))
        .ok()?
        .parent()?
        .to_path_buf();
    nodes.iter().position(|dev| {
        let name = dev.file_name().unwrap_or_default();
        fs::canonicalize(sys.join("class/hidraw").join(name).join("device"))
            .is_ok_and(|d| d.parent() == Some(interface.as_path()))
    })
}

/// Waits up to `timeout` for one input report on a read-only node; `Ok(0)` if none came.
fn read_report(file: &fs::File, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let mut pfd = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: one valid pollfd.
    match unsafe { libc::poll(&mut pfd, 1, ms) } {
        r if r < 0 => Err(io::Error::last_os_error()),
        0 => Ok(0),
        _ if pfd.revents & libc::POLLIN == 0 => Err(io::Error::from_raw_os_error(libc::ENODEV)),
        _ => (&*file).read(buf),
    }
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

/// Listens on the slot nodes another process (Steam) holds: a slot with traffic has the
/// controller; on it, wait up to `window` for a battery report (it comes every ~3.5 s).
/// Opens read-only, writes nothing, and skips a node nobody else holds.
fn listen(slots: &[HidrawNode], window: Duration) -> io::Result<(Option<bool>, Option<Battery>)> {
    let (proc, me) = (Path::new("/proc"), std::process::id());
    let mut buf = [0u8; 128];
    for node in slots.iter().filter(|n| held_by_other(proc, &n.dev, me)) {
        let file = fs::File::open(&node.dev)?;
        hidraw::verify(&file, node)?;
        if !held_by_other(proc, &node.dev, me) {
            continue; // Steam let go meanwhile: close at once
        }
        let Ok(n) = read_report(&file, &mut buf, Duration::from_millis(100)) else {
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
            match read_report(&file, &mut buf, left) {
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
        let (proc, me) = (Path::new("/proc"), std::process::id());
        let held = self.slots.iter().any(|n| held_by_other(proc, &n.dev, me));
        let steam = held || steam_process(proc, me);
        if held {
            // Long enough to catch one battery report the first time, shorter afterwards.
            let window = if self.status.battery.is_some() {
                1500
            } else {
                4000
            };
            let (connected, battery) = listen(&self.slots, Duration::from_millis(window))?;
            self.status = Status {
                steam,
                connected,
                // A battery report may not arrive in every window: keep the last one.
                battery: battery.or(self.status.battery.filter(|_| connected == Some(true))),
            };
        } else {
            // Nobody holds the nodes, so hid-steam owns the controller: read its sysfs battery
            // and open nothing.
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
        let sys = Path::new("/sys");
        let psy = find_power_supply(sys)?;
        slot_for_power_supply(sys, &psy, &self.node_paths()).map(|i| &self.slots[i])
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
        if !LED_WRITE_VERIFIED {
            return Err(io::Error::other(
                "LED brightness unavailable: waiting for its first hardware check",
            ));
        }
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
        let percent = v.round() as u16;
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
    fn steam_detection_and_node_holders() {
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
        assert!(!held_by_other(&proc, &node, 99));
        assert!(!steam_process(&proc, 99));
        // Steam's launcher alone: a "steam" process, but nobody holds the node, so we must not
        // open it.
        add(12, "steam", false);
        assert!(steam_process(&proc, 99));
        assert!(!held_by_other(&proc, &node, 99));
        add(11, "rgbgui", true); // ourselves
        assert!(
            !held_by_other(&proc, &node, 11),
            "our own handle doesn't count"
        );
        assert!(held_by_other(&proc, &node, 99), "another holder counts");
        fs::remove_dir_all(&proc).unwrap();
    }

    #[test]
    fn slot_found_through_the_shared_usb_interface() {
        // hid-steam's battery hangs off the real HID device (.0033); the hidraw node we use
        // belongs to its client sibling (.0034) under the same interface.
        let sys = tmp("sys");
        let iface2 = sys.join("devices/usb1/1-5/1-5:1.2");
        let iface3 = sys.join("devices/usb1/1-5/1-5:1.3");
        for d in [
            iface2.join("0003:28DE:1304.0033"),
            iface2.join("0003:28DE:1304.0034"),
            iface3.join("0003:28DE:1304.0036"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let psy = sys.join("class/power_supply/steam-ABC");
        fs::create_dir_all(&psy).unwrap();
        std::os::unix::fs::symlink(iface2.join("0003:28DE:1304.0033"), psy.join("device")).unwrap();
        for (node, dev) in [
            ("hidraw9", iface3.join("0003:28DE:1304.0036")),
            ("hidraw8", iface2.join("0003:28DE:1304.0034")),
        ] {
            fs::create_dir_all(sys.join("class/hidraw").join(node)).unwrap();
            std::os::unix::fs::symlink(dev, sys.join("class/hidraw").join(node).join("device"))
                .unwrap();
        }
        let nodes = [PathBuf::from("/dev/hidraw9"), PathBuf::from("/dev/hidraw8")];
        let found = slot_for_power_supply(&sys, &psy, &nodes);
        assert_eq!(
            found,
            Some(1),
            "hidraw8 shares 1-5:1.2 with the battery's device"
        );
        fs::remove_dir_all(&sys).unwrap();
    }

    #[test]
    fn led_frames_are_pinned_and_set_refuses_until_verified() {
        let mut zero = [0u8; 64];
        zero[..6].copy_from_slice(&[0x01, 0x87, 0x03, 0x2d, 0x00, 0x00]);
        assert_eq!(encode_led_brightness(0), zero);
        let mut full = [0u8; 64];
        full[..6].copy_from_slice(&[0x01, 0x87, 0x03, 0x2d, 0x64, 0x00]);
        assert_eq!(encode_led_brightness(100), full);
        let mut d = device(Status {
            steam: false,
            connected: Some(true),
            battery: None,
        });
        let e = d.set("led_brightness", &Value::Number(50.0)).unwrap_err();
        assert!(LED_WRITE_VERIFIED || e.to_string().contains("first hardware check"));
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

    /// LED step with the user (#12): a long-running harness fed one command per line from the
    /// FIFO in `STEAM_LED_FIFO` (`open`, `led <0-100>`, `close`, `quit`), so the slot can stay
    /// open across questions. Needs the opt-in, and refuses while Steam runs or holds a node.
    /// `STEAM_LED_DRY=1` prints the frames and opens nothing.
    #[test]
    #[ignore]
    fn steam_led_session() {
        use std::io::{BufRead, Write};
        let dry = std::env::var_os("STEAM_LED_DRY").is_some();
        if !dry
            && !crate::devices::live_write_opt_in(
                "devices::steam_controller::tests::steam_led_session",
            )
        {
            return;
        }
        let show = |p: &[u8; FEATURE_LEN]| {
            let n = FEATURE_LEN - p.iter().rev().take_while(|&&b| b == 0).count();
            let hex: Vec<String> = p[..n].iter().map(|b| format!("{b:02x}")).collect();
            println!("frame: {} (rest zero, {} bytes)", hex.join(" "), p.len());
        };
        if dry {
            for v in [0, 100, 0] {
                show(&encode_led_brightness(v));
            }
            return;
        }
        let slots: Vec<HidrawNode> = hidraw::find(VENDOR_ID, PUCK_PRODUCT_ID)
            .into_iter()
            .filter(|n| n.interface.is_some_and(|i| SLOT_INTERFACES.contains(&i)))
            .collect();
        let (proc, me) = (Path::new("/proc"), std::process::id());
        let paths: Vec<PathBuf> = slots.iter().map(|n| n.dev.clone()).collect();
        let fifo = std::env::var("STEAM_LED_FIFO").expect("STEAM_LED_FIFO");
        let mut dev: Option<Hidraw> = None;
        let mut out = std::io::stdout();
        for line in io::BufReader::new(fs::File::open(&fifo).unwrap()).lines() {
            let line = line.unwrap();
            let words: Vec<&str> = line.split_whitespace().collect();
            match words.as_slice() {
                ["open"] => {
                    assert!(!steam_process(proc, me), "Steam is running: refusing");
                    assert!(
                        !paths.iter().any(|n| held_by_other(proc, n, me)),
                        "a slot node is held: refusing"
                    );
                    let psy =
                        find_power_supply(Path::new("/sys")).expect("controller not connected");
                    let i =
                        slot_for_power_supply(Path::new("/sys"), &psy, &paths).expect("no slot");
                    dev = Some(Hidraw::open(&slots[i]).unwrap());
                    println!("opened {}", slots[i].dev.display());
                }
                ["led", v] => {
                    let p = encode_led_brightness(v.parse().unwrap());
                    show(&p);
                    dev.as_ref().expect("open first").send_feature(&p).unwrap();
                    println!("sent led {v}");
                }
                ["close"] => {
                    dev = None;
                    println!("closed");
                }
                ["quit"] => break,
                other => println!("ignored {other:?}"),
            }
            out.flush().unwrap();
        }
    }
}
