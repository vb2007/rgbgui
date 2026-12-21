//! AJAZZ AK820 MAX (sold as Epomaker x AJAZZ), ROYUAN yc500 firmware on USB 3151:4015.
//!
//! The protocol is 64-byte feature reports, report ID 0, on the vendor interface (usage page
//! 0xFFFF, usage 2, USB interface 2). See the research dossier on issue #11.
//! Reads are live. Writes stay off (`WRITES_ENABLED`) until the vendor app spec and the
//! protocol review confirm them.

pub const VID: u16 = 0x3151;
pub const PID: u16 = 0x4015;
/// Reply to identify (0x8F) that names this board; 3151:4015 alone is shared by 90+ boards.
pub const DEVICE_ID: u32 = 1694;
pub const REPORT_LEN: usize = 64;

pub type Report = [u8; REPORT_LEN];

pub mod op {
    pub const SET_LEDPARAM: u8 = 0x07;
    pub const SET_USERPIC: u8 = 0x0C;
    pub const GET_REV: u8 = 0x80;
    pub const GET_PROFILE: u8 = 0x85;
    pub const GET_KBOPTION: u8 = 0x86;
    pub const GET_LEDPARAM: u8 = 0x87;
    pub const GET_KEYMATRIX: u8 = 0x89;
    pub const GET_FN: u8 = 0x90;
    pub const GET_DEBOUNCE: u8 = 0x91;
    pub const GET_SLEEP: u8 = 0x92;
    pub const GET_AUTO_OS: u8 = 0x97;
    pub const IDENTIFY: u8 = 0x8F;
}

fn ck(bytes: &[u8]) -> u8 {
    0xFF - bytes.iter().fold(0u8, |s, b| s.wrapping_add(*b))
}

/// Command with params at 1.., checksum over bytes 0..=6 at byte 7 ("Bit7").
pub fn packet(opcode: u8, params: &[u8]) -> Report {
    assert!(params.len() <= 6, "Bit7 packets carry at most 6 params");
    let mut r = [0u8; REPORT_LEN];
    r[0] = opcode;
    r[1..1 + params.len()].copy_from_slice(params);
    r[7] = ck(&r[..7]);
    r
}

/// Firmware replies echo the opcode; an unsupported opcode returns the previous reply instead.
pub fn check_echo(reply: &Report, opcode: u8) -> Option<&Report> {
    (reply[0] == opcode).then_some(reply)
}

pub fn decode_identify(reply: &Report) -> Option<u32> {
    check_echo(reply, op::IDENTIFY).map(|r| u32::from_le_bytes([r[1], r[2], r[3], r[4]]))
}

/// Firmware revision as BCD digits, e.g. reply `80 13 01` is "1.13".
pub fn decode_revision(reply: &Report) -> Option<String> {
    check_echo(reply, op::GET_REV).map(|r| format!("{:x}.{:02x}", r[2], r[1]))
}

/// Backlight state. `speed` is the wire value (yc500: 1 fastest .. 5 slowest).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedParam {
    pub mode: u8,
    pub speed: u8,
    pub brightness: u8,
    /// High nibble: direction/pattern option. Low nibble: 7/8 fixed colour vs rainbow (order is
    /// per board), 0..=6 a preset colour index.
    pub flags: u8,
    pub rgb: [u8; 3],
}

/// Highest wire mode we ever send; some yc500 images have no range guard.
pub const MAX_MODE: u8 = 19;

/// `None` for a field the board does not take, so a restore never sends something else.
pub fn encode_ledparam(p: &LedParam) -> Option<Report> {
    if p.mode > MAX_MODE || !(1..=5).contains(&p.speed) || p.brightness > 4 {
        return None;
    }
    let mut r = [0u8; REPORT_LEN];
    r[..8].copy_from_slice(&[
        op::SET_LEDPARAM,
        p.mode,
        p.speed,
        p.brightness,
        p.flags,
        p.rgb[0],
        p.rgb[1],
        p.rgb[2],
    ]);
    r[8] = ck(&r[..8]); // LEDPARAM is "Bit8": checksum over 0..=7 at byte 8
    Some(r)
}

