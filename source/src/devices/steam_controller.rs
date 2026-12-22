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
/// Pinned on purpose: one bit away are 0xA9 (set serial number), 0x88 (clear settings),
/// 0x81 (clear digital mappings) and 0x8B.
const ID_GET_SETTINGS_VALUES: u8 = 0x89;
/// `SETTING_LED_USER_BRIGHTNESS`, entry 45 of the controller's settings enum.
const SETTING_LED_USER_BRIGHTNESS: u8 = 0x2d;
pub const MAX_LED_BRIGHTNESS: u16 = 100;

/// The LED frame was checked byte for byte and live with the user (2026-12-22): 0 turned the
/// LED off and 100 back on. hid-steam resets it when it takes the controller back, unless its
/// `lizard_mode` is off or we hold the node (see [`SteamController`]).
pub const LED_WRITE_VERIFIED: bool = true;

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

/// Feature report `0x01`, `GET_SETTINGS_VALUES` asking for one setting:
/// `[01, 89, 03, setting, 0, 0, 0…]`, 64 bytes. SDL types the request and the reply as the same
/// `{setting, u16 value}` list as `SET_SETTINGS_VALUES`; the controller fills in the values.
pub fn encode_get_setting(setting: u8) -> [u8; FEATURE_LEN] {
    let mut p = [0; FEATURE_LEN];
    p[..4].copy_from_slice(&[FEATURE_REPORT_ID, ID_GET_SETTINGS_VALUES, 3, setting]);
    p
}

/// The reply to [`encode_get_setting`], read with a get-feature of report `0x01`:
/// `[01, 89, len, (setting, value u16 LE)…]`. Returns the value of `setting` if it's there.
pub fn parse_setting_reply(reply: &[u8], setting: u8) -> Option<u16> {
    let [FEATURE_REPORT_ID, ID_GET_SETTINGS_VALUES, len, rest @ ..] = reply else {
        return None;
    };
    rest.get(..(*len as usize).min(rest.len()))?
        .as_chunks::<3>()
        .0
        .iter()
        .find(|t| t[0] == setting)
        .map(|t| u16::from_le_bytes([t[1], t[2]]))
}

