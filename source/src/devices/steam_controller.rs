//! Valve Steam Controller (2026) through its wireless puck, `28de:1304` (#12).
//!
//! Read-only battery and connection display, plus Steam-button LED dimming, auto power-off,
//! haptics settings, a test buzz and turning the controller off, all offered only while the
//! Steam client isn't running. The protocol facts come from SDL's (zlib)
//! `SDL_hidapi_steam_triton.c` / `controller_structs.h` (including the haptic-pulse layout,
//! `MsgHapticPulse`, output report `0x81`) and the feasibility notes on #12 and #77. The kernel's
//! `hid-steam` (GPL) was read for behaviour facts only, no code: how it shares the nodes, its
//! EPIPE retry policy, the left/right swap of the pulse's side on the wire, and the pulses it
//! sends itself (values and limits).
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
//!
//! Following the controller without polling (#294): while we don't hold a node, the kernel's
//! events for that battery say when the controller comes, goes or reports its battery. While we
//! hold one, a second handle on it gets the controller's own `0x79` and `0x43` reports.

use crate::model::{Control, Device, DeviceKind, Kind, Value, Watcher, apply, refusal};
use crate::transport::hidraw::{self, Hidraw, HidrawNode};
use crate::transport::uevent;
use std::fs;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

pub const VENDOR_ID: u16 = 0x28de;
pub const PUCK_PRODUCT_ID: u16 = 0x1304;
/// Controller slots: one HID interface each.
const SLOT_INTERFACES: std::ops::RangeInclusive<u8> = 2..=5;

const REPORT_BATTERY: u8 = 0x43;
const REPORT_WIRELESS: u8 = 0x79;
/// The controller's input, in its two layouts.
const REPORTS_INPUT: [u8; 2] = [0x42, 0x45];
const FEATURE_REPORT_ID: u8 = 0x01;
const FEATURE_LEN: usize = 64;
/// Pinned on purpose: one bit away are 0x86 (factory reset) and 0xA7 (calibrate trackpads).
const ID_SET_SETTINGS_VALUES: u8 = 0x87;
/// Pinned on purpose: one bit away are 0xA9 (set serial number), 0x88 (clear settings),
/// 0x81 (clear digital mappings) and 0x8B.
const ID_GET_SETTINGS_VALUES: u8 = 0x89;
/// `TURN_OFF_CONTROLLER`. Only [`encode_turn_off`] builds it, as one fixed frame; one bit away
/// is 0xBF (calibrate joystick), which nothing here can build.
const ID_TURN_OFF_CONTROLLER: u8 = 0x9F;
/// The only commands [`feature_frame`] builds; it refuses all others. The fixed turn-off frame
/// comes from [`encode_turn_off`] alone.
/// (`GET_SETTINGS_MAXS` 0x8B and `GET_SETTINGS_DEFAULTS` 0x8C stall on this firmware through
/// the puck, so they aren't here.)
const FEATURE_COMMANDS: [u8; 2] = [ID_SET_SETTINGS_VALUES, ID_GET_SETTINGS_VALUES];
/// Output report `HAPTIC_PULSE` (a different id space from the feature commands).
const REPORT_HAPTIC_PULSE: u8 = 0x81;
/// `side` on the wire: hid-steam swaps left and right "for legacy reasons", so 0 is the right
/// pad, 1 the left and 2 both.
pub const PAD_RIGHT: u8 = 0;
pub const PAD_LEFT: u8 = 1;
pub const PAD_BOTH: u8 = 2;
/// `SETTING_LED_USER_BRIGHTNESS`, entry 45 of the controller's settings enum.
const SETTING_LED_USER_BRIGHTNESS: u8 = 0x2d;
pub const MAX_LED_BRIGHTNESS: u16 = 100;

/// A controller setting the user can change, besides the LED: same rules as the LED (kept
/// while held, or with hid_steam lizard_mode=N; read back with 0x89).
pub struct SettingSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub help: &'static str,
    pub setting: u8,
    /// A toggle stores 0/1; otherwise a slider over `min..=max` in steps of `step`.
    pub toggle: bool,
    pub min: u16,
    pub max: u16,
    pub step: u16,
    pub unit: &'static str,
    /// How many of the controller's units one of `unit` is.
    pub scale: u16,
}

/// Values written and read back live, and each effect confirmed by the user, on 2026-12-22
/// (#77). Ranges aren't readable from the controller (0x8B/0x8C stall), so the timeout's range
/// stays around its default (900). Haptic intensity (`0x4f`, 1–4, read back exactly) isn't
/// offered: the user felt no difference between 1 and 4, neither in the test buzz nor in the
/// trackpads' own movement ticks.
pub const SETTINGS: [SettingSpec; 2] = [
    SettingSpec {
        id: "sleep_timeout",
        // The controller's unit is seconds: 60 switched it off after exactly 60 s idle (#77).
        label: "Auto power-off",
        help: "How long the controller waits, unused, before it switches itself off.",
        setting: 0x32,
        toggle: false,
        min: 1,
        max: 60,
        step: 1,
        unit: "min",
        scale: 60,
    },
    SettingSpec {
        id: "haptics",
        // Verified by touch: off stops the trackpads' movement ticks; the test pulse still plays.
        label: "Trackpad haptics",
        help: "Ticks while you move on a pad. The test buzz plays even when this is off.",
        setting: 0x46,
        toggle: true,
        min: 0,
        max: 1,
        step: 1,
        unit: "",
        scale: 1,
    },
];

impl SettingSpec {
    /// The controller's value for a UI change: 0/1 for a toggle; clamped and rounded to the nearest step,
    /// like `model::snap`.
    fn value_of(&self, v: &Value) -> Option<u16> {
        match (self.toggle, v) {
            (true, Value::Bool(b)) => Some(u16::from(*b)),
            (false, Value::Number(n)) => {
                let n = (n.round() as i64).clamp(self.min as i64, self.max as i64) as u16;
                let k = (n - self.min + self.step / 2) / self.step;
                Some((self.min + k * self.step).min(self.max) * self.scale)
            }
            _ => None,
        }
    }
}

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
    feature_frame(
        ID_SET_SETTINGS_VALUES,
        SETTING_LED_USER_BRIGHTNESS,
        percent.min(MAX_LED_BRIGHTNESS),
    )
}

/// The constructor of the settings feature reports: `[01, cmd, 03, setting, value u16 LE, 0…]`,
/// 64 bytes, for the pinned commands in [`FEATURE_COMMANDS`] only.
fn feature_frame(cmd: u8, setting: u8, value: u16) -> [u8; FEATURE_LEN] {
    assert!(
        FEATURE_COMMANDS.contains(&cmd),
        "feature command {cmd:#04x} is not allowed"
    );
    let mut p = [0; FEATURE_LEN];
    let [lo, hi] = value.to_le_bytes();
    p[..6].copy_from_slice(&[FEATURE_REPORT_ID, cmd, 3, setting, lo, hi]);
    p
}

/// Feature report `0x01`, `TURN_OFF_CONTROLLER` with its fixed `"off!"` payload:
/// `[01, 9F, 04, 6F 66 66 21, 0…]`, 64 bytes. The same command and payload OpenPuck captured on
/// the air (`E3 06 01 9F 04 6F 66 66 21`, the relay of this feature report). The controller
/// stays off until its Steam button is pressed.
pub fn encode_turn_off() -> [u8; FEATURE_LEN] {
    let mut p = [0; FEATURE_LEN];
    p[..7].copy_from_slice(&[
        FEATURE_REPORT_ID,
        ID_TURN_OFF_CONTROLLER,
        4,
        b'o',
        b'f',
        b'f',
        b'!',
    ]);
    p
}

/// Output report `0x81`, one haptic pulse train on a trackpad:
/// `[81, side, on_us u16 LE, off_us u16 LE, repeat u16 LE]`, 8 bytes (SDL's `MsgHapticPulse`).
/// hid-steam's own mode-switch feedback is `(PAD_RIGHT, 400, 0, 1)`.
pub fn encode_haptic_pulse(side: u8, on_us: u16, off_us: u16, repeat: u16) -> [u8; 8] {
    assert!(side <= PAD_BOTH, "haptic side {side} doesn't exist");
    // Only within what hid-steam itself sends: up to 500 µs on and off, up to 45 repeats.
    assert!(
        on_us <= 500 && off_us <= 500 && repeat <= 45,
        "pulse {on_us}/{off_us} µs × {repeat} is outside the kernel's own use"
    );
    let mut p = [0; 8];
    p[0] = REPORT_HAPTIC_PULSE;
    p[1] = side;
    p[2..4].copy_from_slice(&on_us.to_le_bytes());
    p[4..6].copy_from_slice(&off_us.to_le_bytes());
    p[6..8].copy_from_slice(&repeat.to_le_bytes());
    p
}

/// Feature report `0x01`, `GET_SETTINGS_VALUES` asking for one setting:
/// `[01, 89, 03, setting, 0, 0, 0…]`, 64 bytes. SDL types the request and the reply as the same
/// `{setting, u16 value}` list as `SET_SETTINGS_VALUES`; the controller fills in the values.
pub fn encode_get_setting(setting: u8) -> [u8; FEATURE_LEN] {
    feature_frame(ID_GET_SETTINGS_VALUES, setting, 0)
}

/// The reply to [`encode_get_setting`], read with a get-feature of report `0x01`:
/// `[01, 89, len, (setting, value u16 LE)…]`. Returns the value of `setting` if the reply
/// echoes `0x89` and contains it.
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
/// over the air; the kernel makes up to 50 attempts, 20 ms apart. Retries EPIPE only, counts the
/// retries, and stops once `taken` says that Steam has the controller (#1095).
fn retry_epipe<T>(
    retries: &mut u32,
    taken: &dyn Fn() -> bool,
    mut f: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    // 50 attempts in all, like the kernel's do/while(--retries) starting at 50.
    for attempt in 1..=50 {
        match f() {
            Err(e) if e.raw_os_error() == Some(libc::EPIPE) && attempt < 50 => {
                *retries += 1;
                std::thread::sleep(Duration::from_millis(20));
                if taken() {
                    return Err(e);
                }
            }
            r => return r,
        }
    }
    unreachable!("the 50th attempt returns")
}

/// One read-only settings query (`0x89`, current values) through an open slot:
/// set-feature, then get-feature until the reply echoes `0x89` and `setting` (at most 5 tries,
/// as the puck relays the query over the air and the reply may take a moment), with the kernel's
/// EPIPE retries. Returns the value if it came, and the last raw reply. Verified live
/// (2026-12-22): the reply echoes `01 89 03 2d <value u16 LE>`.
fn query(
    dev: &dyn SlotIo,
    setting: u8,
    retries: &mut u32,
    taken: &dyn Fn() -> bool,
) -> io::Result<(Option<u16>, Vec<u8>)> {
    let request = encode_get_setting(setting);
    let stage = |what: &'static str| {
        // The kind survives (EPIPE stays BrokenPipe), so callers can still tell a stall apart.
        move |e: io::Error| io::Error::new(e.kind(), format!("{what}: {e}"))
    };
    retry_epipe(retries, taken, || dev.send_feature(&request))
        .map_err(stage("couldn't ask the controller"))?;
    let mut last = Vec::new();
    for _ in 0..5 {
        let mut buf = [0u8; FEATURE_LEN];
        let n = retry_epipe(retries, taken, || {
            buf[0] = FEATURE_REPORT_ID;
            dev.get_feature(&mut buf)
        })
        .map_err(stage("no answer from the controller"))?;
        last = buf[..n].to_vec();
        if let Some(v) = parse_setting_reply(&last, setting) {
            return Ok((Some(v), last));
        }
        std::thread::sleep(Duration::from_millis(20));
        if taken() {
            break;
        }
    }
    Ok((None, last))
}

/// For the harness: the read-back value, or an error carrying the raw reply when it doesn't
/// echo `89 03 2d` (the session stops there).
#[cfg(test)]
fn read_led_or_stop(dev: &dyn SlotIo) -> io::Result<String> {
    let mut retries = 0;
    let (v, raw) = query(dev, SETTING_LED_USER_BRIGHTNESS, &mut retries, &|| false)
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
    if is_placeholder(dir) {
        return None;
    }
    Some(Battery { level, charge })
}

/// Right after hid-steam (re)registers, before the first battery report, its battery shows a
/// placeholder: exactly 100 %, 3000 mV and status "Unknown". That's no reading (#244). The
/// controller is there, though, except just after we turned it off, when hid-steam re-registers
/// it at our close (see [`OFF_SETTLE`]). A real reading replaces it within one report
/// (3.5 s). Matched exactly, so a real full battery always counts.
fn is_placeholder(dir: &Path) -> bool {
    let get = |f: &str| fs::read_to_string(dir.join(f)).map(|s| s.trim().to_string());
    get("capacity").is_ok_and(|v| v == "100")
        && get("voltage_now").is_ok_and(|v| v == "3000000")
        && get("status").is_ok_and(|v| v == "Unknown")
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

/// A process named `steam` (the client or its launcher) runs. Another account's counts too: its
/// open files can't be seen, so it may hold the controller.
fn steam_process(proc: &Path, me: u32) -> bool {
    other_pids(proc, me)
        .any(|p| fs::read_to_string(p.join("comm")).is_ok_and(|c| c.trim() == "steam"))
}

/// Another process holds one of `nodes` open: only then may we open it too, because our open and
/// close would otherwise make hid-steam drop and re-register the controller, which sends it
/// default mappings and settings.
fn held_by_other(proc: &Path, nodes: &[PathBuf], me: u32) -> bool {
    other_pids(proc, me).any(|p| {
        fs::read_dir(p.join("fd")).is_ok_and(|fds| {
            fds.flatten()
                .filter_map(|fd| fs::read_link(fd.path()).ok())
                .any(|target| nodes.contains(&target))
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

/// An opened slot node: the hidraw node, or a stand-in in tests.
trait SlotIo: Send {
    fn send_feature(&self, report: &[u8]) -> io::Result<()>;
    fn get_feature(&self, buf: &mut [u8]) -> io::Result<usize>;
    /// One input report within `timeout`; `Ok(0)` if none came.
    fn read_timeout(&self, buf: &mut [u8], timeout: Duration) -> io::Result<usize>;
    /// One output report (haptics).
    fn write_output(&self, report: &[u8]) -> io::Result<()>;
}

impl SlotIo for Hidraw {
    fn send_feature(&self, report: &[u8]) -> io::Result<()> {
        Hidraw::send_feature(self, report)
    }
    fn get_feature(&self, buf: &mut [u8]) -> io::Result<usize> {
        Hidraw::get_feature(self, buf)
    }
    fn read_timeout(&self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        Hidraw::read_timeout(self, buf, timeout)
    }
    fn write_output(&self, report: &[u8]) -> io::Result<()> {
        Hidraw::write(self, report)
    }
}

/// A slot opened read-only (to listen while Steam holds it): it can't write.
impl SlotIo for fs::File {
    fn send_feature(&self, _: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "read-only slot",
        ))
    }
    fn get_feature(&self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "read-only slot",
        ))
    }
    fn read_timeout(&self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        hidraw::read_timeout(self, buf, timeout)
    }
    fn write_output(&self, _: &[u8]) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "read-only slot",
        ))
    }
}

type Opener = Box<dyn Fn(usize) -> io::Result<Box<dyn SlotIo>> + Send>;

/// What the watcher's thread and the driver share (#294). The thread owns it and the driver has
/// only a `Weak`: once the watching ends, for whatever reason, the driver reads as without it.
struct Push {
    state: Mutex<Pushed>,
    /// A datagram from the first end wakes the thread, to look at `Pushed::ear` again.
    ring: (UnixDatagram, UnixDatagram),
}