pub fn decode_ledparam(reply: &Report) -> Option<LedParam> {
    check_echo(reply, op::GET_LEDPARAM).map(|r| LedParam {
        mode: r[1],
        speed: r[2],
        brightness: r[3],
        flags: r[4],
        rgb: [r[5], r[6], r[7]],
    })
}

/// 128 slots × 4 bytes, read as 8 raw pages with `packet(GET_KEYMATRIX | GET_FN, &[profile, page])`.
pub const KEYMAP_PAGES: u8 = 8;
pub type Keymap = [[u8; 4]; 128];

pub fn decode_keymap(pages: &[Report]) -> Option<Keymap> {
    if pages.len() != KEYMAP_PAGES as usize {
        return None;
    }
    let mut map = [[0u8; 4]; 128];
    for (i, slot) in pages
        .iter()
        .flatten()
        .collect::<Vec<_>>()
        .chunks(4)
        .enumerate()
    {
        map[i] = [*slot[0], *slot[1], *slot[2], *slot[3]];
    }
    Some(map)
}

pub const USERPIC_BYTES: usize = 128 * 3;
const USERPIC_PAGE: usize = 56;

/// Per-key colours (RGB per slot, slot = LED index) as 7 SET_USERPIC pages; mode 13 shows them.
/// shortcut: writes flash and stalls the endpoint if repeated fast; rate-limit in the driver.
pub fn encode_userpic(colors: &[[u8; 3]; 128]) -> Vec<Report> {
    let blob: Vec<u8> = colors.iter().flatten().copied().collect();
    let len = (USERPIC_BYTES as u16).to_le_bytes();
    blob.chunks(USERPIC_PAGE)
        .enumerate()
        .map(|(page, data)| {
            let mut r = packet(op::SET_USERPIC, &[0, len[0], len[1], page as u8, 0, 0]);
            r[8..8 + data.len()].copy_from_slice(data);
            r
        })
        .collect()
}

/// One key cap for the per-key widget. x/y/w/h in key units (1.0 = one key), x/y top-left.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct KeyCap {
    pub label: &'static str,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Matrix slot `column * 6 + row`: the USERPIC colour index and the keymap slot.
    pub led_index: u8,
}

const fn k(label: &'static str, x: f32, y: f32, w: f32, led_index: u8) -> KeyCap {
    KeyCap {
        label,
        x,
        y,
        w,
        h: 1.0,
        led_index,
    }
}