/// Asks the controller for its LED brightness through an open slot node.
/// The wireless controller sometimes stalls a feature report (EPIPE) while the puck relays it
/// over the air; the kernel retries those up to 50 times, 20 ms apart. Retries EPIPE only and
/// counts the retries.
fn retry_epipe<T>(retries: &mut u32, mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..50 {
        match f() {
            Err(e) if e.raw_os_error() == Some(libc::EPIPE) => {
                *retries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            r => return r,
        }
    }
    f()
}

/// The puck relays the query over the air, so the reply may take a moment: a reply that
/// doesn't parse is asked for again, at most 5 times.
// shortcut: only the live harness reads back until the frame passes its byte check and a live
// run; then the driver can show the held LED's real value.
#[cfg(test)]
fn read_led(dev: &Hidraw, retries: &mut u32) -> io::Result<(Option<u16>, Vec<u8>)> {
    let query = encode_get_setting(SETTING_LED_USER_BRIGHTNESS);
    retry_epipe(retries, || dev.send_feature(&query))?;
    let mut last = Vec::new();
    for _ in 0..5 {
        let mut buf = [0u8; FEATURE_LEN];
        let n = retry_epipe(retries, || {
            buf[0] = FEATURE_REPORT_ID;
            dev.get_feature(&mut buf)
        })?;
        last = buf[..n].to_vec();
        if let Some(v) = parse_setting_reply(&last, SETTING_LED_USER_BRIGHTNESS) {
            return Ok((Some(v), last));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok((None, last))
}

/// For the harness: the read-back value, or an error carrying the raw reply when it doesn't
/// echo `89 03 2d` (the session stops there).
#[cfg(test)]
fn read_led_or_stop(dev: &Hidraw) -> io::Result<String> {
    let mut retries = 0;
    let (v, raw) = read_led(dev, &mut retries)
        .map_err(|e| io::Error::new(e.kind(), format!("{e} (after {retries} EPIPE retries)")))?;
    let hex: Vec<String> = raw.iter().map(|b| format!("{b:02x}")).collect();
    match v {
        Some(v) => Ok(format!(
            "0x2d reads {v} (reply {}; {retries} EPIPE retries)",
            hex[..6.min(hex.len())].join(" ")
        )),
        None => Err(io::Error::other(format!(
            "reply doesn't echo 89 03 2d: {}",
            hex.join(" ")
        ))),
    }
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
    /// hid-steam's `lizard_mode` parameter. When on, hid-steam resets the controller's
    /// settings (LED included) whenever it takes the controller back.
    lizard: Option<bool>,
}

/// What the user can run themselves to turn hid-steam's mouse mode off.
pub const LIZARD_OFF_COMMANDS: &str = "Now: echo N | sudo tee /sys/module/hid_steam/parameters/lizard_mode\n\
     For every boot: echo 'options hid_steam lizard_mode=N' | sudo tee /etc/modprobe.d/hid-steam.conf";

/// hid-steam's `lizard_mode` module parameter (`Y`/`N`); root changes it, we only read it.
fn lizard_mode(sys: &Path) -> Option<bool> {
    match fs::read_to_string(sys.join("module/hid_steam/parameters/lizard_mode"))
        .ok()?
        .trim()
    {
        "Y" | "1" => Some(true),
        "N" | "0" => Some(false),
        _ => None,
    }
}

/// While Steam isn't running, hid-steam owns the controller. Writing the LED means opening a
/// slot node, and when it's closed hid-steam takes the controller back; with `lizard_mode` on
/// that resets the LED. So the user chooses: hold the node (the LED keeps its setting, but
/// hid-steam's gamepad and mouse input are off while held), or keep the controller usable
/// outside Steam (set `lizard_mode=N` as root, or don't dim).
pub struct SteamController {
    /// The slot nodes (interfaces 2–5).
    slots: Vec<HidrawNode>,
    status: Status,
    led: Option<u16>,
    /// The slot node we hold open at the user's request, and which slot it is.
    held: Option<(Hidraw, usize)>,
    /// EPIPE retries the last LED write needed (logged by the live harness).
    epipe_retries: u32,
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
        held: None,
        epipe_retries: 0,
    })])
}

/// Reads reports with `read` (`Ok(0)` = nothing within the timeout) for up to `window`:
/// returns whether the controller is connected (any traffic, or `0x79`) and a battery report
/// if one came. A first wait of 100 ms decides whether there's traffic at all.
fn watch(
    mut read: impl FnMut(&mut [u8], Duration) -> io::Result<usize>,
    window: Duration,
) -> (Option<bool>, Option<Battery>) {
    let mut buf = [0u8; 128];
    let Ok(n) = read(&mut buf, Duration::from_millis(100)) else {
        return (None, None);
    };
    if n == 0 {
        return (Some(false), None); // nothing on this slot
    }
    let mut connected = Some(true);
    let end = Instant::now() + window;
    let mut report = buf[..n].to_vec();
    loop {
        if let Some(c) = parse_wireless(&report) {
            connected = Some(c);
        }
        if let Some(b) = parse_battery(&report) {
            return (connected, Some(b));
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return (connected, None);
        }
        match read(&mut buf, left) {
            Ok(0) | Err(_) => return (connected, None),
            Ok(n) => report = buf[..n].to_vec(),
        }
    }
}