#[derive(Default)]
struct Pushed {
    /// The thread's own handle on the slot we hold; `None` while we hold none. Only the driver
    /// opens it, and only while its own handle is open.
    ear: Option<Arc<fs::File>>,
    /// What the ear last heard, and when it last heard the controller.
    connected: bool,
    battery: Option<Battery>,
    heard_at: Option<Instant>,
    /// hid-steam dropped the controller since we last opened a slot, and then registered it
    /// again.
    gone: bool,
    back: bool,
    /// When the thread wakes the worker by itself, once: a read is due then, because a Turn off
    /// has settled or hid-steam should have registered the controller again.
    wake_at: Option<Instant>,
}

impl Push {
    fn new() -> io::Result<Self> {
        let ring = UnixDatagram::pair()?;
        ring.0.set_nonblocking(true)?;
        ring.1.set_nonblocking(true)?;
        Ok(Self {
            state: Mutex::default(),
            ring,
        })
    }

    fn state(&self) -> MutexGuard<'_, Pushed> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives the thread its handle on a connected controller's slot, or takes it away. The
    /// thread's `poll` keeps the node open until the ring wakes it, a moment later.
    fn listen(&self, ear: Option<fs::File>) {
        {
            let mut s = self.state();
            if ear.is_some() {
                s.wake_at = None; // the grace's: `hear` takes a set one for a Turn off
            }
            s.ear = ear.map(Arc::new);
            (s.connected, s.battery, s.heard_at) = (true, None, Some(Instant::now()));
        }
        self.ring();
    }

    /// Wakes the worker once, at `at`.
    fn wake_at(&self, at: Instant) {
        self.state().wake_at = Some(at);
        self.ring();
    }

    fn ring(&self) {
        let _ = self.ring.0.send(&[0]); // a full queue wakes the thread too
    }

    /// Takes in an input report; true if it changes what the page shows. Like hid-steam, it
    /// takes input or a battery report without a `0x79` as connected too, but not while a Turn
    /// off settles: those may be its last ones.
    fn hear(&self, report: &[u8]) -> bool {
        let battery = parse_battery(report);
        let wireless = parse_wireless(report);
        let connected = match (wireless, report.first()) {
            (Some(connected), _) => connected,
            (None, Some(id)) if REPORTS_INPUT.contains(id) || battery.is_some() => true,
            _ => return false,
        };
        let mut s = self.state();
        if wireless.is_none() && s.wake_at.is_some() {
            return false;
        }
        let before = (s.connected, s.battery);
        s.battery = battery.or(s.battery.filter(|_| connected && s.connected));
        s.connected = connected;
        s.heard_at = Some(Instant::now());
        let changed = (s.connected, s.battery) != before;
        if changed && crate::worker::timing() {
            let start = &report[..report.len().min(2)];
            eprintln!("rgbgui: event timing: the held controller sent {start:02x?}");
        }
        changed
    }

    /// What the ear last heard, or `None` without one. A disconnect it missed, over a suspend
    /// for example, shows as silence.
    // shortcut: silence itself wakes nobody, so a held controller that goes without a 0x79 01
    // shows as off at the timed refresh; give `wait`'s poll a timeout if one ever does.
    fn heard(&self) -> Option<(bool, Option<Battery>)> {
        let mut s = self.state();
        s.ear.as_ref()?;
        if s.heard_at.is_none_or(|t| t.elapsed() > SILENCE) {
            (s.connected, s.battery) = (false, None);
        }
        Some((s.connected, s.battery))
    }

    /// Takes in a kernel event; true if it changes what the page shows. What the kernel (7.3)
    /// sends for hid-steam's battery:
    /// - Registered: no `add` (the battery can't be read yet, which drops the event), but a
    ///   `change` with the placeholder about 10 ms later.
    /// - Each battery report, every few seconds: a `change`. Only one with another level or
    ///   status than `last` counts.
    /// - Unregistered: a `change` without values, which says nothing yet, then a `remove`.
    ///
    /// Never log an event: it holds the controller's serial number.
    fn saw(&self, event: &[u8], last: &mut Option<(String, String)>) -> bool {
        let field = |key| uevent::field(event, key).unwrap_or_default();
        if field("SUBSYSTEM") != "power_supply" || !field("DEVPATH").contains("28DE:1304") {
            return false;
        }
        let (level, status) = (field("POWER_SUPPLY_CAPACITY"), field("POWER_SUPPLY_STATUS"));
        match field("ACTION") {
            "remove" => {
                self.state().gone = true;
                *last = None;
                true
            }
            "add" | "change" if !level.is_empty() => {
                let mut s = self.state();
                // Not without the `remove`: a report from before our open may still be queued.
                s.back |= std::mem::take(&mut s.gone);
                let battery = Some((level.to_string(), status.to_string()));
                std::mem::replace(last, battery.clone()) != battery
            }
            _ => false,
        }
    }

    /// Blocks until the controller comes, goes or reports another battery state, or until
    /// `Pushed::wake_at`.
    fn wait(&self, events: &fs::File, last: &mut Option<(String, String)>) -> io::Result<()> {
        let mut buf = [0u8; 8192];
        loop {
            let (ear, wait) = {
                let mut s = self.state();
                let left = s
                    .wake_at
                    .map(|t| t.saturating_duration_since(Instant::now()));
                if left == Some(Duration::ZERO) {
                    s.wake_at = None;
                    return Ok(());
                }
                // rounded up, so it doesn't spin through the last millisecond; -1: no limit
                (s.ear.clone(), left.map_or(-1, |t| t.as_millis() as i32 + 1))
            };
            let pollfd = |fd: RawFd| libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let mut fds = [
                pollfd(events.as_raw_fd()),
                pollfd(self.ring.1.as_raw_fd()),
                pollfd(ear.as_ref().map_or(-1, |e| e.as_raw_fd())), // -1: skipped
            ];
            // SAFETY: three valid pollfds, whose descriptors stay open during the call.
            if unsafe { libc::poll(fds.as_mut_ptr(), 3, wait) } < 0 {
                match io::Error::last_os_error() {
                    e if e.kind() == io::ErrorKind::Interrupted => continue,
                    e => return Err(e),
                }
            }
            if fds[1].revents != 0 {
                let _ = self.ring.1.recv(&mut buf);
                continue; // with the ear and the time there are now
            }
            if let Some(mut ear) = ear.as_deref().filter(|_| fds[2].revents != 0) {
                match ear.read(&mut buf) {
                    Ok(n) if n > 0 && self.hear(&buf[..n]) => return Ok(()),
                    Ok(n) if n > 0 => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    // The node went away: the driver's read finds that out and lets go.
                    _ => {
                        self.state().ear = None;
                        return Ok(());
                    }
                }
            }
            if fds[0].revents != 0 {
                let mut events = events;
                match events.read(&mut buf) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(n) if self.saw(&buf[..n], last) => return Ok(()),
                    Ok(_) => {}
                    // Events were lost, maybe one of ours: look.
                    Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => return Ok(()),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

/// Where the driver looks and how it opens slots: the real system, or fixtures in tests.
struct Env {
    proc: PathBuf,
    sys: PathBuf,
    me: u32,
    /// Opens slot `i` read-write (to hold it or write the LED).
    open_rw: Opener,
    /// Opens slot `i` read-only (to listen while Steam holds it).
    open_ro: Opener,
    /// Opens slot `i` read-only for the watcher, while we hold it.
    open_ear: Box<dyn Fn(usize) -> io::Result<fs::File> + Send>,
    /// Opens the kernel's event socket.
    open_events: Box<dyn Fn() -> io::Result<fs::File> + Send>,
    /// Called with a running count before every Steam check; a no-op except in tests, which
    /// use it to make Steam appear at one exact check.
    on_check: Box<dyn Fn(usize) + Send>,
    checks: std::cell::Cell<usize>,
}

/// What the last poll found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Status {
    steam: bool,
    connected: Option<bool>,
    battery: Option<Battery>,
    /// hid-steam's `lizard_mode` parameter. When on, hid-steam normally resets the
    /// controller's settings (LED included) when it takes the controller back (not in its
    /// gamepad mode).
    lizard: Option<bool>,
}

/// What the user can run themselves to turn hid-steam's mouse mode off. Only commands, so that
/// all of it can be pasted; not even comments, which zsh doesn't take at its prompt (#1019).
pub const LIZARD_OFF_COMMANDS: &str = "echo N | sudo tee /sys/module/hid_steam/parameters/lizard_mode\n\
     echo 'options hid_steam lizard_mode=N' | sudo tee /etc/modprobe.d/hid-steam.conf";
/// And the way back.
const LIZARD_ON_COMMANDS: &str = "echo Y | sudo tee /sys/module/hid_steam/parameters/lizard_mode\n\
     sudo rm -f /etc/modprobe.d/hid-steam.conf";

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

/// How long after we release a slot the battery hid-steam re-registers may still be missing or
/// a placeholder; the previous connection state stands meanwhile.
const REREGISTER_GRACE: Duration = Duration::from_secs(5);

/// How long after a Turn off the controller counts as off, whatever shows up. hid-steam
/// re-registers it at our close, and its real disconnect came 0.47 s after that (measured
/// 2026-12-24); in between it looks connected.
const OFF_SETTLE: Duration = Duration::from_secs(2);

/// A held controller that sent nothing for this long is off: while it's on, a battery report
/// comes about every 3.5 s.
const SILENCE: Duration = Duration::from_secs(8);

/// While Steam isn't running, hid-steam owns the controller. Writing the LED or a setting means
/// opening a slot node; when it's closed hid-steam takes the controller back, and with
/// `lizard_mode` on that normally resets the LED to 50 and the settings to their defaults (not in
/// hid-steam's gamepad mode). So the user chooses: hold the node (the LED and settings keep their
/// values, while hid-steam's gamepad is off outside Steam; the desktop mouse mode keeps working),
/// or set `lizard_mode=N` themselves (they stick, the gamepad works, the mouse mode goes).
pub struct SteamController {
    /// The slot nodes (interfaces 2–5).
    slots: Vec<PathBuf>,
    /// The same nodes as found at startup, to find them again after a replug.
    nodes: Vec<HidrawNode>,
    status: Status,
    /// The LED level as last set or read back; `None` when unknown.
    led: Option<u16>,
    /// The [`SETTINGS`] values as last read back (or written); absent when unknown.
    values: std::collections::BTreeMap<u8, u16>,
    /// The slot we hold open at the user's request, and which slot it is.
    held: Option<(Box<dyn SlotIo>, usize)>,
    /// When we last let go of a slot (hid-steam then re-registers in the background).
    released_at: Option<Instant>,
    /// When we last turned the controller off.
    turned_off_at: Option<Instant>,
    /// What the watcher heard, while it runs.
    push: Weak<Push>,
    /// EPIPE retries the last LED write needed (logged by the live harness).
    epipe_retries: u32,
    env: Env,
}

pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    let nodes: Vec<HidrawNode> = hidraw::find(VENDOR_ID, PUCK_PRODUCT_ID)
        .into_iter()
        .filter(|n| n.interface.is_some_and(|i| SLOT_INTERFACES.contains(&i)))
        .collect();
    if nodes.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![Box::new(SteamController::new(nodes))])
}

/// Reads reports with `read` (`Ok(0)` = nothing within the timeout) for up to `window`:
/// returns whether the controller is connected (any traffic, or `0x79`) and a battery report
/// if one came. A first wait of 100 ms decides whether there's traffic at all; a read error
/// gives `None` (unknown).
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
            if !c {
                // Nothing follows a disconnect. shortcut: a 0x79 01 then 0x79 02 within one
                // window reads off until the next poll; listen on if a quick reconnect matters.
                return (connected, None);
            }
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

impl SteamController {
    fn new(nodes: Vec<HidrawNode>) -> Self {
        let slots = nodes.iter().map(|n| n.dev.clone()).collect();
        let rw = nodes.clone();
        let files = nodes.clone();
        let open_file = move |i: usize| hidraw::open_with(&files[i], |p| fs::File::open(p));
        let open_ear = open_file.clone();
        Self {
            slots,
            nodes,
            status: Status::default(),
            led: None,
            values: Default::default(),
            held: None,
            released_at: None,
            turned_off_at: None,
            push: Weak::new(),
            epipe_retries: 0,
            env: Env {
                proc: PathBuf::from("/proc"),
                sys: PathBuf::from("/sys"),
                me: std::process::id(),
                open_rw: Box::new(move |i| Ok(Box::new(Hidraw::open(&rw[i])?) as Box<dyn SlotIo>)),
                open_ro: Box::new(move |i| Ok(Box::new(open_file(i)?) as Box<dyn SlotIo>)),
                open_ear: Box::new(open_ear),
                open_events: Box::new(uevent::open),
                on_check: Box::new(|_| {}),
                checks: std::cell::Cell::new(0),
            },
        }
    }

    /// Another process holds slot `i` open.
    fn slot_held(&self, i: usize) -> bool {
        held_by_other(&self.env.proc, &self.slots[i..=i], self.env.me)
    }

    /// Steam (or anything else) has the controller: a `steam` process, or a slot held by
    /// another process.
    fn steam_now(&self) -> bool {
        let n = self.env.checks.get() + 1;
        self.env.checks.set(n);
        (self.env.on_check)(n);
        steam_process(&self.env.proc, self.env.me)
            || held_by_other(&self.env.proc, &self.slots, self.env.me)
    }

    /// The LED and the other settings are no longer known.
    fn forget_levels(&mut self) {
        self.led = None;
        self.values.clear();
    }

    fn release(&mut self) {
        if self.held.take().is_some() {
            self.released_at = Some(Instant::now());
            if let Some(push) = self.push.upgrade() {
                push.listen(None);
            }
        }
    }

    /// Opens slot `i` read-write: hid-steam drops the controller, and registers it again once
    /// we close.
    fn open_slot(&mut self, i: usize) -> io::Result<Box<dyn SlotIo>> {
        if let Some(push) = self.push.upgrade() {
            // before the open, so the events it causes count
            let mut s = push.state();
            (s.gone, s.back) = (false, false);
        }
        (self.env.open_rw)(i)
    }

    /// Opens slot `i` for one write; the caller closes it.
    fn open_once(&mut self, i: usize) -> io::Result<Box<dyn SlotIo>> {
        let dev = self.open_slot(i)?;
        self.released_at = Some(Instant::now());
        Ok(dev)
    }

    /// The slots' paths now: after a replug the old ones can be other devices (#341). An empty
    /// path is a slot that isn't there.
    fn locate_slots(&mut self) {
        for (slot, node) in self.slots.iter_mut().zip(&self.nodes) {
            *slot = hidraw::locate(node).unwrap_or_default();
        }
    }

    /// The cheap checks, run on every poll and again right before every write: Steam, and
    /// hid-steam's `lizard_mode`. Lets go of a held slot when it must.
    fn refresh_guards(&mut self) {
        self.locate_slots();
        let steam = self.steam_now();
        let lizard = lizard_mode(&self.env.sys);
        if steam {
            // Steam owns the controller now: let go at once (it applies its own LED level).
            self.release();
            self.forget_levels();
        } else if lizard == Some(false) && self.held.is_some() {
            // With lizard_mode off, hid-steam's re-register doesn't reset the LED, so the hold
            // isn't needed any more, and the toggle goes away: let go, the LED keeps its value.
            self.release();
        }
        if self.status.lizard == Some(false) && lizard != Some(false) && self.held.is_none() {
            self.forget_levels(); // the next re-register may reset it
        }
        self.status.steam = steam;
        self.status.lizard = lizard;
    }