/// 75% ANSI, 81 keys; slots read from this board's keymap. The knob (press = slot 53, turns =
/// slots 90/91) has no LED and is not listed.
/// shortcut: F-row gaps and the knob/screen area are a generic 75% guess, not measured.
pub const KEYS: &[KeyCap] = &[
    k("Esc", 0.0, 0.0, 1.0, 0),
    k("F1", 1.25, 0.0, 1.0, 6),
    k("F2", 2.25, 0.0, 1.0, 12),
    k("F3", 3.25, 0.0, 1.0, 18),
    k("F4", 4.25, 0.0, 1.0, 24),
    k("F5", 5.5, 0.0, 1.0, 30),
    k("F6", 6.5, 0.0, 1.0, 36),
    k("F7", 7.5, 0.0, 1.0, 42),
    k("F8", 8.5, 0.0, 1.0, 48),
    k("F9", 9.75, 0.0, 1.0, 54),
    k("F10", 10.75, 0.0, 1.0, 60),
    k("F11", 11.75, 0.0, 1.0, 66),
    k("F12", 12.75, 0.0, 1.0, 72),
    k("`", 0.0, 1.0, 1.0, 1),
    k("1", 1.0, 1.0, 1.0, 7),
    k("2", 2.0, 1.0, 1.0, 13),
    k("3", 3.0, 1.0, 1.0, 19),
    k("4", 4.0, 1.0, 1.0, 25),
    k("5", 5.0, 1.0, 1.0, 31),
    k("6", 6.0, 1.0, 1.0, 37),
    k("7", 7.0, 1.0, 1.0, 43),
    k("8", 8.0, 1.0, 1.0, 49),
    k("9", 9.0, 1.0, 1.0, 55),
    k("0", 10.0, 1.0, 1.0, 61),
    k("-", 11.0, 1.0, 1.0, 67),
    k("=", 12.0, 1.0, 1.0, 73),
    k("Backspace", 13.0, 1.0, 2.0, 79),
    k("Del", 15.0, 1.0, 1.0, 85),
    k("Tab", 0.0, 2.0, 1.5, 2),
    k("Q", 1.5, 2.0, 1.0, 8),
    k("W", 2.5, 2.0, 1.0, 14),
    k("E", 3.5, 2.0, 1.0, 20),
    k("R", 4.5, 2.0, 1.0, 26),
    k("T", 5.5, 2.0, 1.0, 32),
    k("Y", 6.5, 2.0, 1.0, 38),
    k("U", 7.5, 2.0, 1.0, 44),
    k("I", 8.5, 2.0, 1.0, 50),
    k("O", 9.5, 2.0, 1.0, 56),
    k("P", 10.5, 2.0, 1.0, 62),
    k("[", 11.5, 2.0, 1.0, 68),
    k("]", 12.5, 2.0, 1.0, 74),
    k("\\", 13.5, 2.0, 1.5, 80),
    k("PgUp", 15.0, 2.0, 1.0, 86),
    k("Caps", 0.0, 3.0, 1.75, 3),
    k("A", 1.75, 3.0, 1.0, 9),
    k("S", 2.75, 3.0, 1.0, 15),
    k("D", 3.75, 3.0, 1.0, 21),
    k("F", 4.75, 3.0, 1.0, 27),
    k("G", 5.75, 3.0, 1.0, 33),
    k("H", 6.75, 3.0, 1.0, 39),
    k("J", 7.75, 3.0, 1.0, 45),
    k("K", 8.75, 3.0, 1.0, 51),
    k("L", 9.75, 3.0, 1.0, 57),
    k(";", 10.75, 3.0, 1.0, 63),
    k("'", 11.75, 3.0, 1.0, 69),
    k("Enter", 12.75, 3.0, 2.25, 81),
    k("PgDn", 15.0, 3.0, 1.0, 87),
    k("Shift", 0.0, 4.0, 2.25, 4),
    k("Z", 2.25, 4.0, 1.0, 16),
    k("X", 3.25, 4.0, 1.0, 22),
    k("C", 4.25, 4.0, 1.0, 28),
    k("V", 5.25, 4.0, 1.0, 34),
    k("B", 6.25, 4.0, 1.0, 40),
    k("N", 7.25, 4.0, 1.0, 46),
    k("M", 8.25, 4.0, 1.0, 52),
    k(",", 9.25, 4.0, 1.0, 58),
    k(".", 10.25, 4.0, 1.0, 64),
    k("/", 11.25, 4.0, 1.0, 70),
    k("Shift", 12.25, 4.0, 1.75, 76),
    k("Up", 14.0, 4.0, 1.0, 82),
    k("End", 15.0, 4.0, 1.0, 88),
    k("Ctrl", 0.0, 5.0, 1.25, 5),
    k("Win", 1.25, 5.0, 1.25, 17),
    k("Alt", 2.5, 5.0, 1.25, 23),
    k("Space", 3.75, 5.0, 6.25, 41),
    k("Alt", 10.0, 5.0, 1.0, 59),
    k("Fn", 11.0, 5.0, 1.0, 65),
    k("Ctrl", 12.0, 5.0, 1.0, 71),
    k("Left", 13.0, 5.0, 1.0, 77),
    k("Down", 14.0, 5.0, 1.0, 83),
    k("Right", 15.0, 5.0, 1.0, 89),
];

// ---- Driver ----------------------------------------------------------------------------

use crate::model::{Control, Device, DeviceKind, Key, Kind, Rgb, Value};
use crate::transport::hidraw::{self, Hidraw, HidrawNode};
use std::io;
use std::thread::sleep;
use std::time::Duration;