/// Listens on the slot nodes another process (Steam) holds: a slot with traffic has the
/// controller; on it, wait up to `window` for a battery report (it comes every ~3.5 s).
/// Opens read-only, writes nothing, and skips a node nobody else holds.
fn listen(slots: &[HidrawNode], window: Duration) -> io::Result<(Option<bool>, Option<Battery>)> {
    let (proc, me) = (Path::new("/proc"), std::process::id());
    for node in slots.iter().filter(|n| held_by_other(proc, &n.dev, me)) {
        let file = fs::File::open(&node.dev)?;
        hidraw::verify(&file, node)?;
        if !held_by_other(proc, &node.dev, me) {
            continue; // Steam let go meanwhile: close at once
        }
        match watch(|buf, t| read_report(&file, buf, t), window) {
            (Some(false), _) | (None, _) => continue,
            found => return Ok(found),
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
        let lizard = lizard_mode(Path::new("/sys"));
        if steam && self.held.is_some() {
            // Steam owns the controller now: let go at once (it applies its own LED level).
            self.held = None;
            self.led = None;
        }
        // Long enough to catch one battery report the first time, shorter afterwards.
        let window = Duration::from_millis(if self.status.battery.is_some() {
            1500
        } else {
            4000
        });
        let keep = |s: &Status, connected: Option<bool>, battery: Option<Battery>| {
            // A battery report may not arrive in every window: keep the last one.
            battery.or(s.battery.filter(|_| connected == Some(true)))
        };
        if let Some((dev, _)) = &self.held {
            // We hold the node, so hid-steam dropped its sysfs battery: read our own handle.
            // Its queue keeps the oldest reports once full, so drain those first.
            let mut buf = [0u8; 128];
            for _ in 0..256 {
                if !matches!(dev.read_timeout(&mut buf, Duration::ZERO), Ok(n) if n > 0) {
                    break;
                }
            }
            let (connected, battery) = watch(|b, t| dev.read_timeout(b, t), window);
            self.status = Status {
                steam,
                connected,
                battery: keep(&self.status, connected, battery),
                lizard,
            };
        } else if held {
            let (connected, battery) = listen(&self.slots, window)?;
            self.status = Status {
                steam,
                connected,
                battery: keep(&self.status, connected, battery),
                lizard,
            };
        } else {
            // Nobody holds the nodes, so hid-steam owns the controller: read its sysfs battery
            // and open nothing.
            let psy = find_power_supply(Path::new("/sys"));
            self.status = Status {
                steam,
                connected: Some(psy.is_some()),
                battery: psy.as_deref().and_then(read_power_supply),
                lizard,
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
        } else if self.held.is_none() && self.status.lizard != Some(false) {
            Some(
                "hid-steam would reset it at once; turn on \"Hold the controller\" below, or \
                 keep the controller usable outside Steam by setting hid_steam lizard_mode=N \
                 (as root)",
            )
        } else {
            None
        }
    }

    /// Why holding the controller isn't possible right now, if it isn't.
    fn hold_blocked(&self) -> Option<&'static str> {
        if self.status.steam {
            Some("Steam is running")
        } else if self.status.connected != Some(true) && self.held.is_none() {
            Some("the controller isn't connected")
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
        let mut out = vec![
            Control::new("steam", "Steam client", Kind::Readout(steam.into())),
            Control::new("connection", "Controller", Kind::Readout(connection.into())),
            Control::new("battery", "Battery", Kind::Readout(battery)),
            led,
        ];
        if s.lizard == Some(false) {
            out.push(Control::new(
                "led_note",
                "LED setting",
                Kind::Readout(
                    "Kept until the controller powers off (hid_steam lizard_mode is off, so the \
                     controller works as a gamepad outside Steam but not as a mouse)"
                        .into(),
                ),
            ));
        } else {
            let mut hold = Control::new(
                "hold",
                "Hold the controller to keep the LED setting (while held it won't work as a \
                 gamepad or mouse outside Steam; turning this off resets the LED)",
                Kind::Toggle(Some(self.held.is_some())),
            );
            hold.enabled = self.hold_blocked().is_none();
            out.push(hold);
            // This app never asks for root: it shows the commands for the user to run.
            out.push(Control::new(
                "lizard_how",
                "Or keep the LED setting without holding: turn off hid-steam's mouse mode \
                 (the controller stays a gamepad outside Steam)",
                Kind::Readout(LIZARD_OFF_COMMANDS.into()),
            ));
        }
        out
    }

    /// The slot node that carries the connected controller, from the power supply's device.
    fn connected_slot(&self) -> Option<(&HidrawNode, usize)> {
        let sys = Path::new("/sys");
        let psy = find_power_supply(sys)?;
        slot_for_power_supply(sys, &psy, &self.node_paths()).map(|i| (&self.slots[i], i))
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
        match (control, value) {
            ("hold", Value::Bool(on)) => {
                if !*on {
                    // Closing hands the controller back to hid-steam, which resets the LED.
                    self.held = None;
                    self.led = None;
                    return Ok(());
                }
                if let Some(why) = self.hold_blocked() {
                    return Err(io::Error::other(format!(
                        "can't hold the controller: {why}"
                    )));
                }
                if self.held.is_none() {
                    let (node, i) = self.connected_slot().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::NotFound, "no connected slot")
                    })?;
                    self.held = Some((Hidraw::open(node)?, i));
                }
                Ok(())
            }
            ("led_brightness", Value::Number(v)) => {
                if let Some(why) = self.led_blocked() {
                    return Err(io::Error::other(format!(
                        "LED brightness unavailable: {why}"
                    )));
                }
                let frame = encode_led_brightness(v.round() as u16);
                let mut retries = 0;
                match &self.held {
                    Some((dev, _)) => retry_epipe(&mut retries, || dev.send_feature(&frame))?,
                    None => {
                        // lizard_mode is off: open, send, close, and the value sticks.
                        let (node, _) = self.connected_slot().ok_or_else(|| {
                            io::Error::new(io::ErrorKind::NotFound, "no connected slot")
                        })?;
                        let dev = Hidraw::open(node)?;
                        retry_epipe(&mut retries, || dev.send_feature(&frame))?;
                    }
                }
                self.epipe_retries = retries;
                self.led = Some((v.round() as u16).min(MAX_LED_BRIGHTNESS));
                Ok(())
            }
            _ => unreachable!("apply accepted {value:?} for {control}"),
        }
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
    fn led_frames_are_pinned() {
        let mut zero = [0u8; 64];
        zero[..6].copy_from_slice(&[0x01, 0x87, 0x03, 0x2d, 0x00, 0x00]);
        assert_eq!(encode_led_brightness(0), zero);
        let mut full = [0u8; 64];
        full[..6].copy_from_slice(&[0x01, 0x87, 0x03, 0x2d, 0x64, 0x00]);
        assert_eq!(encode_led_brightness(100), full);
    }

    #[test]
    fn get_setting_frame_and_reply() {
        let mut want = [0u8; 64];
        want[..4].copy_from_slice(&[0x01, 0x89, 0x03, 0x2d]);
        assert_eq!(encode_get_setting(SETTING_LED_USER_BRIGHTNESS), want);
        assert_eq!(
            ID_GET_SETTINGS_VALUES, 0x89,
            "pinned: 0xA9 would set the serial number"
        );
        let mut reply = [0u8; 64];
        reply[..6].copy_from_slice(&[0x01, 0x89, 0x03, 0x2d, 0x28, 0x00]);
        assert_eq!(parse_setting_reply(&reply, 0x2d), Some(40));
        reply[..9].copy_from_slice(&[0x01, 0x89, 0x06, 0x09, 0x01, 0x00, 0x2d, 0x64, 0x00]);
        assert_eq!(
            parse_setting_reply(&reply, 0x2d),
            Some(100),
            "found among several"
        );
        assert_eq!(parse_setting_reply(&reply, 0x2e), None);
        reply[1] = 0x87;
        assert_eq!(
            parse_setting_reply(&reply, 0x2d),
            None,
            "a reply to another command"
        );
        assert_eq!(parse_setting_reply(&[0x01, 0x89], 0x2d), None, "short");
    }

    #[test]
    fn epipe_is_retried_like_the_kernel_and_nothing_else() {
        let epipe = || io::Error::from_raw_os_error(libc::EPIPE);
        let (mut n, mut calls) = (0, 0);
        let r = retry_epipe(&mut n, || {
            calls += 1;
            if calls < 3 { Err(epipe()) } else { Ok(7) }
        });
        assert_eq!((r.unwrap(), n), (7, 2));
        let (mut n, mut calls) = (0, 0);
        let r: io::Result<()> = retry_epipe(&mut n, || {
            calls += 1;
            Err(io::Error::from_raw_os_error(libc::ENODEV))
        });
        assert!(
            r.is_err() && calls == 1 && n == 0,
            "other errors are not retried"
        );
        let (mut n, mut calls) = (0, 0);
        let r: io::Result<()> = retry_epipe(&mut n, || {
            calls += 1;
            Err(epipe())
        });
        assert!(
            r.is_err() && n == 50 && calls == 51,
            "50 retries, then give up"
        );
    }

    fn device(status: Status) -> SteamController {
        SteamController {
            slots: Vec::new(),
            status,
            led: None,
            held: None,
            epipe_retries: 0,
        }
    }

    #[test]
    fn controls_show_status_and_grey_out_the_led_with_a_reason() {
        let find = |c: &[Control], id: &str| c.iter().find(|c| c.id == id).cloned();
        let battery = Some(Battery {
            level: 87,
            charge: Charge::Charging,
            millivolts: None,
        });
        let st = |steam, connected, lizard| Status {
            steam,
            connected,
            battery,
            lizard,
        };
        // Steam running: everything that writes is greyed out.
        let c = device(st(true, Some(true), Some(true))).build_controls();
        assert_eq!(
            find(&c, "battery").unwrap().kind,
            Kind::Readout("87 %, charging".into())
        );
        let led = find(&c, "led_brightness").unwrap();
        assert!(!led.enabled && led.label.contains("Steam is running"));
        assert!(matches!(led.kind, Kind::Slider { value, .. } if value.is_nan()));
        assert!(!find(&c, "hold").unwrap().enabled);
        // Not connected.
        let c = device(st(false, Some(false), Some(true))).build_controls();
        assert!(
            find(&c, "led_brightness")
                .unwrap()
                .label
                .contains("isn't connected")
        );
        // lizard_mode on, not held: the LED needs the hold (off by default) or the command.
        let c = device(st(false, Some(true), Some(true))).build_controls();
        let led = find(&c, "led_brightness").unwrap();
        assert!(!led.enabled && led.label.contains("Hold the controller"));
        let hold = find(&c, "hold").unwrap();
        assert!(hold.enabled && hold.kind == Kind::Toggle(Some(false)));
        assert!(
            hold.label
                .contains("won't work as a gamepad or mouse outside Steam")
        );
        let how = find(&c, "lizard_how").unwrap();
        assert!(
            matches!(how.kind, Kind::Readout(t) if t.contains("lizard_mode") && t.contains("modprobe.d"))
        );
        // lizard_mode off: the LED works directly, no hold offered.
        let c = device(st(false, Some(true), Some(false))).build_controls();
        assert!(find(&c, "led_brightness").unwrap().enabled);
        assert!(find(&c, "hold").is_none() && find(&c, "led_note").is_some());
    }

    #[test]
    fn lizard_mode_parameter() {
        let sys = tmp("lizard");
        let p = sys.join("module/hid_steam/parameters");
        fs::create_dir_all(&p).unwrap();
        assert_eq!(lizard_mode(&sys), None);
        fs::write(p.join("lizard_mode"), "Y\n").unwrap();
        assert_eq!(lizard_mode(&sys), Some(true));
        fs::write(p.join("lizard_mode"), "N\n").unwrap();
        assert_eq!(lizard_mode(&sys), Some(false));
        fs::remove_dir_all(&sys).unwrap();
    }

    #[test]
    fn watch_reads_connection_and_the_next_battery_report() {
        let script = |reports: Vec<Vec<u8>>| {
            let mut it = reports.into_iter();
            move |buf: &mut [u8], _t: Duration| -> io::Result<usize> {
                Ok(it.next().map_or(0, |r| {
                    buf[..r.len()].copy_from_slice(&r);
                    r.len()
                }))
            }
        };
        let mut battery = vec![0x43, 1, 55, 0, 0];
        battery.resize(15, 0);
        let state = vec![0x42; 54];
        let (c, b) = watch(
            script(vec![state.clone(), state, battery]),
            Duration::from_secs(1),
        );
        assert_eq!((c, b.map(|b| b.level)), (Some(true), Some(55)));
        assert_eq!(
            watch(script(vec![]), Duration::from_secs(1)),
            (Some(false), None),
            "silent slot"
        );
        let (c, _) = watch(script(vec![vec![0x79, 1]]), Duration::ZERO);
        assert_eq!(c, Some(false), "a disconnect event wins over traffic");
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

    /// LED session through the real driver (#12), fed one command per line from the FIFO in
    /// `STEAM_LED_FIFO`, so the hold can last across commands:
    /// `hold`, `led <0-100>` (set() on the driver), `get` (read setting 0x2d back through the
    /// held node), `release`, `peek` (open, read 0x2d, close; only while nothing is held),
    /// `status`, `quit`. Needs the opt-in; the driver refuses while Steam runs.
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
        let show = |what: &str, p: &[u8; FEATURE_LEN]| {
            let n = FEATURE_LEN - p.iter().rev().take_while(|&&b| b == 0).count();
            let hex: Vec<String> = p[..n].iter().map(|b| format!("{b:02x}")).collect();
            println!("{what}: {} (rest zero, {} bytes)", hex.join(" "), p.len());
        };
        if dry {
            show("get", &encode_get_setting(SETTING_LED_USER_BRIGHTNESS));
            for v in [0, 100] {
                show(&format!("led {v}"), &encode_led_brightness(v));
            }
            return;
        }
        let slots: Vec<HidrawNode> = hidraw::find(VENDOR_ID, PUCK_PRODUCT_ID)
            .into_iter()
            .filter(|n| n.interface.is_some_and(|i| SLOT_INTERFACES.contains(&i)))
            .collect();
        let mut d = SteamController {
            slots,
            status: Status::default(),
            led: None,
            held: None,
            epipe_retries: 0,
        };
        let fifo = std::env::var("STEAM_LED_FIFO").expect("STEAM_LED_FIFO");
        let t0 = Instant::now();
        let mut out = std::io::stdout();
        for line in io::BufReader::new(fs::File::open(&fifo).unwrap()).lines() {
            let line = line.unwrap();
            let at = t0.elapsed().as_secs();
            let words: Vec<&str> = line.split_whitespace().collect();
            let result: io::Result<String> = match words.as_slice() {
                ["hold"] => d.set("hold", &Value::Bool(true)).map(|_| "held".into()),
                ["release"] => d
                    .set("hold", &Value::Bool(false))
                    .map(|_| "released".into()),
                ["led", v] => {
                    let v: f32 = v.parse().unwrap();
                    show("led", &encode_led_brightness(v as u16));
                    d.set("led_brightness", &Value::Number(v))
                        .map(|_| format!("led {v} sent ({} EPIPE retries)", d.epipe_retries))
                }
                ["get"] => match &d.held {
                    Some((dev, _)) => read_led_or_stop(dev),
                    None => Ok("not held".into()),
                },
                ["peek"] => (|| {
                    if d.held.is_some() {
                        return Ok("held: use get".into());
                    }
                    d.poll()?;
                    if d.status.steam {
                        return Ok("Steam is running: refusing".into());
                    }
                    let (node, _) = d
                        .connected_slot()
                        .ok_or_else(|| io::Error::other("no slot"))?;
                    let msg = read_led_or_stop(&Hidraw::open(node)?)?;
                    Ok(format!("{msg} (opened and closed)"))
                })(),
                ["status"] => d.controls().map(|c| {
                    c.iter()
                        .filter(|c| matches!(c.id.as_str(), "connection" | "battery" | "hold"))
                        .map(|c| format!("{} = {:?}", c.id, c.kind))
                        .collect::<Vec<_>>()
                        .join("; ")
                }),
                ["quit"] => break,
                other => Ok(format!("ignored {other:?}")),
            };
            match result {
                Ok(msg) => println!("[{at:>4}s] {line}: {msg}"),
                Err(e) => {
                    println!("[{at:>4}s] {line}: ERROR {e}");
                    break; // stop on the first error
                }
            }
            out.flush().unwrap();
        }
    }
}