    fn poll(&mut self) -> io::Result<()> {
        self.refresh_guards();
        if self.slots.iter().all(|s| s.as_os_str().is_empty()) {
            self.release();
            self.released_at = None; // nothing re-registers until it's back
            self.forget_levels();
            (self.status.connected, self.status.battery) = (None, None);
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the puck isn't plugged in",
            ));
        }
        if self.turned_off_at.is_some_and(|t| t.elapsed() < OFF_SETTLE) {
            return Ok(()); // still off, as `set` left it
        }
        let push = self.push.upgrade();
        // Long enough to catch one battery report the first time, shorter afterwards.
        let window = Duration::from_millis(if self.status.battery.is_some() {
            1500
        } else {
            4000
        });
        let previous = self.status;
        let keep = |connected: Option<bool>, battery: Option<Battery>| {
            // A battery report may not arrive in every window: keep the last one.
            battery.or(previous.battery.filter(|_| connected == Some(true)))
        };
        let (connected, battery) = if let Some((dev, _)) = &self.held {
            // We hold the node, so hid-steam dropped its sysfs battery: read our own handle.
            // Its queue keeps the oldest reports once full, so drain those first.
            let mut buf = [0u8; 128];
            let mut dead = false;
            for _ in 0..256 {
                match dev.read_timeout(&mut buf, Duration::ZERO) {
                    Ok(n) if n > 0 => {}
                    Ok(_) => break,
                    Err(_) => {
                        dead = true;
                        break;
                    }
                }
            }
            let (connected, battery) = if dead {
                (None, None)
            } else if let Some((connected, battery)) = push.and_then(|p| p.heard()) {
                (Some(connected), battery) // no need to listen here: the watcher does
            } else {
                watch(|b, t| dev.read_timeout(b, t), window)
            };
            if connected.is_none() {
                // Unplugged or the node went away: let go, nothing is known.
                self.release();
                self.forget_levels();
            } else if connected == Some(true) {
                // Ask only a controller that answers; a failed or unreadable reply makes the
                // level unknown rather than keeping a stale one.
                let mut retries = 0;
                // Steam can start during the listening window and between any two questions
                let seen = std::cell::Cell::new(false);
                let taken = || {
                    seen.set(seen.get() || self.steam_now());
                    seen.get()
                };
                let mut ask = |setting| match taken() {
                    true => None,
                    false => query(dev.as_ref(), setting, &mut retries, &taken).ok()?.0,
                };
                let led = ask(SETTING_LED_USER_BRIGHTNESS);
                let values = SETTINGS
                    .iter()
                    .filter_map(|s| Some((s.setting, ask(s.setting)?)))
                    .collect();
                if seen.get() {
                    self.release();
                    self.forget_levels();
                    self.status.steam = true;
                } else {
                    (self.led, self.values) = (led, values);
                }
            }
            (connected, keep(connected, battery))
        } else if let Some(i) = (0..self.slots.len()).find(|&i| self.slot_held(i)) {
            // Steam holds the slots: listen read-only on the held ones, write nothing.
            let mut found = (Some(false), None);
            for i in (i..self.slots.len()).filter(|&i| self.slot_held(i)) {
                let dev = (self.env.open_ro)(i)?;
                if !self.slot_held(i) {
                    continue; // Steam let go meanwhile: close at once
                }
                match watch(|b, t| dev.read_timeout(b, t), window) {
                    (Some(false), _) | (None, _) => continue,
                    f => {
                        found = f;
                        break;
                    }
                }
            }
            (found.0, keep(found.0, found.1))
        } else {
            // Nobody holds the nodes, so hid-steam owns the controller: read its sysfs battery
            // and open nothing. Right after our own release it may still be re-registering,
            // until the watcher sees it back: a battery missing after that is a real disconnect.
            // hid-steam shows its placeholder battery after every re-register (ours, Steam's
            // close, a puck plug-in, the controller coming on) until a real report comes: the
            // controller is connected, its battery not known yet.
            if push.as_ref().is_some_and(|p| p.state().back) {
                self.released_at = None;
            }
            let psy = find_power_supply(&self.env.sys);
            let placeholder = psy.as_deref().is_some_and(is_placeholder);
            let settling = self
                .released_at
                .is_some_and(|t| t.elapsed() < REREGISTER_GRACE);
            let connected = if psy.is_none() && settling {
                if let (Some(push), Some(at)) = (&push, self.released_at) {
                    push.wake_at(at + REREGISTER_GRACE); // no event follows if it went off
                }
                previous.connected
            } else {
                Some(psy.is_some())
            };
            let battery = psy.as_deref().and_then(read_power_supply);
            (
                connected,
                if settling || placeholder {
                    keep(connected, battery)
                } else {
                    battery
                },
            )
        };
        if connected != Some(true) {
            self.forget_levels();
        }
        self.status.connected = connected;
        self.status.battery = battery;
        Ok(())
    }

    /// Why nothing can be sent to the controller right now, if so.
    fn blocked(&self) -> Option<&'static str> {
        if self.status.steam {
            Some("Steam or another program is using the controller")
        } else if self.status.connected != Some(true) {
            Some("the controller isn't connected")
        } else {
            None
        }
    }

    /// Why the LED can't be dimmed right now, if it can't.
    fn led_blocked(&self) -> Option<&'static str> {
        self.blocked().or_else(|| {
            (self.held.is_none() && self.status.lizard != Some(false)).then_some(
                "turn on \"Hold the controller\" first, or the LED and settings are reset at once",
            )
        })
    }

    /// Why holding the controller isn't possible right now, if it isn't.
    fn hold_blocked(&self) -> Option<&'static str> {
        if self.held.is_some() && !self.status.steam {
            None // always possible to let go
        } else if let Some(why) = self.blocked() {
            Some(why)
        } else if self.status.lizard == Some(false) {
            Some("not needed: mouse mode is off, so the LED and settings stay")
        } else {
            None
        }
    }

    fn build_controls(&self) -> Vec<Control> {
        let s = self.status;
        let steam = if s.steam {
            "Running, or another program has the controller open (this app only reads)"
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
        let mut out = vec![
            Control::new("steam", "Steam client", Kind::Readout(steam.into())),
            Control::new("connection", "Controller", Kind::Readout(connection.into()))
                .help("Linux before 7.3 shows it as not connected unless Steam runs."),
            Control::new("battery", "Battery", Kind::Readout(battery)),
            Control::new("buzz", "Test buzz (right pad)", Kind::Action)
                .group("Actions")
                .unavailable(self.blocked()),
            Control::new("turn_off", "Turn off", Kind::Action)
                .group("Actions")
                .confirm("The controller switches off; press its Steam button to turn it back on")
                .unavailable(self.blocked()),
        ];
        // With lizard_mode off nothing resets the settings, so there is nothing to hold for.
        let kept = s.lizard == Some(false) && self.held.is_none();
        const LEVELS: &str = "LED and settings";
        if !kept {
            out.push(
                Control::new(
                    "hold",
                    "Hold the controller",
                    Kind::Toggle(Some(self.held.is_some())),
                )
                .group(LEVELS)
                .help(
                    "Lets you change the settings below. The mouse doesn't need it: outside \
                     Steam, the right trackpad moves the pointer either way. While held, the \
                     controller isn't a gamepad outside Steam. Turning this off normally resets \
                     the LED to 50\u{a0}% and the settings below to their defaults. Your values \
                     are also lost when the \
                     controller powers off, when you quit RGB GUI, and at the next refresh \
                     after Steam starts.",
                )
                .unavailable(self.hold_blocked()),
            );
        }
        let blocked = self.led_blocked();
        out.push(
            Control::new(
                "led_brightness",
                "LED brightness",
                Kind::Slider {
                    // Read back while held; otherwise as last set, or unknown.
                    value: self.led.map_or(f32::NAN, f32::from),
                    min: 0.0,
                    max: MAX_LED_BRIGHTNESS as f32,
                    step: 1.0,
                    unit: "%".into(),
                },
            )
            .group(LEVELS)
            .help("The light in the controller's Steam button.")
            .unavailable(blocked),
        );
        for spec in &SETTINGS {
            let known = self.values.get(&spec.setting).copied();
            let kind = if spec.toggle {
                Kind::Toggle(known.map(|v| v != 0))
            } else {
                Kind::Slider {
                    value: known.map_or(f32::NAN, |v| f32::from(v) / f32::from(spec.scale)),
                    min: spec.min as f32,
                    max: spec.max as f32,
                    step: spec.step as f32,
                    unit: spec.unit.into(),
                }
            };
            out.push(
                Control::new(spec.id, spec.label, kind)
                    .group(LEVELS)
                    .help(spec.help)
                    .unavailable(blocked),
            );
        }
        const ADVANCED: &str = "Advanced: mouse mode";
        if kept {
            out.push(Control::new(
                "led_note",
                "Mouse mode",
                Kind::Readout("Off".into()),
            )
            .group(ADVANCED)
            .help(
                "The LED and settings stay until the controller powers off, with no need to hold \
                 it. \"—\" means not known, as after a start of RGB GUI or once the controller was \
                 off: set a value to see it. Outside Steam the controller works as a gamepad, but not as a mouse.",
            ));
            out.push(
                Control::new(
                    "lizard_on",
                    "Turn on mouse mode",
                    Kind::Readout(LIZARD_ON_COMMANDS.into()),
                )
                .group(ADVANCED)
                .help(
                    "The first command turns it on now, the second for every boot. They need \
                     root, so run them yourself in a terminal; this app never asks for root.",
                ),
            );
        } else {
            // This app never asks for root: it shows the commands for the user to run.
            out.push(
                Control::new(
                    "lizard_how",
                    "Turn off mouse mode",
                    Kind::Readout(LIZARD_OFF_COMMANDS.into()),
                )
                .group(ADVANCED)
                .help(
                    "These commands stop the controller being a mouse: outside Steam it then works \
                     as a gamepad only. The LED and settings also stay until the controller powers \
                     off, without \"Hold the controller\". The first command does it now, the \
                     second for every boot; this page then shows how to turn the mouse on again. \
                     They change lizard_mode of hid-steam, the kernel's driver, and need root, so \
                     run them yourself in a terminal; this app never asks for root.",
                ),
            );
        }
        out
    }

    /// The slot that carries the connected controller: the held one, or the one sharing a USB
    /// interface with hid-steam's battery.
    fn connected_slot(&self) -> Option<usize> {
        if let Some((_, i)) = &self.held {
            return Some(*i);
        }
        let psy = find_power_supply(&self.env.sys)?;
        slot_for_power_supply(&self.env.sys, &psy, &self.slots)
    }

    /// The slot to open for a write. Right after our own open and close, hid-steam may still be
    /// re-registering the controller (its battery isn't back yet): say so, instead of telling
    /// the user to turn on a controller that is on.
    fn slot_to_open(&self) -> io::Result<usize> {
        self.connected_slot().ok_or_else(|| {
            let settling = self
                .released_at
                .is_some_and(|t| t.elapsed() < REREGISTER_GRACE);
            if settling {
                refusal(
                    io::ErrorKind::Other,
                    "the controller is reconnecting after the last change; try again in a moment",
                )
            } else {
                refusal(
                    io::ErrorKind::NotFound,
                    "the controller isn't connected: turn it on, then try again",
                )
            }
        })
    }

    /// One send that keeps nothing (the buzz, turning off): only while Steam is absent and the
    /// controller connected, through the held slot, or else by open, send, close.
    fn send_once(
        &mut self,
        what: &str,
        mut send: impl FnMut(&dyn SlotIo, &dyn Fn() -> bool) -> io::Result<()>,
    ) -> io::Result<()> {
        if let Some(why) = self.blocked() {
            return Err(refusal(
                io::ErrorKind::Other,
                format!("{what} unavailable: {why}"),
            ));
        }
        let sent = if self.held.is_some() {
            self.ensure_steam_absent()?;
            let (dev, _) = self.held.as_ref().unwrap();
            send(dev.as_ref(), &|| self.steam_now())
        } else {
            let i = self.slot_to_open()?;
            let dev = self.open_once(i)?;
            self.ensure_steam_absent()?;
            send(dev.as_ref(), &|| self.steam_now())
        };
        sent.map_err(|e| self.unless_steam(e))
    }

    /// Why a send failed: `e`, or Steam came meanwhile. Not a refusal: a send that failed can
    /// have arrived.
    fn unless_steam(&mut self, e: io::Error) -> io::Error {
        match self.ensure_steam_absent() {
            Ok(()) => e,
            Err(_) => io::Error::other(
                "Steam or another program took the controller, so the change may not have arrived",
            ),
        }
    }

    /// Fails if Steam took the controller since the last check; run right before a write.
    fn ensure_steam_absent(&mut self) -> io::Result<()> {
        self.locate_slots(); // the path just opened, not the one from before
        if self.steam_now() {
            self.release();
            self.forget_levels();
            self.status.steam = true;
            return Err(refusal(
                io::ErrorKind::Other,
                "Steam or another program took the controller, so nothing was sent",
            ));
        }
        Ok(())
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

    /// Never shown, not even off: the LED only keeps a level while the app holds the
    /// controller, which costs the gamepad, or with lizard_mode off (#76).
    fn scene(&self, _: &crate::model::Scene) -> crate::model::ScenePlan {
        crate::model::ScenePlan::unsupported("its light has only a brightness, no colour")
    }

    fn controls(&mut self) -> io::Result<Vec<Control>> {
        self.poll()?;
        Ok(self.build_controls())
    }

    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        apply(&mut self.build_controls(), control, value)?;
        // The cheap checks again (no listening): Steam may have started since the last poll.
        self.refresh_guards();
        match (control, value) {
            ("hold", Value::Bool(false)) => {
                // Closing hands the controller back to hid-steam, which normally resets the LED
                // to its default (50). Not always (hid-steam's gamepad mode skips the reset), and
                // it can't be read back without opening the node again: unknown.
                self.release();
                if self.status.lizard != Some(false) {
                    self.forget_levels();
                }
                Ok(())
            }
            ("hold", Value::Bool(true)) => {
                if let Some(why) = self.hold_blocked() {
                    return Err(refusal(
                        io::ErrorKind::Other,
                        format!("can't hold the controller: {why}"),
                    ));
                }
                if self.held.is_none() {
                    let i = self.slot_to_open()?;
                    let dev = self.open_slot(i)?;
                    self.held = Some((dev, i));
                    // Opening raced with Steam starting? Then let go at once.
                    self.ensure_steam_absent()?;
                    if let Some(push) = self.push.upgrade() {
                        match (self.env.open_ear)(i) {
                            Ok(ear) => push.listen(Some(ear)),
                            // each refresh listens for itself, as without a watcher
                            Err(e) => {
                                eprintln!("Steam Controller: not listening while held: {e}")
                            }
                        }
                    }
                }
                Ok(())
            }
            ("led_brightness", Value::Number(v)) => {
                if let Some(why) = self.led_blocked() {
                    return Err(refusal(
                        io::ErrorKind::Other,
                        format!("LED brightness unavailable: {why}"),
                    ));
                }
                let percent = (v.round() as u16).min(MAX_LED_BRIGHTNESS);
                let frame = encode_led_brightness(percent);
                let mut retries = 0;
                if self.held.is_some() {
                    self.ensure_steam_absent()?;
                    let (dev, _) = self.held.as_ref().unwrap();
                    let taken = || self.steam_now();
                    if let Err(e) = retry_epipe(&mut retries, &taken, || dev.send_feature(&frame)) {
                        let e = self.unless_steam(e);
                        self.release();
                        self.forget_levels();
                        return Err(e);
                    }
                } else {
                    // lizard_mode is off: open, send, close, and the value sticks.
                    let i = self.slot_to_open()?;
                    let dev = self.open_once(i)?;
                    self.ensure_steam_absent()?;
                    let taken = || self.steam_now();
                    retry_epipe(&mut retries, &taken, || dev.send_feature(&frame))
                        .map_err(|e| self.unless_steam(e))?;
                }
                self.epipe_retries = retries;
                self.led = Some(percent);
                Ok(())
            }
            (id, v) if SETTINGS.iter().any(|spec| spec.id == id) => {
                let spec = SETTINGS.iter().find(|spec| spec.id == id).unwrap();
                if let Some(why) = self.led_blocked() {
                    return Err(refusal(
                        io::ErrorKind::Other,
                        format!("{} unavailable: {why}", spec.label),
                    ));
                }
                let value = spec
                    .value_of(v)
                    .ok_or_else(|| refusal(io::ErrorKind::InvalidInput, "wrong value"))?;
                let frame = feature_frame(ID_SET_SETTINGS_VALUES, spec.setting, value);
                let mut retries = 0;
                // Write, then read back through the same handle: the controller's answer is
                // what's shown, even if it differs (a clamp isn't an error).
                let mut write_and_read = |dev: &dyn SlotIo, taken: &dyn Fn() -> bool| {
                    retry_epipe(&mut retries, taken, || dev.send_feature(&frame))?;
                    Ok(query(dev, spec.setting, &mut retries, taken)
                        .ok()
                        .and_then(|(v, _)| v))
                };
                let read = if self.held.is_some() {
                    self.ensure_steam_absent()?;
                    let (dev, _) = self.held.as_ref().unwrap();
                    match write_and_read(dev.as_ref(), &|| self.steam_now()) {
                        Ok(read) => read,
                        Err(e) => {
                            let e = self.unless_steam(e);
                            self.release();
                            self.forget_levels();
                            return Err(e);
                        }
                    }
                } else {
                    // lizard_mode is off: open, write, read back, close; the value sticks.
                    let i = self.slot_to_open()?;
                    let dev = self.open_once(i)?;
                    self.ensure_steam_absent()?;
                    write_and_read(dev.as_ref(), &|| self.steam_now())
                        .map_err(|e| self.unless_steam(e))?
                };
                if read.is_none() {
                    let _ = self.ensure_steam_absent(); // the reason, maybe: then let go now
                }
                self.epipe_retries = retries;
                match read {
                    Some(v) => self.values.insert(spec.setting, v),
                    None => self.values.remove(&spec.setting),
                };
                Ok(())
            }
            ("buzz", Value::Trigger) => {
                // hid-steam's own mode-switch feedback, the byte-checked pulse.
                let frame = encode_haptic_pulse(PAD_RIGHT, 400, 0, 1);
                self.send_once("test buzz", |dev, _| dev.write_output(&frame))
            }
            ("turn_off", Value::Trigger) => {
                let frame = encode_turn_off();
                let mut retries = 0;
                self.send_once("turn off", |dev, taken| {
                    retry_epipe(&mut retries, taken, || dev.send_feature(&frame))
                })?;
                // Off now: nothing it held is known, and it's gone until its Steam button. Say so
                // at once, so both actions are disabled, and let hid-steam settle.
                let now = Instant::now();
                self.turned_off_at = Some(now);
                if let Some(push) = self.push.upgrade() {
                    push.wake_at(now + OFF_SETTLE); // for what came meanwhile
                    // a held controller's last report is too recent to count as silence
                    let mut s = push.state();
                    (s.connected, s.battery) = (false, None);
                }
                self.forget_levels();
                self.status.connected = Some(false);
                self.status.battery = None;
                Ok(())
            }
            _ => unreachable!("apply accepted {value:?} for {control}"),
        }
    }

    /// Returns when the controller comes, goes or reports another battery state (#294).
    // shortcut: nothing tells us about a controller that Steam holds (hid-steam has no battery
    // then, and we open nothing), so its page follows at the timed refresh; listen on Steam's
    // slots too if that turns out to matter.
    fn watcher(&mut self) -> Option<Watcher> {
        let opened = (self.env.open_events)().and_then(|e| Ok((e, Arc::new(Push::new()?))));
        // without a watcher the timed refresh still reads the controller
        let (events, push) = opened
            .map_err(|e| eprintln!("Steam Controller: not watching for events: {e}"))
            .ok()?;
        self.push = Arc::downgrade(&push);
        let mut last = None;
        Some(Box::new(move || push.wait(&events, &mut last)))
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
            })
        );
        fs::write(d.join("status"), "Full\n").unwrap();
        fs::remove_file(d.join("voltage_now")).unwrap();
        assert_eq!(read_power_supply(&d).unwrap().charge, Charge::Full);
        // hid-steam's placeholder right after it registers is no reading.
        fs::write(d.join("capacity"), "100\n").unwrap();
        fs::write(d.join("status"), "Unknown\n").unwrap();
        fs::write(d.join("voltage_now"), "3000000\n").unwrap();
        assert_eq!(read_power_supply(&d), None);
        fs::write(d.join("voltage_now"), "4130000\n").unwrap();
        assert!(
            read_power_supply(&d).is_some(),
            "a real 100 % reading still counts"
        );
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
        assert!(!held_by_other(&proc, std::slice::from_ref(&node), 99));
        assert!(!steam_process(&proc, 99));
        // Steam's launcher alone: a "steam" process, but nobody holds the node, so we must not
        // open it.
        add(12, "steam", false);
        assert!(steam_process(&proc, 99));
        assert!(!held_by_other(&proc, std::slice::from_ref(&node), 99));
        add(11, "rgbgui", true); // ourselves
        assert!(
            !held_by_other(&proc, std::slice::from_ref(&node), 11),
            "our own handle doesn't count"
        );
        assert!(
            held_by_other(&proc, std::slice::from_ref(&node), 99),
            "another holder counts"
        );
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
        let r = retry_epipe(&mut n, &|| false, || {
            calls += 1;
            if calls < 3 { Err(epipe()) } else { Ok(7) }
        });
        assert_eq!((r.unwrap(), n), (7, 2));
        let (mut n, mut calls) = (0, 0);
        let r: io::Result<()> = retry_epipe(&mut n, &|| false, || {
            calls += 1;
            Err(io::Error::from_raw_os_error(libc::ENODEV))
        });
        assert!(
            r.is_err() && calls == 1 && n == 0,
            "other errors are not retried"
        );
        let (mut n, mut calls) = (0, 0);
        let r: io::Result<()> = retry_epipe(&mut n, &|| false, || {
            calls += 1;
            Err(epipe())
        });
        assert!(
            r.is_err() && n == 49 && calls == 50,
            "50 attempts in all, like the kernel"
        );
    }

    fn no_open() -> Opener {
        Box::new(|_| Err(io::Error::other("no device in this test")))
    }

    /// A fake slot: records what's sent, keeps the LED value a 0x87 sets and a 0x89 reads,
    /// replies to reads with scripted input reports, and can fail like an unplugged node.
    #[derive(Default)]
    struct FakeState {
        sent: Vec<Vec<u8>>,
        led: u16,
        reads: std::collections::VecDeque<Vec<u8>>,
        dead: bool,
        /// No input reports at all (the controller is off).
        silent: bool,
        /// get-feature fails (the reply read breaks).
        get_fails: bool,
        /// get-feature answers with a reply to another command.
        bad_reply: bool,
        /// Every feature report stalls (EPIPE), and how many came.
        stalls: bool,
        stalled: usize,
        /// How often the read-write opener ran.
        opens: usize,
        /// Other settings the controller holds, and the setting the last query asked for.
        values: std::collections::BTreeMap<u8, u16>,
        asked: u8,
        /// Reports due at a time on a simulated clock: a read gets the next one if it's due
        /// within its timeout, and nothing otherwise. Takes over from `reads` while not empty.
        timed: std::collections::VecDeque<(Duration, Vec<u8>)>,
        clock: Duration,
        /// Output reports (haptics), kept apart from the feature reports in `sent`.
        outputs: Vec<Vec<u8>>,
        /// The firmware clamps this setting to this maximum, if set.
        clamp: Option<(u8, u16)>,
    }

    #[derive(Clone, Default)]
    struct Fake(std::sync::Arc<std::sync::Mutex<FakeState>>);

    impl SlotIo for Fake {
        fn write_output(&self, report: &[u8]) -> io::Result<()> {
            self.0.lock().unwrap().outputs.push(report.to_vec());
            Ok(())
        }
        fn send_feature(&self, report: &[u8]) -> io::Result<()> {
            let mut s = self.0.lock().unwrap();
            if s.dead {
                return Err(io::Error::from_raw_os_error(libc::ENODEV));
            }
            if s.stalls {
                s.stalled += 1;
                return Err(io::Error::from_raw_os_error(libc::EPIPE));
            }
            let value = u16::from_le_bytes([report[4], report[5]]);
            match (report[1], report[3]) {
                (ID_SET_SETTINGS_VALUES, SETTING_LED_USER_BRIGHTNESS) => s.led = value,
                (ID_SET_SETTINGS_VALUES, setting) => {
                    let v = match s.clamp {
                        Some((at, max)) if at == setting => value.min(max),
                        _ => value,
                    };
                    s.values.insert(setting, v);
                }
                (ID_GET_SETTINGS_VALUES, setting) => s.asked = setting,
                _ => {}
            }
            s.sent.push(report.to_vec());
            Ok(())
        }
        fn get_feature(&self, buf: &mut [u8]) -> io::Result<usize> {
            let s = self.0.lock().unwrap();
            if s.get_fails {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
            if s.bad_reply {
                buf[..6].copy_from_slice(&[0x01, 0x87, 0x03, 0x2d, 0x07, 0x00]);
                return Ok(64);
            }
            let value = if s.asked == SETTING_LED_USER_BRIGHTNESS || s.asked == 0 {
                s.led
            } else {
                s.values.get(&s.asked).copied().unwrap_or(0)
            };
            let asked = if s.asked == 0 {
                SETTING_LED_USER_BRIGHTNESS
            } else {
                s.asked
            };
            let [lo, hi] = value.to_le_bytes();
            buf[..6].copy_from_slice(&[0x01, 0x89, 0x03, asked, lo, hi]);
            Ok(64)
        }
        fn read_timeout(&self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
            let mut s = self.0.lock().unwrap();
            if s.dead {
                return Err(io::Error::from_raw_os_error(libc::ENODEV));
            }
            if s.silent {
                return Ok(0);
            }
            if let Some((at, _)) = s.timed.front() {
                let at = *at;
                if at > s.clock + timeout {
                    s.clock += timeout;
                    return Ok(0);
                }
                s.clock = s.clock.max(at);
                let (_, r) = s.timed.pop_front().unwrap();
                buf[..r.len()].copy_from_slice(&r);
                return Ok(r.len());
            }
            // Always some traffic (the controller is on), with the scripted reports first.
            let r = s.reads.pop_front().unwrap_or_else(|| vec![0x42; 54]);
            buf[..r.len()].copy_from_slice(&r);
            Ok(r.len())
        }
    }

    /// /proc and /sys fixtures for one puck slot (`/dev/hidraw8`) whose controller is
    /// connected (hid-steam's battery present), and a driver wired to them and to `fake`.
    struct Rig {
        root: PathBuf,
        fake: Fake,
        d: SteamController,
    }

    impl Rig {
        fn new(name: &str, lizard: &str) -> Self {
            let root = tmp(name);
            let (proc, sys) = (root.join("proc"), root.join("sys"));
            fs::create_dir_all(&proc).unwrap();
            let iface = sys.join("devices/usb1/1-5/1-5:1.2");
            fs::create_dir_all(iface.join("0003:28DE:1304.0033")).unwrap();
            fs::create_dir_all(iface.join("0003:28DE:1304.0034")).unwrap();
            fs::create_dir_all(sys.join("class/hidraw/hidraw8")).unwrap();
            std::os::unix::fs::symlink(
                iface.join("0003:28DE:1304.0034"),
                sys.join("class/hidraw/hidraw8/device"),
            )
            .unwrap();
            fs::create_dir_all(sys.join("module/hid_steam/parameters")).unwrap();
            fs::write(sys.join("module/hid_steam/parameters/lizard_mode"), lizard).unwrap();
            let rig = Rig {
                root: root.clone(),
                fake: Fake::default(),
                d: device(Status::default()),
            };
            rig.battery(true);
            let mut rig = rig;
            let (rw, ro) = (rig.fake.clone(), rig.fake.clone());
            rig.d.slots = vec![PathBuf::from("/dev/hidraw8")];
            rig.d.env = Env {
                proc,
                sys,
                me: 1,
                open_rw: Box::new(move |_| {
                    rw.0.lock().unwrap().opens += 1;
                    Ok(Box::new(rw.clone()) as Box<dyn SlotIo>)
                }),
                open_ro: Box::new(move |_| Ok(Box::new(ro.clone()) as Box<dyn SlotIo>)),
                open_ear: Box::new(|_| Err(io::Error::other("no ear in this test"))),
                open_events: Box::new(|| Err(io::Error::other("no events in this test"))),
                on_check: Box::new(|_| {}),
                checks: std::cell::Cell::new(0),
            };
            rig
        }

        /// hid-steam's battery: present while it owns the connected controller.
        fn battery(&self, on: bool) {
            let psy = self.root.join("sys/class/power_supply/steam-ABC");
            let _ = fs::remove_dir_all(&psy);
            if on {
                fs::create_dir_all(&psy).unwrap();
                let dev = self
                    .root
                    .join("sys/devices/usb1/1-5/1-5:1.2/0003:28DE:1304.0033");
                std::os::unix::fs::symlink(dev, psy.join("device")).unwrap();
                fs::write(psy.join("capacity"), "80\n").unwrap();
                fs::write(psy.join("status"), "Discharging\n").unwrap();
            }
        }

        fn lizard(&self, v: &str) {
            fs::write(
                self.root
                    .join("sys/module/hid_steam/parameters/lizard_mode"),
                v,
            )
            .unwrap();
        }

        fn steam(&self) {
            let p = self.root.join("proc/4242");
            fs::create_dir_all(p.join("fd")).unwrap();
            fs::write(p.join("comm"), "steam\n").unwrap();
        }

        fn sent(&self) -> usize {
            self.fake.0.lock().unwrap().sent.len()
        }

        fn led_sent(&self) -> usize {
            self.fake
                .0
                .lock()
                .unwrap()
                .sent
                .iter()
                .filter(|r| r[1] == 0x87)
                .count()
        }

        fn control(&self, id: &str) -> Option<Control> {
            self.d.build_controls().into_iter().find(|c| c.id == id)
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    impl Rig {
        /// Makes Steam appear just before the driver's `n`th Steam check from now.
        fn steam_at_check(&mut self, n: usize) {
            let at = self.d.env.checks.get() + n;
            let proc = self.d.env.proc.clone();
            self.d.env.on_check = Box::new(move |k| {
                if k == at {
                    let p = proc.join("4244");
                    fs::create_dir_all(p.join("fd")).unwrap();
                    fs::write(p.join("comm"), "steam\n").unwrap();
                }
            });
        }

        fn opens(&self) -> usize {
            self.fake.0.lock().unwrap().opens
        }

        fn queries(&self) -> usize {
            self.fake
                .0
                .lock()
                .unwrap()
                .sent
                .iter()
                .filter(|r| r[1] == 0x89)
                .count()
        }
    }

    #[test]
    fn set_checks_for_steam_before_opening_anything() {
        let mut r = Rig::new("rig-preopen", "Y");
        r.d.poll().unwrap(); // Steam absent at this poll
        r.steam_at_check(1); // ...and present by set()'s own check
        assert!(r.d.set("hold", &Value::Bool(true)).is_err());
        assert_eq!(r.opens(), 0, "refused before opening the slot");
    }

    /// #341: whether Steam holds a slot is asked about the path the puck has now.
    #[test]
    fn a_replugged_pucks_slots_are_checked_under_their_new_numbers() {
        let mut rig = Rig::new("replugged", "N");
        let t = hidraw::tests::Tree::new("puck");
        t.plug(3, "11");
        rig.d.nodes = vec![t.found()];
        t.unplug(3);
        t.plug(5, "11");
        let fd = rig.root.join("proc/42/fd");
        fs::create_dir_all(&fd).unwrap();
        std::os::unix::fs::symlink(t.found().dev, fd.join("7")).unwrap();
        assert!(rig.d.ensure_steam_absent().is_err(), "held under hidraw5");
        t.unplug(5);
        t.plug(3, "12"); // another device under the first number
        rig.d.refresh_guards();
        assert_eq!(rig.d.slots, [PathBuf::new()], "none");
    }

    #[test]
    fn an_unplugged_puck_is_disconnected_until_its_back() {
        let mut r = Rig::new("unplugged", "Y");
        let t = hidraw::tests::Tree::new("puck-out");
        t.plug(3, "11");
        r.d.nodes = vec![t.found()];
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(true));
        r.d.held = Some((Box::new(r.fake.clone()), 0));
        t.unplug(3);
        r.battery(false);
        // the worker shows NotFound as Disconnected
        for _ in 0..2 {
            let e = r.d.controls().unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::NotFound);
        }
        assert!(r.d.held.is_none(), "let go");
        t.plug(5, "11");
        r.d.controls().unwrap();
        assert_eq!(r.d.status.connected, Some(false), "the controller is off");
        r.battery(true);
        r.d.controls().unwrap();
        assert_eq!(r.d.status.connected, Some(true));
    }

    #[test]
    fn a_held_send_re_checks_steam_right_before_writing() {
        let mut r = Rig::new("rig-presend", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.steam_at_check(2); // after set()'s refresh, at the check right before the send
        assert!(r.d.set("led_brightness", &Value::Number(10.0)).is_err());
        assert_eq!(r.led_sent(), 0, "no frame went out");
        assert!(r.d.held.is_none());
    }

    /// #1095: a stalled send is repeated for up to a second, and Steam can start in it.
    #[test]
    fn a_stalled_send_is_not_repeated_once_steam_is_there() {
        for (name, lizard) in [("rig-stall-held", "Y"), ("rig-stall-open", "N")] {
            for (id, value) in [
                ("led_brightness", Value::Number(10.0)),
                ("haptics", Value::Bool(false)),
                ("turn_off", Value::Trigger),
            ] {
                let mut r = Rig::new(name, lizard);
                r.d.poll().unwrap();
                if lizard == "Y" {
                    r.d.set("hold", &Value::Bool(true)).unwrap();
                }
                r.fake.0.lock().unwrap().stalls = true;
                r.steam_at_check(4); // set()'s refresh, before the send, two repeats
                let e = r.d.set(id, &value).unwrap_err();
                assert!(e.to_string().starts_with("Steam or another"), "{id}: {e}");
                assert!(!crate::model::is_refusal(&e), "{id}: it may have arrived");
                assert_eq!(r.fake.0.lock().unwrap().stalled, 2, "{id}");
                assert!(r.d.held.is_none() && r.d.status.steam, "{id}: let go");
            }
        }
    }

    /// #1095: a held refresh asks three questions.
    #[test]
    fn a_held_refresh_asks_nothing_more_once_steam_is_there() {
        let mut r = Rig::new("rig-questions", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.steam_at_check(3); // the refresh's, the first question's, the second's
        r.d.poll().unwrap();
        assert_eq!(r.queries(), 1);
        assert!(r.d.held.is_none() && r.d.status.steam && r.d.led.is_none());
    }

    #[test]
    fn an_open_send_close_re_checks_steam_after_opening() {
        let mut r = Rig::new("rig-postopen", "N");
        r.d.poll().unwrap();
        r.steam_at_check(2); // after set()'s refresh, at the check after opening
        assert!(r.d.set("led_brightness", &Value::Number(10.0)).is_err());
        assert_eq!(
            (r.opens(), r.led_sent()),
            (1, 0),
            "opened, then refused before the frame"
        );
    }

    #[test]
    fn hold_is_refused_when_not_connected_or_not_needed() {
        let mut r = Rig::new("rig-holdblock", "Y");
        r.battery(false);
        r.d.poll().unwrap();
        let e = r.d.set("hold", &Value::Bool(true)).unwrap_err();
        assert!(e.to_string().contains("isn't connected"), "{e}");
        assert_eq!(r.opens(), 0);
        // lizard_mode turned N since the last poll: set()'s fresh read says no hold is needed.
        let mut r = Rig::new("rig-holdlizard", "Y");
        r.d.poll().unwrap();
        r.lizard("N");
        assert!(r.d.set("hold", &Value::Bool(true)).is_err());
        assert_eq!(r.opens(), 0, "no needless unregister and re-register");
    }

    #[test]
    fn held_but_silent_greys_the_led_out_and_asks_nothing() {
        let mut r = Rig::new("rig-silent", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.d.set("led_brightness", &Value::Number(20.0)).unwrap();
        r.d.poll().unwrap();
        assert_eq!(r.d.led, Some(20), "known before the controller goes off");
        r.fake.0.lock().unwrap().silent = true; // the controller went off
        let before = r.queries();
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(false));
        assert_eq!(
            r.queries(),
            before,
            "no 0x89 to a controller that doesn't answer"
        );
        assert!(!r.control("led_brightness").unwrap().enabled);
        assert!(
            r.control("hold").unwrap().enabled,
            "letting go is still possible"
        );
        assert_eq!(r.d.led, None);
    }

    #[test]
    fn the_held_led_is_read_back_and_unknown_when_the_read_fails() {
        let mut r = Rig::new("rig-readback", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.d.set("led_brightness", &Value::Number(20.0)).unwrap();
        r.fake.0.lock().unwrap().led = 33; // changed behind our back
        r.d.poll().unwrap();
        assert_eq!(r.d.led, Some(33), "shown as the controller reports it");
        r.fake.0.lock().unwrap().get_fails = true;
        r.d.poll().unwrap();
        assert_eq!(r.d.led, None, "a failed read-back isn't a stale value");
    }

    #[test]
    fn the_battery_stands_during_the_grace_and_the_led_clears_when_disconnected() {
        let mut r = Rig::new("rig-grace2", "N");
        r.d.poll().unwrap();
        let battery = r.d.status.battery;
        assert!(battery.is_some());
        r.d.set("led_brightness", &Value::Number(40.0)).unwrap(); // open, send, close
        r.battery(false); // hid-steam re-registering after our close
        r.d.poll().unwrap();
        assert_eq!(r.d.status.battery, battery, "kept during the grace");
        assert_eq!(r.d.led, Some(40));
        r.d.released_at = Some(Instant::now() - REREGISTER_GRACE);
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(false));
        assert_eq!(r.d.led, None, "not connected: unknown");
    }

    #[test]
    fn query_frames_are_pinned() {
        let frame = |b: &[u8]| {
            let mut f = [0u8; 64];
            f[..b.len()].copy_from_slice(b);
            f
        };
        assert_eq!(encode_get_setting(0x32), frame(&[0x01, 0x89, 0x03, 0x32]));
        assert_eq!(encode_get_setting(0x00), frame(&[0x01, 0x89, 0x03, 0x00]));
        assert_eq!(
            feature_frame(0x87, 0x32, 1800),
            frame(&[0x01, 0x87, 0x03, 0x32, 0x08, 0x07]),
            "the byte-checked sleep-timeout write"
        );
        assert_eq!(
            feature_frame(0x87, 0x4f, 1),
            frame(&[0x01, 0x87, 0x03, 0x4f, 0x01, 0x00])
        );
        let mut reply = frame(&[0x01, 0x89, 0x03, 0x32, 0x84, 0x03]);
        assert_eq!(parse_setting_reply(&reply, 0x32), Some(900));
        reply[1] = 0x87;
        assert_eq!(
            parse_setting_reply(&reply, 0x32),
            None,
            "a reply to another command"
        );
        reply[1] = 0x89;
        reply[3] = 0x33;
        assert_eq!(parse_setting_reply(&reply, 0x32), None, "another setting");
    }

    #[test]
    fn turn_off_frame_is_pinned_and_only_built_by_its_own_encoder() {
        let mut want = [0u8; 64];
        want[..7].copy_from_slice(&[0x01, 0x9f, 0x04, 0x6f, 0x66, 0x66, 0x21]);
        assert_eq!(encode_turn_off(), want, "01 9F 04 'off!', the rest zero");
        assert!(
            std::panic::catch_unwind(|| feature_frame(0x9f, 0, 0)).is_err(),
            "0x9F stays off the general allowlist"
        );
    }

    impl Rig {
        fn turn_offs(&self) -> usize {
            let s = self.fake.0.lock().unwrap();
            s.sent.iter().filter(|r| r[1] == 0x9f).count()
        }
    }

    #[test]
    fn turn_off_sends_the_pinned_frame_through_the_held_slot_and_forgets_levels() {
        let mut r = Rig::new("rig-off-held", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.d.set("led_brightness", &Value::Number(20.0)).unwrap();
        r.d.set("haptics", &Value::Bool(false)).unwrap();
        assert!(!r.d.values.is_empty(), "a known setting first");
        assert!(r.control("turn_off").unwrap().enabled);
        r.d.set("turn_off", &Value::Trigger).unwrap();
        let sent = r.fake.0.lock().unwrap().sent.clone();
        assert_eq!(sent.last().unwrap(), &encode_turn_off().to_vec());
        assert_eq!(
            (r.turn_offs(), r.opens()),
            (1, 1),
            "one frame, no extra open"
        );
        assert_eq!(r.d.led, None, "off: the LED level isn't known any more");
        assert!(r.d.values.is_empty(), "nor the settings");
    }

    #[test]
    fn turn_off_without_the_hold_opens_sends_closes_and_shows_it_off_at_once() {
        let mut r = Rig::new("rig-off-open", "Y");
        r.d.poll().unwrap();
        r.d.set("turn_off", &Value::Trigger).unwrap();
        assert_eq!((r.opens(), r.turn_offs()), (1, 1));
        assert!(r.d.held.is_none());
        // Off at once, not "Connected" through the re-register grace (#197 review).
        assert_eq!(
            (r.d.status.connected, r.d.status.battery),
            (Some(false), None)
        );
        for id in ["turn_off", "buzz"] {
            assert!(!r.control(id).unwrap().enabled, "{id}");
        }
        r.battery(false); // hid-steam lets go of the gone controller
        r.settled();
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(false));
        let e = r.d.set("turn_off", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("isn't connected"), "{e}");
        assert_eq!(r.turn_offs(), 1, "no second frame");
    }

    impl Rig {
        /// As if the last Turn off was long enough ago.
        fn settled(&mut self) {
            self.d.turned_off_at = Some(Instant::now() - OFF_SETTLE);
        }

        /// Rewrites hid-steam's battery files (it's registered).
        fn battery_files(&self, capacity: &str, voltage: &str, status: &str) {
            let psy = self.root.join("sys/class/power_supply/steam-ABC");
            fs::write(psy.join("capacity"), format!("{capacity}\n")).unwrap();
            fs::write(psy.join("voltage_now"), format!("{voltage}\n")).unwrap();
            fs::write(psy.join("status"), format!("{status}\n")).unwrap();
        }
    }

    #[test]
    fn a_placeholder_battery_after_turn_off_keeps_it_disconnected() {
        // #244: hid-steam re-registers after our close, before the controller's disconnect
        // arrives, and shows its placeholder battery.
        let mut r = Rig::new("rig-off-placeholder", "Y");
        r.d.poll().unwrap();
        r.d.set("turn_off", &Value::Trigger).unwrap();
        r.battery_files("100", "3000000", "Unknown");
        r.d.poll().unwrap();
        assert_eq!(
            (r.d.status.connected, r.d.status.battery),
            (Some(false), None)
        );
        assert!(!r.control("buzz").unwrap().enabled);
        // Even a real report doesn't count until hid-steam has settled (#294).
        r.battery_files("100", "4180000", "Full");
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(false));
        r.settled();
        r.d.poll().unwrap();
        assert_eq!(
            r.d.status.connected,
            Some(true),
            "a real full battery counts"
        );
        assert_eq!(
            r.d.status.battery,
            Some(Battery {
                level: 100,
                charge: Charge::Full
            })
        );
    }

    #[test]
    fn only_the_exact_placeholder_is_ignored() {
        let r = Rig::new("rig-placeholder-exact", "Y");
        let psy = r.root.join("sys/class/power_supply/steam-ABC");
        for (cap, volt, status, placeholder) in [
            ("100", "3000000", "Unknown", true),
            ("100", "3000000", "Full", false),
            ("100", "4150000", "Unknown", false),
            ("99", "3000000", "Unknown", false),
        ] {
            r.battery_files(cap, volt, status);
            assert_eq!(is_placeholder(&psy), placeholder, "{cap} {volt} {status}");
            assert_eq!(
                read_power_supply(&psy).is_none(),
                placeholder,
                "{cap} {volt} {status}"
            );
        }
    }

    #[test]
    fn a_placeholder_at_the_first_poll_reads_connected() {
        // hid-steam shows one only for a controller it believes is connected.
        let mut r = Rig::new("rig-placeholder-first", "Y");
        r.battery_files("100", "3000000", "Unknown");
        r.d.poll().unwrap();
        assert_eq!(
            (r.d.status.connected, r.d.status.battery),
            (Some(true), None)
        );
    }

    #[test]
    fn a_placeholder_after_another_re_register_keeps_a_connected_controller() {
        // Steam closing the nodes or a puck plug-in also re-registers from the placeholder.
        let mut r = Rig::new("rig-placeholder-on", "Y");
        r.d.poll().unwrap();
        let before = (r.d.status.connected, r.d.status.battery);
        assert_eq!(before.0, Some(true));
        r.battery_files("100", "3000000", "Unknown");
        r.d.poll().unwrap();
        assert_eq!((r.d.status.connected, r.d.status.battery), before);
        assert!(r.control("buzz").unwrap().enabled);
    }

    /// A kernel event for hid-steam's battery, laid out like the real ones.
    fn event(action: &str, capacity: &str, status: &str) -> Vec<u8> {
        let path = "/devices/usb1/1-5/1-5:1.2/0003:28DE:1304.0033/power_supply/steam-ABC";
        format!(
            "{action}@{path}\0ACTION={action}\0DEVPATH={path}\0SUBSYSTEM=power_supply\0\
             POWER_SUPPLY_NAME=steam-ABC\0POWER_SUPPLY_STATUS={status}\0\
             POWER_SUPPLY_CAPACITY={capacity}\0"
        )
        .into_bytes()
    }

    /// The far ends of a rig's watcher: its kernel events, its handle on the held slot, and
    /// what each of its waits returned.
    struct Watching {
        events: UnixDatagram,
        slot: UnixDatagram,
        wakes: std::sync::mpsc::Receiver<io::Result<()>>,
    }

    impl Watching {
        fn new(r: &mut Rig) -> Self {
            let once = |socket: UnixDatagram| {
                let file = Mutex::new(Some(fs::File::from(std::os::fd::OwnedFd::from(socket))));
                move || {
                    file.lock()
                        .unwrap()
                        .take()
                        .ok_or(io::ErrorKind::Other.into())
                }
            };
            let (events, near_events) = UnixDatagram::pair().unwrap();
            let (slot, near_slot) = UnixDatagram::pair().unwrap();
            r.d.env.open_events = Box::new(once(near_events));
            let ear = once(near_slot);
            r.d.env.open_ear = Box::new(move |_| ear());
            let mut watch = r.d.watcher().expect("a watcher");
            let (tx, wakes) = std::sync::mpsc::channel();
            std::thread::spawn(move || while tx.send(watch()).is_ok() {});
            Self {
                events,
                slot,
                wakes,
            }
        }

        fn woke(&self) {
            let wake = self.wakes.recv_timeout(Duration::from_secs(5));
            wake.expect("a wake").expect("still watching");
        }

        fn quiet(&self) {
            let wake = self.wakes.recv_timeout(Duration::from_millis(100));
            assert!(wake.is_err(), "no wake");
        }

        fn event(&self, action: &str, capacity: &str, status: &str) {
            self.events.send(&event(action, capacity, status)).unwrap();
        }

        /// hid-steam registers the controller, as the kernel tells it: no `add`.
        fn registered(&self) {
            self.event("change", "100", "Unknown");
            self.woke();
        }

        /// hid-steam drops the controller.
        fn unregistered(&self) {
            self.event("change", "", "");
            self.event("remove", "", "");
            self.woke();
        }
    }

    #[test]
    fn only_this_controllers_battery_events_count() {
        let push = Push::new().unwrap();
        let mut last = None;
        let mut saw = |e: &[u8]| push.saw(e, &mut last);
        assert!(saw(&event("change", "100", "Unknown")), "registered");
        assert!(!saw(&event("change", "100", "Unknown")), "nothing new");
        assert!(saw(&event("change", "80", "Discharging")), "a real report");
        assert!(!saw(&event("change", "80", "Discharging")), "the same one");
        assert!(saw(&event("change", "80", "Charging")));
        assert!(!saw(&event("change", "", "")), "about to go");
        assert!(saw(&event("remove", "", "")));
        assert!(!saw(&event("bind", "80", "Charging")));
        let other = |from: &str, to: &str| {
            let e = String::from_utf8(event("change", "1", "Full")).unwrap();
            e.replace(from, to).into_bytes()
        };
        assert!(!saw(&other("28DE:1304", "046D:C547")), "another device");
        assert!(!saw(&other("=power_supply", "=hwmon")), "its hwmon child");
        assert!(!saw(b""));
    }

    #[test]
    fn the_steam_button_shows_connected_at_the_event_and_the_battery_at_its_first_report() {
        let mut r = Rig::new("rig-push-on", "Y");
        r.battery(false);
        r.d.poll().unwrap();
        let w = Watching::new(&mut r);
        assert_eq!(r.d.status.connected, Some(false));
        r.registered(&w);
        assert_eq!(
            (r.d.status.connected, r.d.status.battery),
            (Some(true), None),
            "connected, and the placeholder is no battery level"
        );
        r.battery_files("80", "3900000", "Discharging");
        w.event("change", "80", "Discharging");
        w.woke();
        r.d.poll().unwrap();
        assert_eq!(r.d.status.battery.map(|b| b.level), Some(80));
        r.unregistered(&w);
        assert_eq!(r.d.status.connected, Some(false));
        assert_eq!(r.opens(), 0, "no node was opened");
    }

    impl Rig {
        /// hid-steam registers the controller, and the worker reads at the watcher's wake.
        fn registered(&mut self, w: &Watching) {
            self.battery(true);
            self.battery_files("100", "3000000", "Unknown");
            w.registered();
            self.d.poll().unwrap();
        }

        /// hid-steam drops the controller, and the worker reads at the watcher's wake.
        fn unregistered(&mut self, w: &Watching) {
            self.battery(false);
            w.unregistered();
            self.d.poll().unwrap();
        }
    }

    #[test]
    fn after_turn_off_the_page_never_shows_connected_while_hid_steam_settles() {
        let mut r = Rig::new("rig-push-off", "Y");
        r.d.poll().unwrap();
        let w = Watching::new(&mut r);
        r.d.set("turn_off", &Value::Trigger).unwrap();
        let push = r.d.push.upgrade().unwrap();
        let end = r.d.turned_off_at.unwrap() + OFF_SETTLE;
        assert_eq!(push.state().wake_at, Some(end));
        // the settling lasts until this test ends it, however slow the machine is
        let later = Instant::now() + Duration::from_secs(3600);
        r.d.turned_off_at = Some(later);
        push.wake_at(later);
        // As logged on 2026-12-24: our open and close, then the real disconnect; here with a
        // battery report in between as well.
        r.unregistered(&w);
        assert_eq!(r.d.status.connected, Some(false));
        r.registered(&w);
        assert_eq!(
            r.d.status.connected,
            Some(false),
            "our close, not the controller"
        );
        r.battery_files("80", "3900000", "Discharging");
        w.event("change", "80", "Discharging");
        w.woke();
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(false), "its last report");
        r.unregistered(&w);
        assert_eq!(r.d.status.connected, Some(false));
        // the Steam button at once: shown when the settling ends, with no further event
        r.registered(&w);
        assert_eq!(r.d.status.connected, Some(false));
        r.settled();
        push.wake_at(Instant::now());
        w.woke();
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(true));
        w.quiet(); // woken once
    }

    #[test]
    fn a_held_controller_stays_off_after_turn_off_until_it_reports_again() {
        let mut r = Rig::new("rig-push-held-off", "Y");
        r.d.poll().unwrap();
        let w = Watching::new(&mut r);
        r.d.set("hold", &Value::Bool(true)).unwrap();
        w.slot.send(&battery_input(55)).unwrap();
        w.woke();
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(true));
        r.d.set("turn_off", &Value::Trigger).unwrap();
        // Its last reports arrive after the command, and no 0x79 01 does.
        w.slot.send(&[0x42; 54]).unwrap();
        w.slot.send(&battery_input(55)).unwrap();
        w.quiet();
        r.settled();
        r.d.push.upgrade().unwrap().wake_at(Instant::now());
        w.woke();
        r.d.poll().unwrap();
        assert_eq!(
            (r.d.status.connected, r.d.status.battery),
            (Some(false), None)
        );
        w.slot.send(&[0x42; 54]).unwrap();
        w.woke();
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(true));
    }

    #[test]
    fn a_timed_wake_comes_by_itself_and_once() {
        let mut r = Rig::new("rig-push-timed", "Y");
        let w = Watching::new(&mut r);
        let at = Instant::now() + Duration::from_millis(50);
        r.d.push.upgrade().unwrap().wake_at(at);
        w.woke();
        assert!(Instant::now() >= at);
        w.quiet();
    }

    #[test]
    fn a_second_write_waits_for_its_own_re_register() {
        let mut r = Rig::new("rig-push-twice", "Y");
        r.d.poll().unwrap();
        let w = Watching::new(&mut r);
        for _ in 0..2 {
            r.d.set("buzz", &Value::Trigger).unwrap();
            r.unregistered(&w);
            assert_eq!(r.d.status.connected, Some(true), "only re-registering");
            r.registered(&w);
        }
    }

    #[test]
    fn a_disconnect_soon_after_our_own_write_shows_at_once() {
        let mut r = Rig::new("rig-push-buzz", "Y");
        r.d.poll().unwrap();
        let w = Watching::new(&mut r);
        r.d.set("buzz", &Value::Trigger).unwrap();
        // a battery report from before the buzz, still queued: it doesn't end the grace
        w.event("change", "80", "Discharging");
        w.woke();
        r.unregistered(&w);
        assert_eq!(r.d.status.connected, Some(true), "only re-registering");
        r.registered(&w);
        assert_eq!(r.d.status.connected, Some(true));
        r.unregistered(&w);
        assert_eq!(r.d.status.connected, Some(false), "really gone");
    }

    /// The controller goes off while hid-steam hasn't registered it again: no event follows.
    #[test]
    fn a_disconnect_before_hid_steam_re_registers_shows_when_the_grace_ends() {
        for let_go in [false, true] {
            let mut r = Rig::new(&format!("rig-push-never-back-{let_go}"), "Y");
            r.d.poll().unwrap();
            let w = Watching::new(&mut r);
            if let_go {
                r.d.set("hold", &Value::Bool(true)).unwrap();
                r.unregistered(&w);
                r.d.set("hold", &Value::Bool(false)).unwrap();
                r.d.poll().unwrap();
            } else {
                r.d.set("buzz", &Value::Trigger).unwrap();
                r.unregistered(&w);
            }
            assert_eq!(r.d.status.connected, Some(true), "only re-registering");
            let push = r.d.push.upgrade().unwrap();
            let end = r.d.released_at.unwrap() + REREGISTER_GRACE;
            assert_eq!(push.state().wake_at, Some(end), "let go: {let_go}");
            r.d.released_at = Some(Instant::now() - REREGISTER_GRACE); // the grace is over
            push.wake_at(Instant::now());
            w.woke();
            r.d.poll().unwrap();
            assert_eq!(r.d.status.connected, Some(false));
            w.quiet(); // woken once
        }
    }

    #[test]
    fn a_hold_during_the_grace_hears_the_controller_at_once() {
        let mut r = Rig::new("rig-push-grace-hold", "Y");
        r.d.poll().unwrap();
        let w = Watching::new(&mut r);
        r.d.set("buzz", &Value::Trigger).unwrap();
        r.unregistered(&w); // arms the wake at the grace's end
        r.registered(&w);
        r.d.set("hold", &Value::Bool(true)).unwrap();
        w.slot.send(&battery_input(55)).unwrap();
        w.woke();
        r.d.poll().unwrap();
        assert_eq!(r.d.status.battery.map(|b| b.level), Some(55));
    }

    #[test]
    fn a_disconnect_soon_after_letting_go_shows_at_once() {
        let mut r = Rig::new("rig-push-let-go", "Y");
        r.d.poll().unwrap();
        let w = Watching::new(&mut r);
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.unregistered(&w); // at the hold, not when it ends
        assert_eq!(r.d.status.connected, Some(true), "held");
        r.d.set("hold", &Value::Bool(false)).unwrap();
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(true), "only re-registering");
        r.registered(&w);
        assert_eq!(r.d.status.connected, Some(true));
        r.unregistered(&w);
        assert_eq!(r.d.status.connected, Some(false), "really gone");
    }

    #[test]
    fn while_held_the_controllers_own_reports_wake_and_the_read_doesnt_wait() {
        let mut r = Rig::new("rig-push-held", "Y");
        r.d.poll().unwrap();
        let w = Watching::new(&mut r);
        let state = |r: &mut Rig| {
            r.d.poll().unwrap();
            (r.d.status.connected, r.d.status.battery.map(|b| b.level))
        };
        w.slot.send(&[0x79, 1]).unwrap();
        w.quiet(); // not held: the watcher has no handle
        w.slot.set_nonblocking(true).unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        w.woke(); // the report from before, queued in this stand-in
        assert_eq!(state(&mut r), (Some(false), None));
        w.slot.send(&[0x79, 1]).unwrap();
        w.slot.send(&[0x44, 0]).unwrap();
        w.quiet(); // nothing new
        w.slot.send(&[0x79, 2]).unwrap();
        w.woke();
        // no traffic on the driver's own handle: it must not listen there
        r.fake.0.lock().unwrap().silent = true;
        assert_eq!(state(&mut r), (Some(true), None));
        w.slot.send(&battery_input(55)).unwrap();
        w.woke();
        assert_eq!(state(&mut r), (Some(true), Some(55)));
        w.slot.send(&battery_input(55)).unwrap();
        w.slot.send(&[0x42; 54]).unwrap();
        w.quiet();
        // a missed disconnect: silence, then input without a 0x79 02
        r.d.push.upgrade().unwrap().state().heard_at = Some(Instant::now() - SILENCE);
        assert_eq!(state(&mut r), (Some(false), None));
        w.slot.send(&[0x42; 54]).unwrap();
        w.woke();
        assert_eq!(state(&mut r), (Some(true), None));
        assert_eq!(r.fake.0.lock().unwrap().clock, Duration::ZERO, "no waiting");

        r.d.set("hold", &Value::Bool(false)).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while w.slot.send(&[0x42]).is_ok() {
            assert!(Instant::now() < until, "the watcher kept the node open");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn without_events_the_driver_reads_as_before() {
        // the socket doesn't open: no watcher
        let mut r = Rig::new("rig-push-none", "Y");
        assert!(r.d.watcher().is_none());
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(true));
        // it breaks later: the worker logs the error and drops the watcher, also while held
        let broken = || fs::OpenOptions::new().write(true).open("/dev/null");
        r.d.env.open_events = Box::new(broken);
        let (_slot, near) = UnixDatagram::pair().unwrap();
        let near = fs::File::from(std::os::fd::OwnedFd::from(near));
        r.d.env.open_ear = Box::new(move |_| near.try_clone());
        let mut watch = r.d.watcher().expect("a watcher");
        r.d.set("hold", &Value::Bool(true)).unwrap();
        assert!(watch().is_err());
        drop(watch);
        r.fake.0.lock().unwrap().silent = true;
        r.d.poll().unwrap();
        assert_eq!(
            r.d.status.connected,
            Some(false),
            "it listens for itself again"
        );
    }

    /// A battery report, `level` %, as the controller sends it.
    fn battery_input(level: u8) -> Vec<u8> {
        let mut r = vec![0x43, 1, level, 0, 0];
        r.resize(15, 0);
        r
    }

    #[test]
    fn a_battery_report_2_s_into_the_poll_after_a_power_on_still_counts() {
        let mut r = Rig::new("rig-off-power-on", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.d.set("turn_off", &Value::Trigger).unwrap();
        r.fake.0.lock().unwrap().silent = true; // off
        r.settled();
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(false));
        {
            let mut s = r.fake.0.lock().unwrap();
            s.silent = false; // the Steam button: traffic, the first battery report 2 s in
            s.timed = [
                (Duration::from_millis(1), vec![0x42; 54]),
                (Duration::from_secs(2), battery_input(55)),
            ]
            .into();
        }
        r.d.poll().unwrap();
        assert_eq!(
            (r.d.status.connected, r.d.status.battery.map(|b| b.level)),
            (Some(true), Some(55))
        );
    }

    #[test]
    fn a_held_poll_stops_listening_at_a_disconnect() {
        let mut r = Rig::new("rig-off-disconnect", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.d.set("turn_off", &Value::Trigger).unwrap();
        r.settled();
        r.fake.0.lock().unwrap().timed = [
            (Duration::from_millis(1), vec![0x42; 54]),
            (Duration::from_millis(10), vec![0x79, 1]),
            (Duration::from_secs(2), battery_input(55)),
        ]
        .into();
        r.d.poll().unwrap();
        assert_eq!(
            (r.d.status.connected, r.d.status.battery),
            (Some(false), None)
        );
        let s = r.fake.0.lock().unwrap();
        assert_eq!(
            (s.clock, s.timed.len()),
            (Duration::from_millis(10), 1),
            "returned at the 0x79 01, not after the window"
        );
    }

    #[test]
    fn turn_off_asks_before_it_acts() {
        let mut r = Rig::new("rig-off-confirm", "Y");
        r.d.poll().unwrap();
        assert_eq!(
            r.control("turn_off").unwrap().confirm.as_deref(),
            Some("The controller switches off; press its Steam button to turn it back on")
        );
    }

    #[test]
    fn a_held_turn_off_re_checks_steam_right_before_sending() {
        let mut r = Rig::new("rig-off-presend", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.steam_at_check(2);
        assert!(r.d.set("turn_off", &Value::Trigger).is_err());
        assert_eq!(r.turn_offs(), 0);
        assert!(r.d.held.is_none());
    }

    #[test]
    fn an_unheld_turn_off_re_checks_steam_after_opening() {
        let mut r = Rig::new("rig-off-postopen", "Y");
        r.d.poll().unwrap();
        r.steam_at_check(2);
        assert!(r.d.set("turn_off", &Value::Trigger).is_err());
        assert_eq!(
            (r.opens(), r.turn_offs()),
            (1, 0),
            "opened, then refused before the frame"
        );
    }

    #[test]
    fn turn_off_is_refused_while_steam_runs_or_the_controller_is_off() {
        let mut r = Rig::new("rig-off-steam", "Y");
        r.steam();
        r.d.poll().unwrap();
        assert!(!r.control("turn_off").unwrap().enabled);
        assert!(r.d.set("turn_off", &Value::Trigger).is_err());
        assert_eq!(
            (r.opens(), r.turn_offs()),
            (0, 0),
            "nothing opened while Steam runs"
        );

        let mut r = Rig::new("rig-off-silent", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.fake.0.lock().unwrap().silent = true;
        r.d.poll().unwrap();
        assert!(!r.control("turn_off").unwrap().enabled);
        let e = r.d.set("turn_off", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("isn't connected"), "{e}");
        assert_eq!(r.turn_offs(), 0);
    }

    #[test]
    fn haptic_pulse_frame_is_pinned() {
        // hid-steam's own mode-switch feedback: right pad (wire 0), 400 µs on, 0 off, once.
        assert_eq!(
            encode_haptic_pulse(PAD_RIGHT, 400, 0, 1),
            [0x81, 0x00, 0x90, 0x01, 0x00, 0x00, 0x01, 0x00]
        );
        assert_eq!(
            encode_haptic_pulse(PAD_BOTH, 1, 2, 3),
            [0x81, 2, 1, 0, 2, 0, 3, 0]
        );
        assert!(
            std::panic::catch_unwind(|| encode_haptic_pulse(3, 400, 0, 1)).is_err(),
            "no side 3"
        );
        for (on, off, rep) in [(501, 0, 1), (400, 501, 1), (400, 0, 46)] {
            assert!(
                std::panic::catch_unwind(|| encode_haptic_pulse(PAD_RIGHT, on, off, rep)).is_err(),
                "{on}/{off}×{rep} is beyond the kernel's own use"
            );
        }
    }

    #[test]
    fn feature_frame_builds_only_the_settings_set_and_get() {
        // Everything else is refused, including the one-bit neighbours 0x81, 0x85, 0x86, 0x88,
        // 0xA7, 0xA9 and #77's never-send 0xB0–0xB9 and 0xBF–0xC3 (0x9F has its own encoder).
        assert_eq!(FEATURE_COMMANDS, [0x87, 0x89]);
        for cmd in 0..=u8::MAX {
            let built = std::panic::catch_unwind(|| feature_frame(cmd, 0, 0)).is_ok();
            assert_eq!(built, FEATURE_COMMANDS.contains(&cmd), "{cmd:#04x}");
        }
    }

    #[test]
    fn an_unparsable_read_back_while_held_makes_the_led_unknown() {
        let mut r = Rig::new("rig-badreply", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.d.set("led_brightness", &Value::Number(20.0)).unwrap();
        r.d.poll().unwrap();
        assert_eq!(r.d.led, Some(20));
        r.fake.0.lock().unwrap().bad_reply = true;
        r.d.poll().unwrap();
        assert_eq!(r.d.led, None, "not a stale 20");
    }

    const PULSE: [u8; 8] = [0x81, 0x00, 0x90, 0x01, 0x00, 0x00, 0x01, 0x00];

    impl Rig {
        fn outputs(&self) -> Vec<Vec<u8>> {
            self.fake.0.lock().unwrap().outputs.clone()
        }
    }

    #[test]
    fn test_buzz_sends_the_pinned_pulse_only_when_allowed() {
        let mut r = Rig::new("rig-buzz", "Y");
        r.d.poll().unwrap();
        assert!(r.control("buzz").unwrap().enabled);
        r.d.set("hold", &Value::Bool(true)).unwrap();
        let features = r.sent();
        r.d.set("buzz", &Value::Trigger).unwrap();
        assert_eq!(r.outputs(), vec![PULSE.to_vec()], "one output report");
        assert_eq!(r.sent(), features, "no feature report for the buzz");
        r.steam();
        r.d.poll().unwrap();
        assert!(!r.control("buzz").unwrap().enabled);
        let e = r.d.set("buzz", &Value::Trigger).unwrap_err();
        assert_eq!(
            e.to_string(),
            "test buzz unavailable: Steam or another program is using the controller"
        );
        assert_eq!(r.outputs().len(), 1, "nothing while Steam runs");
        assert_eq!(
            r.opens(),
            1,
            "only the hold's open: refused before opening anything"
        );
    }

    #[test]
    fn test_buzz_is_refused_while_the_controller_is_off() {
        let mut r = Rig::new("rig-buzz-off", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.fake.0.lock().unwrap().silent = true; // held, but the controller sends nothing
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(false));
        assert!(r.d.held.is_some(), "the hold is kept");
        assert!(!r.control("buzz").unwrap().enabled);
        let e = r.d.set("buzz", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("isn't connected"), "{e}");
        assert!(r.outputs().is_empty());
    }

    #[test]
    fn a_held_buzz_re_checks_steam_right_before_writing() {
        let mut r = Rig::new("rig-buzz-presend", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.steam_at_check(2); // after set()'s refresh, at the check right before the pulse
        assert!(r.d.set("buzz", &Value::Trigger).is_err());
        assert!(r.outputs().is_empty());
        assert!(r.d.held.is_none());
    }

    #[test]
    fn an_unheld_buzz_opens_sends_and_closes_with_either_lizard_mode() {
        for lizard in ["Y", "N"] {
            let mut r = Rig::new(&format!("rig-buzz-open-{lizard}"), lizard);
            r.d.poll().unwrap();
            r.d.set("buzz", &Value::Trigger).unwrap();
            assert_eq!(r.opens(), 1, "{lizard}");
            assert_eq!(r.outputs(), vec![PULSE.to_vec()], "{lizard}");
            assert_eq!(r.sent(), 0, "{lizard}: no feature report");
            assert!(r.d.held.is_none() && r.d.released_at.is_some(), "{lizard}");
        }
    }

    #[test]
    fn an_unheld_buzz_re_checks_steam_after_opening() {
        let mut r = Rig::new("rig-buzz-postopen", "Y");
        r.d.poll().unwrap();
        r.steam_at_check(2); // after set()'s refresh, at the check after opening
        assert!(r.d.set("buzz", &Value::Trigger).is_err());
        assert_eq!(r.opens(), 1);
        assert!(
            r.outputs().is_empty(),
            "opened, then refused before the pulse"
        );
    }

    #[test]
    fn a_second_unheld_buzz_while_hid_steam_re_registers_isnt_a_disconnect() {
        let mut r = Rig::new("rig-buzz-twice", "Y");
        r.d.poll().unwrap();
        r.d.set("buzz", &Value::Trigger).unwrap();
        r.battery(false); // hid-steam is re-registering after our open and close
        r.d.poll().unwrap();
        assert_eq!(
            r.d.status.connected,
            Some(true),
            "the grace keeps it connected"
        );
        let e = r.d.set("buzz", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("reconnecting"), "{e}");
        assert_eq!(r.outputs().len(), 1);
    }

    #[test]
    fn a_buzz_after_the_controller_went_off_says_to_turn_it_on() {
        let mut r = Rig::new("rig-buzz-went-off", "Y");
        r.battery(true);
        r.d.controls().unwrap();
        r.battery(false); // it went off since the last refresh
        let e = r.d.set("buzz", &Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("turn it on"), "{e}");
        assert!(r.outputs().is_empty());
    }

    #[test]
    fn a_held_setting_write_re_checks_steam_right_before_writing() {
        let mut r = Rig::new("rig-set-presend", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.steam_at_check(2);
        assert!(r.d.set("sleep_timeout", &Value::Number(2.0)).is_err());
        assert_eq!(r.led_sent(), 0, "no 0x87 frame went out");
        assert!(r.d.held.is_none());
    }

    #[test]
    fn a_setting_without_the_hold_needs_lizard_off_and_opens_writes_reads_closes() {
        let mut r = Rig::new("rig-set-n", "N");
        r.d.poll().unwrap();
        r.d.set("sleep_timeout", &Value::Number(2.0)).unwrap();
        assert_eq!(r.opens(), 1);
        let sent = r.fake.0.lock().unwrap().sent.clone();
        assert_eq!(
            sent,
            vec![
                feature_frame(0x87, 0x32, 120).to_vec(),
                encode_get_setting(0x32).to_vec()
            ],
            "the write, then its read-back"
        );
        assert_eq!(r.d.values.get(&0x32), Some(&120));
        assert!(r.d.held.is_none() && r.d.released_at.is_some());
    }

    #[test]
    fn a_setting_without_the_hold_re_checks_steam_after_opening() {
        let mut r = Rig::new("rig-set-postopen", "N");
        r.d.poll().unwrap();
        r.steam_at_check(2);
        assert!(r.d.set("sleep_timeout", &Value::Number(2.0)).is_err());
        assert_eq!(
            (r.opens(), r.sent()),
            (1, 0),
            "opened, then refused before the frame"
        );
    }

    #[test]
    fn a_held_poll_re_checks_steam_before_asking_anything() {
        let mut r = Rig::new("rig-poll-steam", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        let before = r.queries();
        r.steam_at_check(2); // after poll()'s refresh, at the check after the listening window
        r.d.poll().unwrap();
        assert_eq!(r.queries(), before, "no 0x89 query went out");
        assert!(r.d.held.is_none());
        assert!(r.d.status.steam);
    }

    #[test]
    fn settings_follow_the_led_rules_and_show_the_read_back() {
        let mut r = Rig::new("rig-settings", "Y");
        r.d.poll().unwrap();
        assert!(r.control("haptic_intensity").is_none(), "not offered");
        for id in ["sleep_timeout", "haptics"] {
            let c = r.control(id).unwrap();
            assert!(
                !c.enabled && c.unavailable.unwrap().contains("Hold the controller"),
                "{id}: needs the hold"
            );
        }
        assert!(r.d.set("sleep_timeout", &Value::Number(30.0)).is_err());
        r.d.set("hold", &Value::Bool(true)).unwrap();
        // held: nothing is off any more
        for id in ["hold", "led_brightness", "sleep_timeout", "haptics"] {
            let c = r.control(id).unwrap();
            assert!(c.enabled && c.unavailable.is_none(), "{id}");
        }
        // 2.1 min rounds to the step, and is sent as 120 s = 0x78.
        r.d.set("sleep_timeout", &Value::Number(2.1)).unwrap();
        let sent = r.fake.0.lock().unwrap().sent.clone();
        assert!(sent.contains(&feature_frame(0x87, 0x32, 120).to_vec()));
        assert_eq!(r.d.values.get(&0x32), Some(&120));
        let shown = r.control("sleep_timeout").unwrap().kind;
        assert!(matches!(shown, Kind::Slider { value: 2.0, ref unit, .. } if unit == "min"));
        r.d.set("haptics", &Value::Bool(false)).unwrap();
        assert_eq!(
            r.control("haptics").unwrap().kind,
            Kind::Toggle(Some(false))
        );
        // The firmware clamps 3600 to 1800: shown as 1800, not an error.
        r.fake.0.lock().unwrap().clamp = Some((0x32, 1800));
        r.d.set("sleep_timeout", &Value::Number(60.0)).unwrap();
        assert_eq!(r.d.values.get(&0x32), Some(&1800));
        // A poll reads them all back through the held slot.
        {
            let mut f = r.fake.0.lock().unwrap();
            f.values.insert(0x32, 600);
            f.values.insert(0x46, 1);
        }
        r.d.poll().unwrap();
        assert_eq!(
            [0x32, 0x46].map(|s| r.d.values.get(&s).copied()),
            [Some(600), Some(1)]
        );
        // Release: hid-steam resets them, so they're unknown.
        r.d.set("hold", &Value::Bool(false)).unwrap();
        assert!(r.d.values.is_empty());
        assert!(
            matches!(r.control("sleep_timeout").unwrap().kind, Kind::Slider { value, .. } if value.is_nan())
        );
    }

    #[test]
    fn setting_values_are_stepped_and_clamped() {
        let timeout = &SETTINGS[0];
        assert_eq!(timeout.value_of(&Value::Number(0.2)), Some(60));
        assert_eq!(timeout.value_of(&Value::Number(9999.0)), Some(3600));
        assert_eq!(
            timeout.value_of(&Value::Number(2.6)),
            Some(180),
            "nearest, like model::snap"
        );
        assert_eq!(timeout.value_of(&Value::Number(2.4)), Some(120));
        assert_eq!(SETTINGS[1].value_of(&Value::Bool(true)), Some(1));
        assert_eq!(
            SETTINGS[1].value_of(&Value::Number(1.0)),
            None,
            "a toggle takes a bool"
        );
        assert_eq!(timeout.value_of(&Value::Bool(true)), None);
    }

    #[test]
    fn hold_then_dim_reads_the_value_back() {
        let mut r = Rig::new("rig-hold", "Y");
        r.d.poll().unwrap();
        assert_eq!(r.d.status.connected, Some(true));
        assert!(
            !r.control("led_brightness").unwrap().enabled,
            "needs the hold with lizard on"
        );
        assert!(r.d.set("led_brightness", &Value::Number(10.0)).is_err());
        assert_eq!(r.sent(), 0, "nothing written without the hold");
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.d.set("led_brightness", &Value::Number(0.0)).unwrap();
        assert_eq!(
            r.fake.0.lock().unwrap().sent[0],
            encode_led_brightness(0).to_vec()
        );
        r.d.poll().unwrap(); // reads the battery and 0x2d through our own handle
        assert_eq!(r.d.led, Some(0));
        assert_eq!(r.d.status.connected, Some(true));
        r.d.set("hold", &Value::Bool(false)).unwrap();
        assert!(r.d.held.is_none());
        assert_eq!(
            r.d.led, None,
            "hid-steam normally resets it, but that can't be read back"
        );
    }

    #[test]
    fn nothing_is_written_or_held_while_steam_runs() {
        let mut r = Rig::new("rig-steam", "Y");
        r.d.poll().unwrap();
        r.steam();
        assert!(r.d.set("hold", &Value::Bool(true)).is_err());
        assert!(r.d.held.is_none());
        let mut r = Rig::new("rig-steam2", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.steam();
        let before = r.led_sent();
        assert!(r.d.set("led_brightness", &Value::Number(5.0)).is_err());
        assert_eq!(r.led_sent(), before, "refused right before the write");
        assert!(r.d.held.is_none() && r.d.led.is_none(), "and let go");
    }

    #[test]
    fn steam_starting_releases_the_hold_on_the_next_poll() {
        let mut r = Rig::new("rig-steam3", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.steam();
        r.d.poll().unwrap();
        assert!(r.d.held.is_none() && r.d.led.is_none());
        assert!(!r.control("hold").unwrap().enabled);
    }

    #[test]
    fn a_hold_racing_steam_is_let_go() {
        let mut r = Rig::new("rig-race", "Y");
        r.d.poll().unwrap();
        // Steam starts while the slot is being opened.
        let proc = r.d.env.proc.clone();
        let fake = r.fake.clone();
        r.d.env.open_rw = Box::new(move |_| {
            let p = proc.join("4243");
            fs::create_dir_all(p.join("fd")).unwrap();
            fs::write(p.join("comm"), "steam\n").unwrap();
            Ok(Box::new(fake.clone()) as Box<dyn SlotIo>)
        });
        assert!(r.d.set("hold", &Value::Bool(true)).is_err());
        assert!(r.d.held.is_none());
    }

    #[test]
    fn lizard_off_while_held_releases_and_keeps_the_led() {
        let mut r = Rig::new("rig-lizard", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.d.set("led_brightness", &Value::Number(20.0)).unwrap();
        r.lizard("N"); // the user ran the shown command
        r.d.poll().unwrap();
        assert!(r.d.held.is_none(), "no stuck hold");
        assert_eq!(
            r.d.led,
            Some(20),
            "re-register with lizard off doesn't reset"
        );
        assert!(r.control("hold").is_none() && r.control("led_note").is_some());
        // And back: lizard on again makes the last value unknown.
        r.lizard("Y");
        r.d.poll().unwrap();
        assert_eq!(r.d.led, None);
    }

    #[test]
    fn a_dead_held_handle_is_dropped() {
        let mut r = Rig::new("rig-dead", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.fake.0.lock().unwrap().dead = true;
        r.battery(false);
        r.d.poll().unwrap();
        assert!(r.d.held.is_none() && r.d.led.is_none());
        assert_ne!(r.d.status.connected, Some(true));
    }

    #[test]
    fn after_our_release_the_connection_stands_while_hid_steam_re_registers() {
        let mut r = Rig::new("rig-grace", "Y");
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(true)).unwrap();
        r.d.poll().unwrap();
        r.d.set("hold", &Value::Bool(false)).unwrap();
        r.battery(false); // hid-steam hasn't re-registered its battery yet
        r.d.poll().unwrap();
        assert_eq!(
            r.d.status.connected,
            Some(true),
            "not \"Not connected\" for a moment"
        );
        r.d.released_at = Some(Instant::now() - REREGISTER_GRACE);
        r.d.poll().unwrap();
        assert_eq!(
            r.d.status.connected,
            Some(false),
            "after the grace it's real"
        );
    }

    #[test]
    fn lizard_off_writes_open_send_close() {
        let mut r = Rig::new("rig-n", "N");
        r.d.poll().unwrap();
        assert!(r.control("led_brightness").unwrap().enabled);
        r.d.set("led_brightness", &Value::Number(30.0)).unwrap();
        assert_eq!(r.led_sent(), 1);
        assert!(r.d.held.is_none());
        assert_eq!(r.d.led, Some(30));
    }

    fn device(status: Status) -> SteamController {
        let nowhere = std::env::temp_dir().join("rgbgui-steam-nowhere");
        SteamController {
            slots: Vec::new(),
            nodes: Vec::new(),
            status,
            led: None,
            values: Default::default(),
            held: None,
            released_at: None,
            turned_off_at: None,
            push: Weak::new(),
            epipe_retries: 0,
            env: Env {
                proc: nowhere.clone(),
                sys: nowhere,
                me: 1,
                open_rw: no_open(),
                open_ro: no_open(),
                open_ear: Box::new(|_| Err(io::Error::other("no ear in this test"))),
                open_events: Box::new(|| Err(io::Error::other("no events in this test"))),
                on_check: Box::new(|_| {}),
                checks: std::cell::Cell::new(0),
            },
        }
    }

    #[test]
    fn controls_show_status_and_grey_out_the_led_with_a_reason() {
        let find = |c: &[Control], id: &str| c.iter().find(|c| c.id == id).cloned();
        let battery = Some(Battery {
            level: 87,
            charge: Charge::Charging,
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
        assert!(
            !led.enabled
                && led
                    .unavailable
                    .unwrap()
                    .contains("Steam or another program")
        );
        assert!(matches!(led.kind, Kind::Slider { value, .. } if value.is_nan()));
        assert!(!find(&c, "hold").unwrap().enabled);
        // Not connected.
        let c = device(st(false, Some(false), Some(true))).build_controls();
        assert!(
            find(&c, "led_brightness")
                .unwrap()
                .unavailable
                .unwrap()
                .contains("isn't connected")
        );
        // lizard_mode on, not held: the LED needs the hold (off by default) or the command.
        let c = device(st(false, Some(true), Some(true))).build_controls();
        let led = find(&c, "led_brightness").unwrap();
        assert!(!led.enabled && led.unavailable.unwrap().contains("Hold the controller"));
        let hold = find(&c, "hold").unwrap();
        assert!(hold.enabled && hold.kind == Kind::Toggle(Some(false)));
        assert!(hold.help.unwrap().contains("isn't a gamepad outside Steam"));
        let how = find(&c, "lizard_how").unwrap();
        assert!(
            matches!(how.kind, Kind::Readout(t) if t.contains("lizard_mode") && t.contains("modprobe.d"))
        );
        // lizard_mode off: the LED works directly, no hold offered.
        let c = device(st(false, Some(true), Some(false))).build_controls();
        assert!(find(&c, "led_brightness").unwrap().enabled);
        assert!(find(&c, "hold").is_none() && find(&c, "led_note").is_some());
        let back = find(&c, "lizard_on").unwrap();
        assert!(
            matches!(back.kind, Kind::Readout(t) if t.contains("echo Y") && t.contains("modprobe.d"))
        );
        // the whole box can be pasted into a terminal (#1019)
        for line in [LIZARD_OFF_COMMANDS, LIZARD_ON_COMMANDS]
            .iter()
            .flat_map(|t| t.lines())
        {
            assert!(
                line.starts_with("echo ") || line.starts_with("sudo "),
                "{line}"
            );
        }
    }

    /// The page's layout in each state (#295): short labels, the hold above what it unlocks,
    /// one reason per group, and the driver's own terms only in the last section.
    #[test]
    fn the_page_is_short_labels_in_order_with_one_reason_per_group() {
        for (steam, connected, lizard) in [
            (true, Some(true), Some(true)),
            (false, Some(false), Some(true)),
            (false, None, None),
            (false, Some(true), Some(true)),
            (false, Some(true), Some(false)),
            (true, Some(true), Some(false)),
        ] {
            let c = device(Status {
                steam,
                connected,
                battery: None,
                lizard,
            })
            .build_controls();
            let state = format!("steam {steam}, connected {connected:?}, lizard {lizard:?}");
            let ids: Vec<&str> = c.iter().map(|c| c.id.as_str()).collect();
            let mut want = vec!["steam", "connection", "battery", "buzz", "turn_off"];
            if lizard != Some(false) {
                want.push("hold");
            }
            want.extend(["led_brightness", "sleep_timeout", "haptics"]);
            want.extend_from_slice(match lizard {
                Some(false) => &["led_note", "lizard_on"],
                _ => &["lizard_how"],
            });
            assert_eq!(ids, want, "{state}");
            for c in &c {
                assert!(c.label.len() <= 24, "{state}: long label {:?}", c.label);
                assert_eq!(c.enabled, c.unavailable.is_none(), "{state}: {}", c.id);
                let text = format!("{:?} {:?} {:?}", c.label, c.help, c.unavailable);
                assert!(
                    c.id == *want.last().unwrap()
                        || !["hid", "lizard", "sudo"].iter().any(|t| text.contains(t)),
                    "{state}: {text}"
                );
            }
            for group in c.chunk_by(|a, b| a.group == b.group) {
                let why: std::collections::BTreeSet<_> = group
                    .iter()
                    .filter_map(|c| c.unavailable.as_ref())
                    .collect();
                assert!(why.len() <= 1, "{state}: {why:?}");
            }
        }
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
        let mut battery = vec![0x43, 1, 55, 0, 0];
        battery.resize(15, 0);
        assert_eq!(
            watch(script(vec![vec![0x79, 1], battery]), Duration::from_secs(1)),
            (Some(false), None),
            "nothing is read after a disconnect"
        );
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

    /// The settings surveyed read-only for #77: mouse sensitivity and acceleration, Steam-button
    /// power-off time, sleep inactivity timeout, haptics enabled, haptic master gain, haptic
    /// intensity.
    const SURVEY_SETTINGS: [u8; 7] = [0x00, 0x01, 0x19, 0x32, 0x46, 0x4c, 0x4f];
    /// Settings the harness may write, each byte-checked first: sleep inactivity timeout,
    /// haptic intensity and haptics enabled.
    const EXPERIMENT_SETTINGS: [u8; 3] = [0x32, 0x4f, 0x46];

    /// LED session through the real driver (#12), fed one command per line from the FIFO in
    /// `STEAM_LED_FIFO`, so the hold can last across commands:
    /// `survey` (read-only current values of [`SURVEY_SETTINGS`], #77), `write <hex setting>
    /// <value>` (byte-checked [`EXPERIMENT_SETTINGS`] only, read back), `set <id> <value>` (one of
    /// [`SETTINGS`] through the driver), `buzz` (the pinned test pulse through the driver), `off`
    /// (turn the controller off through the driver),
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
            show("off", &encode_turn_off());
            show("get", &encode_get_setting(SETTING_LED_USER_BRIGHTNESS));
            for setting in SURVEY_SETTINGS {
                show(
                    &format!("survey 89 {setting:02x}"),
                    &encode_get_setting(setting),
                );
            }
            for (setting, value) in [
                (0x32, 1800),
                (0x32, 900),
                (0x4f, 1),
                (0x4f, 2),
                (0x46, 0),
                (0x46, 1),
            ] {
                show(
                    &format!("write {setting:02x} {value}"),
                    &feature_frame(ID_SET_SETTINGS_VALUES, setting, value),
                );
            }
            for v in [0, 100] {
                show(&format!("led {v}"), &encode_led_brightness(v));
            }
            return;
        }
        let slots: Vec<HidrawNode> = hidraw::find(VENDOR_ID, PUCK_PRODUCT_ID)
            .into_iter()
            .filter(|n| n.interface.is_some_and(|i| SLOT_INTERFACES.contains(&i)))
            .collect();
        let mut d = SteamController::new(slots);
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
                    Some((dev, _)) => read_led_or_stop(dev.as_ref()),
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
                    let i = d
                        .connected_slot()
                        .ok_or_else(|| io::Error::other("no slot"))?;
                    let msg = read_led_or_stop((d.env.open_rw)(i)?.as_ref())?;
                    Ok(format!("{msg} (opened and closed)"))
                })(),
                ["status"] => d.controls().map(|c| {
                    c.iter()
                        .filter(|c| matches!(c.id.as_str(), "connection" | "battery" | "hold"))
                        .map(|c| format!("{} = {:?}", c.id, c.kind))
                        .collect::<Vec<_>>()
                        .join("; ")
                }),
                ["survey"] => match &d.held {
                    // Read-only: current values of the candidate settings (#77).
                    Some((dev, _)) => (|| {
                        let mut lines = Vec::new();
                        for setting in SURVEY_SETTINGS {
                            let mut retries = 0;
                            let (v, raw) = match query(dev.as_ref(), setting, &mut retries, &|| {
                                false
                            }) {
                                // A stall after all 50 attempts means this payload shape
                                // doesn't work for that command: drop it, don't probe.
                                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                                    lines.push(format!("89 {setting:02x}: stalled, dropped ({e})"));
                                    continue;
                                }
                                other => other?,
                            };
                            let hex: Vec<String> = raw.iter().map(|b| format!("{b:02x}")).collect();
                            match v {
                                Some(v) => lines.push(format!(
                                    "89 {setting:02x} = {v} ({:#06x}; reply {}; {retries} EPIPE)",
                                    v,
                                    hex[..6.min(hex.len())].join(" ")
                                )),
                                None => {
                                    println!("{}", lines.join("\n"));
                                    return Err(io::Error::other(format!(
                                        "89 {setting:02x}: reply doesn't echo 89 03 {setting:02x}: {}",
                                        hex.join(" ")
                                    )));
                                }
                            }
                        }
                        Ok(format!("\n{}", lines.join("\n")))
                    })(),
                    None => Ok("not held".into()),
                },
                ["write", setting, value] => match &d.held {
                    // Byte-checked experiment writes only (#77), each read back with 0x89.
                    Some((dev, _)) => (|| {
                        let setting = u8::from_str_radix(setting, 16).unwrap();
                        let value: u16 = value.parse().unwrap();
                        assert!(
                            EXPERIMENT_SETTINGS.contains(&setting),
                            "setting {setting:#04x} is not approved"
                        );
                        let frame = feature_frame(ID_SET_SETTINGS_VALUES, setting, value);
                        show("write", &frame);
                        let mut retries = 0;
                        match retry_epipe(&mut retries, &|| false, || dev.send_feature(&frame)) {
                            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                                return Ok(format!("send stalled, dropped ({e})"));
                            }
                            other => other?,
                        }
                        let sent_retries = retries;
                        let (v, raw) = match query(dev.as_ref(), setting, &mut retries, &|| false) {
                            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                                return Ok(format!("sent; read-back stalled, dropped ({e})"));
                            }
                            other => other?,
                        };
                        let hex: Vec<String> = raw.iter().map(|b| format!("{b:02x}")).collect();
                        match v {
                            Some(v) => Ok(format!(
                                "{setting:02x} reads {v} (reply {}; EPIPE {sent_retries} on send, {} on read)",
                                hex[..6.min(hex.len())].join(" "),
                                retries - sent_retries
                            )),
                            None => Err(io::Error::other(format!(
                                "reply doesn't echo 89 03 {setting:02x}: {}",
                                hex.join(" ")
                            ))),
                        }
                    })(),
                    None => Ok("not held".into()),
                },
                ["buzz"] => match &d.held {
                    // The byte-checked first pulse only: hid-steam's own mode-switch feedback.
                    Some(_) => {
                        let frame = encode_haptic_pulse(PAD_RIGHT, 400, 0, 1);
                        let hex: Vec<String> = frame.iter().map(|b| format!("{b:02x}")).collect();
                        println!("output: {}", hex.join(" "));
                        d.set("buzz", &Value::Trigger).map(|_| {
                            "pulse written through the driver (no read-back for output reports)"
                                .into()
                        })
                    }
                    None => Ok("not held".into()),
                },
                ["set", id, v] if SETTINGS.iter().any(|spec| spec.id == *id) => {
                    // Through the driver's own control, then show what it read back.
                    let spec = SETTINGS.iter().find(|spec| spec.id == *id).unwrap();
                    let value = match *v {
                        "true" => Value::Bool(true),
                        "false" => Value::Bool(false),
                        n => Value::Number(n.parse().unwrap()),
                    };
                    let frame = feature_frame(
                        ID_SET_SETTINGS_VALUES,
                        spec.setting,
                        spec.value_of(&value).unwrap(),
                    );
                    show("write", &frame);
                    d.set(id, &value).map(|_| {
                        format!(
                            "{id}: wrote {}, reads {:?} ({} EPIPE retries)",
                            spec.value_of(&value).unwrap(),
                            d.values.get(&spec.setting),
                            d.epipe_retries
                        )
                    })
                }
                ["off"] => {
                    // The byte-checked turn-off, through the driver's own action.
                    show("off", &encode_turn_off());
                    d.set("turn_off", &Value::Trigger).map(|_| {
                        "turn-off sent; the controller stays off until its Steam button".into()
                    })
                }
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