/// shortcut: every write is refused until the protocol review and the vendor app spec confirm
/// SET_LEDPARAM, the options write and SET_USERPIC on this board; enable after that (#11).
const WRITES_ENABLED: bool = false;

/// The reply is ready about 100 ms after the request; faster polling can stall the endpoint.
const REPLY_DELAY: Duration = Duration::from_millis(100);
const GAP: Duration = Duration::from_millis(20);

/// Wire effect numbers and names, in the Effect choice's order. 13 is the per-key picture.
const EFFECTS: &[(u8, &str)] = &[
    (1, "Static"),
    (2, "Breathing"),
    (3, "Spectrum"),
    (4, "Wave"),
    (5, "Ripple"),
    (6, "Star dots"),
    (7, "Flow"),
    (8, "Key shadow"),
    (9, "Layers"),
    (10, "Sine"),
    (11, "Spring"),
    (12, "Neon"),
    (13, "Per-key picture"),
    (14, "Radiant"),
    (15, "Loop"),
    (16, "Colour grid"),
    (17, "Snowfall"),
    (18, "Meteor"),
    (19, "Silent snow"),
];

/// The flags low nibble, confirmed on this board with the Fn+→ cycle: 0..=6 presets,
/// 7 the packet's RGB, 8 rainbow.
const COLOUR_MODES: &[&str] = &[
    "Red", "Orange", "Yellow", "Green", "Cyan", "Blue", "Magenta", "Custom", "Rainbow",
];

/// Options bitfield (GET 0x86 byte 2), confirmed live with Fn+Win and Fn+X.
const OPT_WIN_LOCK: u8 = 0x01;
const OPT_BACKLIGHT_OFF: u8 = 0x10;

/// One request/reply exchange on the vendor interface.
pub trait Port {
    fn query(&mut self, request: &Report) -> io::Result<Report>;
}

impl Port for Hidraw {
    fn query(&mut self, request: &Report) -> io::Result<Report> {
        let mut buf = [0u8; REPORT_LEN + 1]; // report id 0, then the 64 bytes
        buf[1..].copy_from_slice(request);
        self.send_feature(&buf)?;
        sleep(REPLY_DELAY);
        buf.fill(0);
        let n = self.get_feature(&mut buf)?;
        sleep(GAP);
        if n != buf.len() {
            return Err(io::Error::other(format!("short feature report: {n} bytes")));
        }
        let mut reply = [0u8; REPORT_LEN];
        reply.copy_from_slice(&buf[1..]);
        Ok(reply)
    }
}

fn get<P: Port>(port: &mut P, opcode: u8) -> io::Result<Report> {
    let reply = port.query(&packet(opcode, &[]))?;
    check_echo(&reply, opcode).copied().ok_or_else(|| {
        io::Error::other(format!(
            "no reply to {opcode:#04x} (stale {:#04x})",
            reply[0]
        ))
    })
}

/// Everything the board reports, read in one pass.
#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub revision: String,
    pub led: LedParam,
    pub options: u8,
    pub debounce: u8,
    /// Seconds: light sleep BT, light sleep 2.4G, deep sleep BT, deep sleep 2.4G.
    pub sleep: [u16; 4],
    pub auto_os: bool,
}

pub fn read_state<P: Port>(port: &mut P) -> io::Result<State> {
    let id = decode_identify(&get(port, op::IDENTIFY)?).unwrap_or_default();
    if id != DEVICE_ID {
        // Other boards share this USB id and opcodes mean other registers there.
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("ROYUAN board id {id} is not the AK820 MAX ({DEVICE_ID})"),
        ));
    }
    let revision = decode_revision(&get(port, op::GET_REV)?).unwrap_or_default();
    let led = decode_ledparam(&get(port, op::GET_LEDPARAM)?).expect("echo checked");
    let options = get(port, op::GET_KBOPTION)?[2];
    let debounce = get(port, op::GET_DEBOUNCE)?[2];
    let s = get(port, op::GET_SLEEP)?;
    let sleep = [0, 1, 2, 3].map(|i| u16::from_le_bytes([s[1 + 2 * i], s[2 + 2 * i]]));
    let auto_os = get(port, op::GET_AUTO_OS)?[1] == 1;
    Ok(State {
        revision,
        led,
        options,
        debounce,
        sleep,
        auto_os,
    })
}

fn keys() -> Vec<Key> {
    KEYS.iter()
        .map(|k| Key {
            label: k.label.into(),
            x: k.x,
            y: k.y,
            w: k.w,
            h: k.h,
            led_index: k.led_index.into(),
        })
        .collect()
}

fn slider(value: f32, max: f32, unit: &str) -> Kind {
    Kind::Slider {
        value,
        min: 0.0,
        max,
        step: 1.0,
        unit: unit.into(),
    }
}

fn choice(options: impl IntoIterator<Item = impl Into<String>>, index: Option<usize>) -> Kind {
    Kind::Choice {
        options: options.into_iter().map(Into::into).collect(),
        index,
    }
}

/// The controls for `state`. `picture` is the host's per-key picture (the board can't report it).
pub fn controls_for(state: &State, picture: &[Option<Rgb>]) -> Vec<Control> {
    let led = &state.led;
    let effect = EFFECTS.iter().position(|(n, _)| *n == led.mode);
    let colour = usize::from(led.flags & 0x0F);
    let colour = (colour < COLOUR_MODES.len()).then_some(colour);
    // yc500 speed is a frame divider: wire 1 fastest .. 5 slowest, shown as 0 slow .. 4 fast.
    let speed = if (1..=5).contains(&led.speed) {
        f32::from(5 - led.speed)
    } else {
        f32::NAN
    };
    let [ls_bt, ls_rf, ds_bt, ds_rf] = state.sleep.map(|s| format!("{} min {} s", s / 60, s % 60));
    let off = |c: Control| Control {
        enabled: WRITES_ENABLED,
        ..c
    };
    vec![
        Control::new(
            "firmware",
            "Firmware",
            Kind::Readout(state.revision.clone()),
        )
        .group("Device"),
        off(Control::new(
            "backlight",
            "Backlight on",
            Kind::Toggle(Some(state.options & OPT_BACKLIGHT_OFF == 0)),
        ))
        .group("Lighting"),
        off(Control::new(
            "effect",
            "Effect",
            choice(EFFECTS.iter().map(|(_, n)| *n), effect),
        ))
        .group("Lighting"),
        off(Control::new(
            "brightness",
            "Brightness",
            slider(f32::from(led.brightness), 4.0, ""),
        ))
        .group("Lighting"),
        off(Control::new("speed", "Speed", slider(speed, 4.0, ""))).group("Lighting"),
        off(Control::new(
            "colour_mode",
            "Colour",
            choice(COLOUR_MODES.iter().copied(), colour),
        ))
        .group("Lighting"),
        off(Control::new(
            "colour",
            "Custom colour",
            Kind::Color(Some(led.rgb)),
        ))
        .group("Lighting"),
        off(Control::new(
            "keys",
            "Key colours",
            Kind::PerKey {
                keys: keys(),
                colors: picture.to_vec(),
            },
        ))
        .group("Per-key colour"),
        off(Control::new(
            "keys_apply",
            "Apply key colours",
            Kind::Action,
        ))
        .group("Per-key colour"),
        off(Control::new(
            "win_lock",
            "Win key lock",
            Kind::Toggle(Some(state.options & OPT_WIN_LOCK != 0)),
        ))
        .group("Keys"),
        Control::new(
            "debounce",
            "Debounce",
            Kind::Readout(state.debounce.to_string()),
        )
        .group("System"),
        Control::new("sleep_bt", "Light sleep (Bluetooth)", Kind::Readout(ls_bt)).group("System"),
        Control::new("sleep_rf", "Light sleep (2.4 GHz)", Kind::Readout(ls_rf)).group("System"),
        Control::new("deep_bt", "Deep sleep (Bluetooth)", Kind::Readout(ds_bt)).group("System"),
        Control::new("deep_rf", "Deep sleep (2.4 GHz)", Kind::Readout(ds_rf)).group("System"),
        Control::new(
            "auto_os",
            "Automatic OS detection",
            Kind::Readout(if state.auto_os { "On" } else { "Off" }.into()),
        )
        .group("System"),
    ]
}

/// The vendor interface: `0xFFFF:2`, no report id, 64-byte feature report. Interfaces 0 and 1
/// carry the keystrokes and are never opened.
fn is_vendor_node(interface: Option<u8>, descriptor: &[u8]) -> bool {
    interface == Some(2) && descriptor.starts_with(&[0x06, 0xFF, 0xFF, 0x09, 0x02])
}

pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    Ok(hidraw::find(VID, PID)
        .into_iter()
        .filter(|n| {
            n.report_descriptor()
                .is_ok_and(|d| is_vendor_node(n.interface, &d))
        })
        .map(|node| {
            Box::new(Ak820Max {
                name: "ROYUAN keyboard".into(),
                node,
                port: None,
                picture: vec![None; 128],
            }) as Box<dyn Device>
        })
        .collect())
}

struct Ak820Max {
    name: String,
    node: HidrawNode,
    port: Option<Hidraw>,
    picture: Vec<Option<Rgb>>,
}

impl Ak820Max {
    fn port(&mut self) -> io::Result<&mut Hidraw> {
        if self.port.is_none() {
            self.port = Some(Hidraw::open(&self.node)?);
        }
        Ok(self.port.as_mut().expect("just opened"))
    }
}

impl Device for Ak820Max {
    fn id(&self) -> String {
        format!("ajazz_ak820_max:{VID:04x}:{PID:04x}:{}", self.node.phys)
    }
    fn name(&self) -> String {
        self.name.clone()
    }
    fn kind(&self) -> DeviceKind {
        DeviceKind::Keyboard
    }

    fn controls(&mut self) -> io::Result<Vec<Control>> {
        let state = read_state(self.port()?).inspect_err(|_| self.port = None)?;
        self.name = "AJAZZ AK820 MAX".into();
        Ok(controls_for(&state, &self.picture))
    }

    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        if !WRITES_ENABLED {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{control}: writes to this keyboard are off until its protocol is verified (#11)"
                ),
            ));
        }
        Err(io::Error::other(format!(
            "{control} {value:?}: not implemented yet"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Report {
        let mut r = [0u8; REPORT_LEN];
        for (i, b) in (0..s.len()).step_by(2).enumerate() {
            r[i] = u8::from_str_radix(&s[b..b + 2], 16).unwrap();
        }
        r
    }

    #[test]
    fn get_packets_match_the_bytes_sent_to_the_board() {
        assert_eq!(
            &packet(op::GET_LEDPARAM, &[])[..9],
            &[0x87, 0, 0, 0, 0, 0, 0, 0x78, 0]
        );
        assert_eq!(
            &packet(op::IDENTIFY, &[])[..8],
            &[0x8F, 0, 0, 0, 0, 0, 0, 0x70]
        );
        // keymap page 3 of profile 0
        assert_eq!(
            &packet(op::GET_KEYMATRIX, &[0, 3])[..8],
            &[0x89, 0, 3, 0, 0, 0, 0, 0x73]
        );
    }

    // Replies captured from the board on 2026-12-21.
    #[test]
    fn decodes_identify_and_revision() {
        assert_eq!(decode_identify(&hex("8f9e060000000070")), Some(DEVICE_ID));
        assert_eq!(
            decode_revision(&hex("801301000000007f")).as_deref(),
            Some("1.13")
        );
        assert_eq!(
            decode_identify(&hex("8701020402b4b4b4")),
            None,
            "stale reply"
        );
    }

    #[test]
    fn ledparam_round_trip() {
        let p = decode_ledparam(&hex("8701020402b4b4b4")).unwrap();
        assert_eq!(
            p,
            LedParam {
                mode: 1,
                speed: 2,
                brightness: 4,
                flags: 2,
                rgb: [0xb4; 3]
            }
        );
        let r = encode_ledparam(&p).unwrap();
        assert_eq!(&r[..10], &[0x07, 1, 2, 4, 2, 0xb4, 0xb4, 0xb4, 0xD3, 0]);
        assert!(r[10..].iter().all(|b| *b == 0));
    }

    #[test]
    fn ledparam_refuses_out_of_range_fields() {
        let ok = LedParam {
            mode: 1,
            speed: 1,
            brightness: 4,
            flags: 7,
            rgb: [0; 3],
        };
        assert!(encode_ledparam(&ok).is_some());
        for bad in [
            LedParam {
                mode: MAX_MODE + 1,
                ..ok
            },
            LedParam { speed: 0, ..ok },
            LedParam { speed: 6, ..ok },
            LedParam {
                brightness: 5,
                ..ok
            },
        ] {
            assert_eq!(encode_ledparam(&bad), None, "{bad:?}");
        }
    }

    #[test]
    fn userpic_pages() {
        let mut colors = [[0u8; 3]; 128];
        colors[0] = [1, 2, 3];
        colors[127] = [4, 5, 6];
        let pages = encode_userpic(&colors);
        assert_eq!(pages.len(), 7);
        assert_eq!(
            &pages[0][..11],
            &[0x0C, 0, 0x80, 0x01, 0, 0, 0, 0x72, 1, 2, 3]
        );
        // last page: 384 - 6 * 56 = 48 bytes, slot 127 ends the data
        assert_eq!(&pages[6][..8], &[0x0C, 0, 0x80, 0x01, 6, 0, 0, 0x6C]);
        assert_eq!(&pages[6][8 + 45..8 + 48], &[4, 5, 6]);
        assert!(pages[6][8 + 48..].iter().all(|b| *b == 0));
    }

    #[test]
    fn keymap_decodes_column_major_slots() {
        // First page of profile 0's base layer, as read from the board.
        let mut pages = vec![hex(concat!(
            "000029000000350000002b00000039000000e1000000e00000003a0000001e00",
            "0000140000000400000000000000000000003b0000001f0000001a0000001600"
        ))];
        pages.resize(8, [0; REPORT_LEN]);
        let map = decode_keymap(&pages).unwrap();
        assert_eq!(map[0], [0, 0, 0x29, 0]); // Esc, column 0 row 0
        assert_eq!(map[5], [0, 0, 0xE0, 0]); // LCtrl, column 0 row 5
        assert_eq!(map[6], [0, 0, 0x3A, 0]); // F1, column 1 row 0
        assert!(decode_keymap(&pages[..7]).is_none());
    }

    #[test]
    fn key_table_is_81_keys_on_distinct_slots() {
        assert_eq!(KEYS.len(), 81);
        let mut slots: Vec<u8> = KEYS.iter().map(|k| k.led_index).collect();
        slots.sort();
        slots.dedup();
        assert_eq!(slots.len(), 81);
        assert!(
            slots
                .iter()
                .all(|s| (*s as usize) < 128 && ![53, 90, 91].contains(s))
        );
    }

    /// Replays replies captured from the board and records every request.
    struct Replay {
        replies: Vec<Report>,
        sent: Vec<Report>,
    }

    impl Port for Replay {
        fn query(&mut self, request: &Report) -> io::Result<Report> {
            self.sent.push(*request);
            Ok(self.replies.remove(0))
        }
    }

    // The read pass from 2026-12-21: identify, revision, LEDPARAM, options, debounce, sleep, auto-OS.
    fn captured() -> Replay {
        let replies = [
            "8f9e060000000070",
            "801301000000007f",
            "8701020402b4b4b4",
            "8600000000000079",
            "910001000000006e",
            "927800780090069006",
            "9701000000000068",
        ];
        Replay {
            replies: replies.iter().map(|r| hex(r)).collect(),
            sent: vec![],
        }
    }

    #[test]
    fn read_state_decodes_the_captured_pass() {
        let mut port = captured();
        let state = read_state(&mut port).unwrap();
        assert_eq!(
            state,
            State {
                revision: "1.13".into(),
                led: LedParam {
                    mode: 1,
                    speed: 2,
                    brightness: 4,
                    flags: 2,
                    rgb: [0xb4; 3]
                },
                options: 0,
                debounce: 1,
                sleep: [120, 120, 1680, 1680],
                auto_os: true,
            }
        );
        let opcodes: Vec<u8> = port.sent.iter().map(|r| r[0]).collect();
        assert_eq!(
            opcodes,
            [0x8F, 0x80, 0x87, 0x86, 0x91, 0x92, 0x97],
            "reads only"
        );
    }

    #[test]
    fn other_boards_and_stale_replies_are_refused() {
        let mut port = captured();
        port.replies[0] = hex("8f9f060000000070"); // id 1695
        assert_eq!(
            read_state(&mut port).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(port.sent.len(), 1, "nothing after a foreign identify");

        let mut port = captured();
        port.replies[3] = port.replies[2]; // 0x86 answered with the previous reply
        assert!(read_state(&mut port).is_err());
    }

    #[test]
    fn controls_map_the_board_state() {
        let state = read_state(&mut captured()).unwrap();
        let controls = controls_for(&state, &[None; 128]);
        let kind = |id: &str| &controls.iter().find(|c| c.id == id).unwrap().kind;
        assert_eq!(kind("firmware"), &Kind::Readout("1.13".into()));
        assert_eq!(kind("backlight"), &Kind::Toggle(Some(true)));
        assert!(matches!(
            kind("effect"),
            Kind::Choice { index: Some(0), .. }
        )); // Static
        assert!(matches!(
            kind("colour_mode"),
            Kind::Choice { index: Some(2), .. }
        )); // Yellow
        assert!(matches!(kind("speed"), Kind::Slider { value, .. } if *value == 3.0)); // wire 2
        assert_eq!(kind("deep_rf"), &Kind::Readout("28 min 0 s".into()));
        let Kind::PerKey { keys, colors } = kind("keys") else {
            panic!()
        };
        assert_eq!((keys.len(), colors.len()), (81, 128));
        assert!(
            colors.iter().all(Option::is_none),
            "the board can't report the picture"
        );
        assert!(
            controls
                .iter()
                .filter(|c| !matches!(c.kind, Kind::Readout(_)))
                .all(|c| !c.enabled)
        );
    }

    #[test]
    fn unknown_effect_and_colour_values_are_unknown() {
        let mut state = read_state(&mut captured()).unwrap();
        state.led = LedParam {
            mode: 25,
            speed: 0,
            flags: 0x0B,
            ..state.led
        };
        let controls = controls_for(&state, &[None; 128]);
        let kind = |id: &str| &controls.iter().find(|c| c.id == id).unwrap().kind;
        assert!(matches!(kind("effect"), Kind::Choice { index: None, .. }));
        assert!(matches!(
            kind("colour_mode"),
            Kind::Choice { index: None, .. }
        ));
        assert!(matches!(kind("speed"), Kind::Slider { value, .. } if value.is_nan()));
    }

    #[test]
    fn only_the_vendor_interface_matches() {
        // Report descriptors read from this board's three interfaces.
        let vendor = [0x06, 0xff, 0xff, 0x09, 0x02, 0xa1, 0x01];
        let keyboard = [0x05, 0x01, 0x09, 0x06, 0xa1, 0x01];
        let multi = [0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01];
        assert!(is_vendor_node(Some(2), &vendor));
        assert!(!is_vendor_node(Some(0), &keyboard));
        assert!(!is_vendor_node(Some(1), &multi));
        assert!(!is_vendor_node(Some(1), &vendor), "interface must be 2 too");
    }

    /// Live, read-only: `cargo test -- --ignored ak820_live_read` with the keyboard plugged in.
    #[test]
    #[ignore = "needs the keyboard"]
    fn ak820_live_read() {
        let mut devices = probe().unwrap();
        assert_eq!(devices.len(), 1, "exactly one vendor interface");
        let controls = devices[0].controls().unwrap();
        assert_eq!(devices[0].name(), "AJAZZ AK820 MAX");
        for c in &controls {
            eprintln!("{:<12} {:?}", c.id, c.kind);
        }
    }
}
