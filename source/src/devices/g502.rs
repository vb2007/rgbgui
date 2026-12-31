//! Logitech G502 LIGHTSPEED (`046d:c08d`, on its cable) over HID++ 2.0.
//!
//! The mouse runs from onboard profiles (feature 0x8100): DPI levels, report rate,
//! button bindings and lighting live in 255-byte flash sectors. The driver edits the
//! active profile and keeps every byte it doesn't understand. Protocol notes and the
//! live feature table are in the research dossier on issue #9.

use super::{backup_root, write_backup};
use crate::hidpp::{self, DEVICE_INDEX_WIRED, Hidpp};
use crate::model::{
    Action, Changed, Control, Device, DeviceKind, Key, Kind, Macro, MacroSize, Scene, ScenePlan,
    Step, StepKind, Value, is_refusal, refusal, valid_usage,
};
use crate::transport::hidraw;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Feature IDs used by this driver; nothing else is ever sent to the mouse.
pub const F_BATTERY_VOLTAGE: u16 = 0x1001;
pub const F_COLOR_LED_EFFECTS: u16 = 0x8070;
pub const F_ONBOARD_PROFILES: u16 = 0x8100;
pub const F_REPORT_RATE: u16 = 0x8060;
pub const F_ADJUSTABLE_DPI: u16 = 0x2201;

pub const SECTOR_SIZE: usize = 255;
pub const BUTTONS: usize = 11;
pub const ZONES: usize = 2;
pub const DPI_LEVELS: usize = 5;

/// CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF), as stored big-endian at the end of a sector.
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// True if the sector's last two bytes are the CRC of the rest.
pub fn crc_ok(sector: &[u8]) -> bool {
    let n = sector.len();
    n > 2 && crc16(&sector[..n - 2]).to_be_bytes() == sector[n - 2..]
}

/// Writes the CRC into the sector's last two bytes.
pub fn seal(sector: &mut [u8]) {
    let n = sector.len();
    let crc = crc16(&sector[..n - 2]);
    sector[n - 2..].copy_from_slice(&crc.to_be_bytes());
}

/// Profile directory (sector 0): `(sector, enabled)` per profile, ending at `FF FF`.
pub fn parse_directory(sector: &[u8]) -> Vec<(u16, bool)> {
    sector
        .as_chunks::<4>()
        .0
        .iter()
        .map(|e| (u16::from_be_bytes([e[0], e[1]]), e[2] != 0))
        .take_while(|&(s, _)| s != 0xFFFF)
        .collect()
}

/// Enables `sector` in a directory read from the mouse, editing only its entry (or
/// appending one before the `FF FF` terminator), and reseals it.
pub fn enable_in_directory(dir: &mut [u8; SECTOR_SIZE], sector: u16) -> io::Result<()> {
    let mut off = 0;
    while off + 8 <= SECTOR_SIZE - 2 {
        let s = u16::from_be_bytes([dir[off], dir[off + 1]]);
        if s == sector {
            dir[off + 2] = 1;
            seal(dir);
            return Ok(());
        }
        if s == 0xFFFF {
            dir[off..off + 4].copy_from_slice(&[
                sector.to_be_bytes()[0],
                sector.to_be_bytes()[1],
                1,
                0,
            ]);
            dir[off + 4..off + 8].copy_from_slice(&[0xFF, 0xFF, 0, 0]);
            seal(dir);
            return Ok(());
        }
        off += 4;
    }
    Err(io::Error::other(
        "profile directory is full or has no terminator",
    ))
}

/// One lighting effect, as the 11-byte LED struct of a profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Led {
    Off,
    Fixed([u8; 3]),
    /// Colour cycle; `brightness` 1..=100.
    Cycle {
        period_ms: u16,
        brightness: u8,
    },
    Breathing {
        color: [u8; 3],
        period_ms: u16,
        brightness: u8,
    },
    /// Anything else (a G HUB effect we don't model): kept byte for byte.
    Other([u8; 11]),
}

pub const EFFECT_OFF: u8 = 0x00;
pub const EFFECT_FIXED: u8 = 0x01;
pub const EFFECT_CYCLE: u8 = 0x03;
pub const EFFECT_BREATHING: u8 = 0x0A;

/// Intensity 0 means 100 %.
fn brightness(b: u8) -> u8 {
    if b == 0 { 100 } else { b.min(100) }
}

impl Led {
    pub fn decode(b: &[u8]) -> Led {
        let b: [u8; 11] = b[..11].try_into().unwrap();
        let rgb = [b[1], b[2], b[3]];
        match b[0] {
            EFFECT_OFF => Led::Off,
            EFFECT_FIXED => Led::Fixed(rgb),
            EFFECT_CYCLE => Led::Cycle {
                period_ms: u16::from_be_bytes([b[6], b[7]]),
                brightness: brightness(b[8]),
            },
            EFFECT_BREATHING => Led::Breathing {
                color: rgb,
                period_ms: u16::from_be_bytes([b[4], b[5]]),
                brightness: brightness(b[7]),
            },
            _ => Led::Other(b),
        }
    }

    fn id(&self) -> u8 {
        match self {
            Led::Off => EFFECT_OFF,
            Led::Fixed(_) => EFFECT_FIXED,
            Led::Cycle { .. } => EFFECT_CYCLE,
            Led::Breathing { .. } => EFFECT_BREATHING,
            Led::Other(raw) => raw[0],
        }
    }

    /// Writes this effect into an existing 11-byte struct. For the same effect only the
    /// fields modelled here change, so the rest (the breathing waveform, the fixed ramp)
    /// keeps its value; a different effect starts from zeros.
    pub fn apply_to(&self, b: &mut [u8; 11]) {
        if let Led::Other(raw) = self {
            *b = *raw;
            return;
        }
        if b[0] != self.id() {
            *b = [0; 11];
            b[0] = self.id();
        }
        match *self {
            Led::Fixed(c) => b[1..4].copy_from_slice(&c),
            Led::Cycle {
                period_ms,
                brightness,
            } => {
                b[6..8].copy_from_slice(&period_ms.to_be_bytes());
                b[8] = brightness;
            }
            Led::Breathing {
                color,
                period_ms,
                brightness,
            } => {
                b[1..4].copy_from_slice(&color);
                b[4..6].copy_from_slice(&period_ms.to_be_bytes());
                b[7] = brightness;
            }
            Led::Off | Led::Other(_) => {}
        }
    }

    pub fn encode(&self) -> [u8; 11] {
        let mut b = [0u8; 11];
        self.apply_to(&mut b);
        b
    }
}

/// 0x8070 setZoneEffect parameters for an 11-byte LED struct: zone, the effect's index
/// in the zone's effect list (`effect_ids`, from getZoneEffectInfo; the mouse rejects an
/// effect ID here), the struct's parameter bytes, and persistence 0 (the zones report no
/// persistence support).
pub fn zone_effect_params(led: &[u8; 11], zone: u8, effect_ids: &[u8]) -> Option<[u8; 13]> {
    let index = effect_ids.iter().position(|&id| id == led[0])? as u8;
    let mut p = [0u8; 13];
    p[0] = zone;
    p[1] = index;
    p[2..12].copy_from_slice(&led[1..11]);
    Some(p)
}

/// One button binding (4 bytes in the profile).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binding {
    /// HID mouse-button bitmask (1 left, 2 right, 4 middle, 8 back, 0x10 forward).
    Mouse(u16),
    Key {
        modifiers: u8,
        key: u8,
    },
    Consumer(u16),
    /// `0x90` special function, see [`SPECIALS`].
    Special(u8),
    Disabled,
    /// Runs the macro at `address` (big-endian) in writable flash `sector`:
    /// `00 <sector> <address>`. The first byte is the memory type, 0 = writable (hidpp's
    /// ProfileFormat); a macro in ROM (1) is kept as `Raw`.
    Macro {
        sector: u8,
        address: u16,
    },
    /// Anything unknown (a ROM macro, Solaar's "stop macro"): kept byte for byte.
    Raw([u8; 4]),
}

impl Binding {
    pub fn decode(b: &[u8]) -> Binding {
        let b: [u8; 4] = b[..4].try_into().unwrap();
        match b {
            [0x80, 0x01, h, l] => Binding::Mouse(u16::from_be_bytes([h, l])),
            [0x80, 0x02, m, k] => Binding::Key {
                modifiers: m,
                key: k,
            },
            [0x80, 0x03, h, l] => Binding::Consumer(u16::from_be_bytes([h, l])),
            [0x90, code, ..] => Binding::Special(code),
            [0x00, sector, ah, al] => Binding::Macro {
                sector,
                address: u16::from_be_bytes([ah, al]),
            },
            [0xFF, ..] => Binding::Disabled,
            raw => Binding::Raw(raw),
        }
    }

    pub fn encode(&self) -> [u8; 4] {
        match *self {
            Binding::Mouse(m) => {
                let [h, l] = m.to_be_bytes();
                [0x80, 0x01, h, l]
            }
            Binding::Key { modifiers, key } => [0x80, 0x02, modifiers, key],
            Binding::Consumer(u) => {
                let [h, l] = u.to_be_bytes();
                [0x80, 0x03, h, l]
            }
            // The factory form: the ROM profile (sector 0x0101), G HUB's profiles 2-5 and a
            // G HUB G-Shift profile on this mouse (libratbag#1089) all have 00 in byte 2. With
            // libratbag's FF there, G-Shift (0x0B) didn't engage on the user's G502 (#97).
            Binding::Special(code) => [0x90, code, 0x00, 0x00],
            Binding::Disabled => [0xFF; 4],
            Binding::Macro { sector, address } => {
                let [ah, al] = address.to_be_bytes();
                [0x00, sector, ah, al]
            }
            Binding::Raw(raw) => raw,
        }
    }
}

/// Special function codes (`0x90`), named after G HUB's actions.
pub const SPECIALS: &[(u8, &str)] = &[
    (0x01, "Wheel tilt left"),
    (0x02, "Wheel tilt right"),
    (0x03, "DPI up"),
    (0x04, "DPI down"),
    (0x05, "DPI cycle"),
    (0x06, "DPI default"),
    (0x07, "DPI shift"),
    (0x08, "Next profile"),
    (0x09, "Previous profile"),
    (0x0A, "Cycle profile"),
    (0x0B, "G-Shift"),
    (0x0C, "Battery indicator"),
    (0x10, "Scroll down"),
    (0x11, "Scroll up"),
];

const G_SHIFT: Binding = Binding::Special(0x0B);

/// The physical buttons, in profile slot order (from the factory bindings).
pub const BUTTON_NAMES: [&str; BUTTONS] = [
    "Left click",
    "Right click",
    "Middle click",
    "Back (G4)",
    "Forward (G5)",
    "Sniper (G6)",
    "G7",
    "G8",
    "G9",
    "Wheel tilt right",
    "Wheel tilt left",
];

/// One onboard profile sector. Every byte not named here is kept as read.
#[derive(Clone, PartialEq, Eq)]
pub struct Profile(pub [u8; SECTOR_SIZE]);

const P_RATE: usize = 0;
const P_DEFAULT_DPI: usize = 1;
const P_SHIFT_DPI: usize = 2;
const P_DPI: usize = 3;
const P_BUTTONS: usize = 32;
const P_GSHIFT: usize = 96;
const P_LEDS: usize = 208;

impl Profile {
    pub fn from_sector(b: &[u8]) -> Option<Profile> {
        Some(Profile(b.try_into().ok()?))
    }

    pub fn report_interval_ms(&self) -> u8 {
        self.0[P_RATE]
    }
    pub fn set_report_interval_ms(&mut self, ms: u8) {
        self.0[P_RATE] = ms;
    }
    pub fn default_dpi_index(&self) -> u8 {
        self.0[P_DEFAULT_DPI]
    }
    pub fn set_default_dpi_index(&mut self, i: u8) {
        self.0[P_DEFAULT_DPI] = i;
    }
    pub fn shift_dpi_index(&self) -> u8 {
        self.0[P_SHIFT_DPI]
    }
    pub fn set_shift_dpi_index(&mut self, i: u8) {
        self.0[P_SHIFT_DPI] = i;
    }
    /// DPI of level `i`; 0 means the level is off.
    pub fn dpi(&self, i: usize) -> u16 {
        let o = P_DPI + 2 * i;
        u16::from_le_bytes([self.0[o], self.0[o + 1]])
    }
    pub fn set_dpi(&mut self, i: usize, dpi: u16) {
        let o = P_DPI + 2 * i;
        self.0[o..o + 2].copy_from_slice(&dpi.to_le_bytes());
    }
    pub fn binding(&self, i: usize) -> Binding {
        Binding::decode(&self.0[P_BUTTONS + 4 * i..])
    }
    pub fn set_binding(&mut self, i: usize, b: Binding) {
        self.put_binding(P_BUTTONS + 4 * i, b);
    }
    /// Writes a binding; a slot that already holds this same special keeps its bytes 2-3,
    /// and any other special goes in the factory form. G-Shift always does: with libratbag's
    /// bytes it may not work (see `encode`).
    fn put_binding(&mut self, o: usize, b: Binding) {
        let new = b.encode();
        if b == G_SHIFT || !(new[0] == 0x90 && self.0[o..o + 2] == new[..2]) {
            self.0[o..o + 4].copy_from_slice(&new);
        }
    }
    /// The raw 4-byte binding word of slot `i`, normal or G-Shift bank.
    pub fn binding_word(&self, i: usize, gshift: bool) -> [u8; 4] {
        let o = if gshift { P_GSHIFT } else { P_BUTTONS } + 4 * i;
        self.0[o..o + 4].try_into().unwrap()
    }
    /// The G-Shift bank: what button `i` does while a G-Shift button is held.
    pub fn gshift_binding(&self, i: usize) -> Binding {
        Binding::decode(&self.0[P_GSHIFT + 4 * i..])
    }
    pub fn set_gshift_binding(&mut self, i: usize, b: Binding) {
        self.put_binding(P_GSHIFT + 4 * i, b);
    }
    pub fn led(&self, zone: usize) -> Led {
        Led::decode(&self.0[P_LEDS + 11 * zone..])
    }
    pub fn led_bytes(&self, zone: usize) -> [u8; 11] {
        let o = P_LEDS + 11 * zone;
        self.0[o..o + 11].try_into().unwrap()
    }
    /// Sets the zone's LED, and its alternate slot when that is in use.
    /// shortcut: the alternate slot's meaning is unknown (#9 dossier, open question 4);
    /// libratbag's writer, which wrote the user's profile 1, copies the LED into it, so we
    /// do the same. Expose it as its own control once its meaning is confirmed.
    pub fn set_led(&mut self, zone: usize, led: Led) {
        let mut b = self.led_bytes(zone);
        led.apply_to(&mut b);
        let o = P_LEDS + 11 * zone;
        self.0[o..o + 11].copy_from_slice(&b);
        let alt = o + 11 * ZONES;
        if self.0[alt..alt + 11] != [0xFF; 11] {
            self.0[alt..alt + 11].copy_from_slice(&b);
        }
    }
    /// `set_led` for a pick on the page. What the page doesn't show (the waveform, the ramp) comes
    /// back with the effect that the zone has in `saved`, and a look it has already is no change.
    /// The saved look is the saved bytes: brightness 100 % can be stored as 00 or 64 (#899).
    fn pick_led(&mut self, zone: usize, led: Led, saved: &Profile) {
        let bytes = saved.led_bytes(zone);
        if led == saved.led(zone) {
            if self.led_bytes(zone) != bytes {
                self.set_led(zone, Led::Other(bytes));
            }
            return;
        }
        if led.id() != self.led(zone).id() && led.id() == bytes[0] {
            self.set_led(zone, Led::Other(bytes));
        }
        if self.led(zone) != led {
            self.set_led(zone, led);
        }
    }
    /// Whether both store the same; the CRC bytes don't count.
    fn same(&self, other: &Profile) -> bool {
        self.0[..SECTOR_SIZE - 2] == other.0[..SECTOR_SIZE - 2]
    }
    /// The sector, ready to write, with a fresh CRC.
    pub fn sealed(&self) -> [u8; SECTOR_SIZE] {
        let mut b = self.0;
        seal(&mut b);
        b
    }
}

/// One step of an onboard macro (0x8100 macro format 1). An op's length follows its
/// opcode range (0x00-1F: 1, 0x20-3F: 2, 0x40-5F: 3, 0x60-7F: 5 bytes), multi-byte values
/// are big-endian, and a jump carries a full address, as cvuchener/hidpp's MacroFormat
/// reads and writes them. Verified on the mouse (#24): Key, Consumer, Delay, Wheel and Move
/// (every way) and Buttons (the left one) ran live; loops and jumps haven't.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacroOp {
    /// Waits one macro step.
    Noop,
    /// 0x01 wait for release, 0x02 repeat until release, 0x03 repeat forever: loop and
    /// play-mode markers. Decoded so a macro reads, but not offered for editing.
    Flow(u8),
    /// 0x20 vertical / 0x21 horizontal wheel.
    Wheel { horizontal: bool, delta: i8 },
    /// 0x40, milliseconds, big-endian.
    Delay(u16),
    /// 0x41 down / 0x42 up, mouse-button mask (big-endian, as in bindings).
    Buttons { down: bool, mask: u16 },
    /// 0x43 press / 0x44 release: modifier bitmask and a keyboard (page 7) usage.
    Key { down: bool, modifiers: u8, key: u8 },
    /// 0x45 down / 0x46 up, consumer (page 0x0C) usage, big-endian.
    Consumer { down: bool, usage: u16 },
    /// 0x60 `<memory type 0> <sector> <offset BE>`: continue in another writable sector.
    Jump { sector: u8, offset: u16 },
    /// 0x61, pointer move, big-endian i16s, signed (verified in all four directions, #24).
    Move { dx: i16, dy: i16 },
    /// 0xFF
    End,
}

impl MacroOp {
    /// Decodes one op at the start of `b`: the op and its length, or `None` for an unknown
    /// opcode or a truncated op.
    pub fn decode(b: &[u8]) -> Option<(MacroOp, usize)> {
        let be = |i: usize| Some(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]));
        let op = *b.first()?;
        Some(match op {
            0x00 => (MacroOp::Noop, 1),
            0x01..=0x03 => (MacroOp::Flow(op), 1),
            0x20 | 0x21 => (
                MacroOp::Wheel {
                    horizontal: op == 0x21,
                    delta: *b.get(1)? as i8,
                },
                2,
            ),
            0x40 => (MacroOp::Delay(be(1)?), 3),
            0x41 | 0x42 => (
                MacroOp::Buttons {
                    down: op == 0x41,
                    mask: be(1)?,
                },
                3,
            ),
            0x43 | 0x44 => (
                MacroOp::Key {
                    down: op == 0x43,
                    modifiers: *b.get(1)?,
                    key: *b.get(2)?,
                },
                3,
            ),
            0x45 | 0x46 => (
                MacroOp::Consumer {
                    down: op == 0x45,
                    usage: be(1)?,
                },
                3,
            ),
            // Jumps within writable memory (type 0) only; a ROM jump doesn't decode.
            0x60 if *b.get(1)? == 0 => (
                MacroOp::Jump {
                    sector: *b.get(2)?,
                    offset: be(3)?,
                },
                5,
            ),
            0x61 => (
                MacroOp::Move {
                    dx: be(1)? as i16,
                    dy: be(3)? as i16,
                },
                5,
            ),
            0xFF => (MacroOp::End, 1),
            _ => return None,
        })
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        match *self {
            MacroOp::Noop => out.push(0x00),
            MacroOp::Flow(op) => out.push(op),
            MacroOp::Wheel { horizontal, delta } => {
                out.extend([if horizontal { 0x21 } else { 0x20 }, delta as u8])
            }
            MacroOp::Delay(ms) => {
                out.push(0x40);
                out.extend(ms.to_be_bytes());
            }
            MacroOp::Buttons { down, mask } => {
                out.push(if down { 0x41 } else { 0x42 });
                out.extend(mask.to_be_bytes());
            }
            MacroOp::Key {
                down,
                modifiers,
                key,
            } => out.extend([if down { 0x43 } else { 0x44 }, modifiers, key]),
            MacroOp::Consumer { down, usage } => {
                out.push(if down { 0x45 } else { 0x46 });
                out.extend(usage.to_be_bytes());
            }
            MacroOp::Jump { sector, offset } => {
                out.extend([0x60, 0x00, sector]);
                out.extend(offset.to_be_bytes());
            }
            MacroOp::Move { dx, dy } => {
                out.push(0x61);
                out.extend(dx.to_be_bytes());
                out.extend(dy.to_be_bytes());
            }
            MacroOp::End => out.push(0xFF),
        }
    }
}

/// Why a macro couldn't be read; the binding is then kept as it is.
#[derive(Debug, PartialEq, Eq)]
pub enum MacroError {
    UnknownOpcode {
        sector: u16,
        offset: usize,
        opcode: u8,
    },
    /// An op runs into the sector's last two bytes (its CRC) or past its end.
    Truncated { sector: u16, offset: usize },
    /// More than `MAX_MACRO_OPS` ops or `MAX_MACRO_JUMPS` jumps: probably a loop.
    TooLong,
    /// A jump or a binding points outside the macro sectors.
    BadSector(u16),
}

pub const MAX_MACRO_OPS: usize = 1024;
pub const MAX_MACRO_JUMPS: usize = 16;

/// Reads the macro starting at (`sector`, `offset`), following jumps, up to its End.
/// `sector_bytes` returns a sector's bytes, or `None` for a sector outside the macro area.
/// The returned ops exclude jumps and the End.
pub fn decode_macro(
    mut sector_bytes: impl FnMut(u16) -> Option<[u8; SECTOR_SIZE]>,
    mut sector: u16,
    mut offset: usize,
) -> Result<Vec<MacroOp>, MacroError> {
    let mut ops = Vec::new();
    let mut jumps = 0;
    let mut data = sector_bytes(sector).ok_or(MacroError::BadSector(sector))?;
    loop {
        if ops.len() >= MAX_MACRO_OPS {
            return Err(MacroError::TooLong);
        }
        let body = &data[..SECTOR_SIZE - 2]; // the CRC is not macro data
        let Some((op, len)) = MacroOp::decode(body.get(offset..).unwrap_or(&[])) else {
            // A known opcode that doesn't fit is truncated; anything else is unknown.
            return Err(match body.get(offset) {
                Some(&opcode)
                    if MacroOp::decode(&[opcode, 0, 0, 0, 0]).is_none()
                        || (opcode == 0x60 && body.get(offset + 1).is_some_and(|&t| t != 0)) =>
                {
                    MacroError::UnknownOpcode {
                        sector,
                        offset,
                        opcode,
                    }
                }
                _ => MacroError::Truncated { sector, offset },
            });
        };
        match op {
            MacroOp::End => return Ok(ops),
            MacroOp::Jump {
                sector: s,
                offset: o,
            } => {
                jumps += 1;
                if jumps > MAX_MACRO_JUMPS {
                    return Err(MacroError::TooLong);
                }
                sector = s as u16;
                offset = o as usize;
                data = sector_bytes(sector).ok_or(MacroError::BadSector(sector))?;
            }
            op => {
                ops.push(op);
                offset += len;
            }
        }
    }
}

/// A macro sector holding `ops` at offset 0, then FF, sealed. With no ops it's the empty
/// macro (End, CRC B9 2A), which stands in for an erased sector: the mouse stores a sector
/// without a CRC but reports a failure at memoryWriteEnd (#202's sitting), so the app never
/// writes one. `ops` must fit (253 bytes encoded).
pub fn sealed_macro(ops: &[MacroOp]) -> [u8; SECTOR_SIZE] {
    let mut d = [0xFFu8; SECTOR_SIZE];
    let m = encode_macro(ops);
    d[..m.len()].copy_from_slice(&m);
    seal(&mut d);
    d
}

/// Encodes ops as one stream ending in End (no jumps; placing it in flash is separate).
pub fn encode_macro(ops: &[MacroOp]) -> Vec<u8> {
    let mut out = Vec::new();
    for op in ops
        .iter()
        .filter(|op| !matches!(op, MacroOp::Jump { .. } | MacroOp::End))
    {
        op.encode(&mut out);
    }
    MacroOp::End.encode(&mut out);
    out
}

// ---------------------------------------------------------------------------------------
// Conversions to the device model's actions and macro steps (#41), for the key-map and
// macro editors.
// ---------------------------------------------------------------------------------------

const MODIFIER_BASE: u32 = 0x0007_00E0;
const PAGE_KEYBOARD: u32 = 0x07 << 16;
const PAGE_CONSUMER: u32 = 0x0C << 16;

/// A key or consumer binding as HID usages: modifiers as page-7 E0..E7, then the key; or the
/// one consumer usage. `None` for any other binding.
pub fn binding_usages(b: Binding) -> Option<Vec<u32>> {
    match b {
        // The model takes page-7 keys 0x04..=0xE7 only, and at least one usage.
        Binding::Key {
            modifiers: 0,
            key: 0,
        } => None,
        Binding::Key { key, .. } if key != 0 && !(0x04..=0xE7).contains(&key) => None,
        Binding::Key { modifiers, key } => {
            let mut u: Vec<u32> = (0..8)
                .filter(|n| modifiers & (1 << n) != 0)
                .map(|n| MODIFIER_BASE + n)
                .collect();
            if key != 0 {
                u.push(PAGE_KEYBOARD | key as u32);
            }
            Some(u)
        }
        Binding::Consumer(usage) => Some(vec![PAGE_CONSUMER | usage as u32]),
        _ => None,
    }
}

/// The binding for usages pressed together: page-7 modifiers plus at most one other page-7
/// key, or exactly one consumer usage. `None` if the mouse can't store it.
pub fn usages_binding(usages: &[u32]) -> Option<Binding> {
    if !usages.iter().all(|&u| valid_usage(u)) || usages.is_empty() {
        return None;
    }
    if let [u] = usages
        && u >> 16 == 0x0C
    {
        return Some(Binding::Consumer((u & 0xFFFF) as u16));
    }
    let (mut modifiers, mut key) = (0u8, None);
    for &u in usages {
        match u {
            _ if u >> 16 != 0x07 => return None,
            MODIFIER_BASE..=0x0007_00E7 => modifiers |= 1 << (u - MODIFIER_BASE),
            _ if key.is_none() => key = Some(u as u8),
            _ => return None, // two keys
        }
    }
    Some(Binding::Key {
        modifiers,
        key: key.unwrap_or(0),
    })
}

/// Model steps as macro ops (without the End). `None` if a step can't be stored: an invalid
/// usage, or a button outside 1..=16. Long delays are split into 65535 ms ops. Wheel signs
/// follow HID (dy > 0 up, dx > 0 right); the mouse shares them (verified every way, #24).
pub fn steps_to_ops(steps: &[Step]) -> Option<Vec<MacroOp>> {
    let mut ops = Vec::new();
    for &step in steps {
        match step {
            Step::Key { usage, .. } if !valid_usage(usage) => return None,
            Step::Key { usage, down } if usage >> 16 == 0x0C => ops.push(MacroOp::Consumer {
                down,
                usage: (usage & 0xFFFF) as u16,
            }),
            Step::Key { usage, down } => match usage {
                MODIFIER_BASE..=0x0007_00E7 => ops.push(MacroOp::Key {
                    down,
                    modifiers: 1 << (usage - MODIFIER_BASE),
                    key: 0,
                }),
                _ => ops.push(MacroOp::Key {
                    down,
                    modifiers: 0,
                    key: usage as u8,
                }),
            },
            Step::Button { button, down } if (1..=16).contains(&button) => {
                ops.push(MacroOp::Buttons {
                    down,
                    mask: 1 << (button - 1),
                })
            }
            Step::Button { .. } => return None,
            Step::Delay(ms) => {
                let mut left = ms;
                loop {
                    let chunk = left.min(u16::MAX as u32);
                    ops.push(MacroOp::Delay(chunk as u16));
                    left -= chunk;
                    if left == 0 {
                        break;
                    }
                }
            }
            Step::Move { dx, dy } => ops.push(MacroOp::Move { dx, dy }),
            Step::Scroll { dx, dy } => {
                if dy != 0 {
                    ops.push(MacroOp::Wheel {
                        horizontal: false,
                        delta: dy,
                    });
                }
                if dx != 0 {
                    ops.push(MacroOp::Wheel {
                        horizontal: true,
                        delta: dx,
                    });
                }
            }
        }
    }
    Some(ops)
}

/// Macro ops as model steps. A key op with modifiers becomes modifier steps around the key
/// (pressed first, released last); a multi-button op one step per button. `None` for loop
/// markers, no-ops, jumps and unknown keys, which the model can't show: such a macro is kept.
pub fn ops_to_steps(ops: &[MacroOp]) -> Option<Vec<Step>> {
    let mut steps = Vec::new();
    for &op in ops {
        match op {
            MacroOp::Key {
                down,
                modifiers,
                key,
            } => {
                // as in `binding_usages`: the model has no such key
                if key != 0 && !(0x04..=0xE7).contains(&key) {
                    return None;
                }
                let mods = (0..8u32)
                    .filter(|n| modifiers & (1 << n) != 0)
                    .map(|n| Step::Key {
                        usage: MODIFIER_BASE + n,
                        down,
                    });
                let key = (key != 0).then_some(Step::Key {
                    usage: PAGE_KEYBOARD | key as u32,
                    down,
                });
                if down {
                    steps.extend(mods.chain(key));
                } else {
                    steps.extend(key.into_iter().chain(mods));
                }
            }
            MacroOp::Consumer { down, usage } => steps.push(Step::Key {
                usage: PAGE_CONSUMER | usage as u32,
                down,
            }),
            MacroOp::Buttons { down, mask } => steps.extend(
                (0..16u8)
                    .filter(|n| mask & (1 << n) != 0)
                    .map(|n| Step::Button {
                        button: n + 1,
                        down,
                    }),
            ),
            MacroOp::Delay(ms) => steps.push(Step::Delay(ms as u32)),
            MacroOp::Move { dx, dy } => steps.push(Step::Move { dx, dy }),
            MacroOp::Wheel {
                horizontal: false,
                delta,
            } => steps.push(Step::Scroll { dx: 0, dy: delta }),
            MacroOp::Wheel {
                horizontal: true,
                delta,
            } => steps.push(Step::Scroll { dx: delta, dy: 0 }),
            MacroOp::Noop | MacroOp::Flow(_) | MacroOp::Jump { .. } | MacroOp::End => return None,
        }
    }
    Some(steps)
}

/// The first mouse button `steps` leave pressed at their end. The mouse wouldn't let go of it
/// when the macro stops, so `set_macro` refuses such a macro.
pub fn held_button(steps: &[Step]) -> Option<u8> {
    steps.iter().enumerate().find_map(|(i, s)| match *s {
        Step::Button { button, down: true } => {
            let up = Step::Button {
                button,
                down: false,
            };
            (!steps[i..].contains(&up)).then_some(button)
        }
        _ => None,
    })
}

/// Encoded bytes of a macro, End included (the model's live size); `usize::MAX` if it can't
/// be stored at all.
pub fn macro_size(steps: &[Step]) -> usize {
    steps_to_ops(steps).map_or(usize::MAX, |ops| encode_macro(&ops).len())
}

/// 0x1001 getBatteryVoltage: millivolts and, on external power, the charge state.
/// Bits 0-2 are only meaningful with bit 7 (external power) set; bit 4 is trickle charging.
pub fn decode_battery(p: &[u8]) -> (u16, Option<&'static str>) {
    let mv = u16::from_be_bytes([p[0], p[1]]);
    let flags = p[2];
    let state = (flags & 0x80 != 0).then_some(match flags & 0x07 {
        0 if flags & 0x10 != 0 => "Trickle charging",
        0 => "Charging",
        1 => "Full",
        2 => "Not charging",
        _ => "Charge error",
    });
    (mv, state)
}

/// Rough charge estimate from millivolts, rounded to 10 %: a straight line from 3.50 V
/// (treated as empty) to 4.15 V (a rested full Li-ion/LiPo cell). The real discharge
/// curve is not linear, so the UI also shows the voltage.
pub fn battery_percent(mv: u16) -> u8 {
    const EMPTY: u32 = 3500;
    const FULL: u32 = 4150;
    let mv = (mv as u32).clamp(EMPTY, FULL);
    let pct = (mv - EMPTY) * 100 / (FULL - EMPTY);
    (((pct + 5) / 10) * 10) as u8
}

/// 0x2201 getSensorDpiList: `(min, max, step)`. Values after the sensor byte are BE u16,
/// zero-terminated; one with the top three bits set is the step between its neighbours.
pub fn decode_dpi_range(p: &[u8]) -> Option<(u16, u16, u16)> {
    let vals: Vec<u16> = p[1..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_be_bytes(c))
        .take_while(|&v| v != 0)
        .collect();
    match vals[..] {
        [min, step, max, ..] if step >= 0xE000 && step & 0x1FFF != 0 && min <= max => {
            Some((min, max, step & 0x1FFF))
        }
        _ => None,
    }
}

/// 0x8060 getReportRateList: the supported intervals in ms (bit n = n+1 ms).
pub fn decode_rate_list(mask: u8) -> Vec<u8> {
    (0..8)
        .filter(|i| mask & (1 << i) != 0)
        .map(|i| i + 1)
        .collect()
}

// ---------------------------------------------------------------------------------------
// Session: the mouse's state, staged edits and every write, over any Read + Write handle.
// ---------------------------------------------------------------------------------------

/// Device firmware info feature (identification only).
pub const F_DEVICE_FW: u16 = 0x0003;
const ROM_BASE: u16 = 0x0100;

fn hid(e: hidpp::Error) -> io::Error {
    match e {
        hidpp::Error::Io(e) => e,
        hidpp::Error::Timeout => io::Error::new(io::ErrorKind::TimedOut, e),
        e => io::Error::other(e),
    }
}

/// Errors after which the node must be reopened: no reply, unplugged, or another device.
fn device_gone(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::NotFound | io::ErrorKind::BrokenPipe
    ) || matches!(
        e.raw_os_error(),
        Some(libc::ENODEV | libc::EIO | libc::ENXIO)
    )
}

/// Refusals of a request: the session stays usable.
fn refuse(msg: impl Into<String>) -> io::Error {
    refusal(io::ErrorKind::InvalidInput, msg)
}

/// The actions a button can be bound to, in the order the UI lists them.
pub fn actions() -> Vec<(String, Binding)> {
    let mut a: Vec<(String, Binding)> = [
        ("Left click", Binding::Mouse(0x01)),
        ("Right click", Binding::Mouse(0x02)),
        ("Middle click", Binding::Mouse(0x04)),
        ("Back", Binding::Mouse(0x08)),
        ("Forward", Binding::Mouse(0x10)),
    ]
    .into_iter()
    .map(|(n, b)| (n.to_string(), b))
    .collect();
    a.extend(
        SPECIALS
            .iter()
            .map(|&(c, n)| (n.to_string(), Binding::Special(c))),
    );
    for (n, b) in [
        ("Volume up", Binding::Consumer(0x00E9)),
        ("Volume down", Binding::Consumer(0x00EA)),
        ("Mute", Binding::Consumer(0x00E2)),
        ("Play/pause", Binding::Consumer(0x00CD)),
        ("Next track", Binding::Consumer(0x00B5)),
        ("Previous track", Binding::Consumer(0x00B6)),
        (
            "Copy (Ctrl+C)",
            Binding::Key {
                modifiers: 0x01,
                key: 0x06,
            },
        ),
        (
            "Cut (Ctrl+X)",
            Binding::Key {
                modifiers: 0x01,
                key: 0x1B,
            },
        ),
        (
            "Paste (Ctrl+V)",
            Binding::Key {
                modifiers: 0x01,
                key: 0x19,
            },
        ),
        (
            "Undo (Ctrl+Z)",
            Binding::Key {
                modifiers: 0x01,
                key: 0x1D,
            },
        ),
        (
            "Enter",
            Binding::Key {
                modifiers: 0,
                key: 0x28,
            },
        ),
        (
            "Escape",
            Binding::Key {
                modifiers: 0,
                key: 0x29,
            },
        ),
        // Browser, media and system keys (HID consumer page, as Solaar's HID_CONSUMERCODES
        // decodes bindings) and common shortcuts (page-7 keys with modifier bits) (#80).
        ("Browser back", Binding::Consumer(0x0224)),
        ("Browser forward", Binding::Consumer(0x0225)),
        ("Browser home", Binding::Consumer(0x0223)),
        ("Browser refresh", Binding::Consumer(0x0227)),
        ("Search", Binding::Consumer(0x0221)),
        ("Stop media", Binding::Consumer(0x00B7)),
        ("Fast forward", Binding::Consumer(0x00B3)),
        ("Rewind", Binding::Consumer(0x00B4)),
        ("Web browser", Binding::Consumer(0x0196)),
        ("File manager", Binding::Consumer(0x0194)),
        ("Email", Binding::Consumer(0x018A)),
        ("Calculator", Binding::Consumer(0x0192)),
        ("Lock screen", Binding::Consumer(0x019E)),
        ("Brightness up", Binding::Consumer(0x006F)),
        ("Brightness down", Binding::Consumer(0x0070)),
        (
            "Alt+Tab",
            Binding::Key {
                modifiers: 0x04,
                key: 0x2B,
            },
        ),
        (
            "Show desktop (Win+D)",
            Binding::Key {
                modifiers: 0x08,
                key: 0x07,
            },
        ),
        (
            "New tab (Ctrl+T)",
            Binding::Key {
                modifiers: 0x01,
                key: 0x17,
            },
        ),
        (
            "Close tab (Ctrl+W)",
            Binding::Key {
                modifiers: 0x01,
                key: 0x1A,
            },
        ),
        (
            "Reopen tab (Ctrl+Shift+T)",
            Binding::Key {
                modifiers: 0x03,
                key: 0x17,
            },
        ),
        (
            "Next tab (Ctrl+Tab)",
            Binding::Key {
                modifiers: 0x01,
                key: 0x2B,
            },
        ),
        (
            "Previous tab (Ctrl+Shift+Tab)",
            Binding::Key {
                modifiers: 0x03,
                key: 0x2B,
            },
        ),
        (
            "Print Screen",
            Binding::Key {
                modifiers: 0,
                key: 0x46,
            },
        ),
        ("Disabled", Binding::Disabled),
    ] {
        a.push((n.to_string(), b));
    }
    a
}

/// The macro step kinds the app writes, all run on the mouse in live tests (#24). Of the
/// buttons only the left one ran; the others differ by their bit in the mask, as in a binding.
const MACRO_STEPS: [StepKind; 6] = [
    StepKind::Key,
    StepKind::Consumer,
    StepKind::Button,
    StepKind::Delay,
    StepKind::Move,
    StepKind::Scroll,
];

/// The last named option: what the button does in the factory profile (#1071).
const OWN_FUNCTION: &str = "The button's own function";

/// The options before the macros: `actions`, then `OWN_FUNCTION`.
pub fn actions_names() -> Vec<String> {
    let names = actions().into_iter().map(|(n, _)| n);
    names.chain([OWN_FUNCTION.to_string()]).collect()
}

pub const EFFECTS: [&str; 4] = ["Off", "Fixed colour", "Colour cycle", "Breathing"];
/// Zone 0 (0x8070 location 1) is the DPI indicator, zone 1 (location 2) the G logo,
/// both confirmed by eye on the mouse.
const ZONE_NAMES: [&str; ZONES] = ["DPI lights", "Logo"];
const PERIOD_MIN: u16 = 1000;
const PERIOD_STEP: u16 = 100;
/// What an effect starts with when nothing is known from the profile, see `last_led`.
const FIRST_LED: ([u8; 3], u16, u8) = ([0xFF; 3], 8000, 100);
const READ_FAILED: &str = "reading the mouse's state failed; discard to try again";
const LIST_CUT: &str = "turning a profile on was cut off, so the list of profiles on the mouse is incomplete. \
     To repair it, discard any changes and pick a profile under Active profile";
const NO_PROFILE: &str = "the mouse reports no active user profile. To go on, discard any changes and pick one under \
     Active profile";
const HOST_MODE: &str =
    "onboard profiles are disabled (host mode); enable them, e.g. by replugging the mouse";
const PERIOD_MAX: u16 = 20000;

pub struct Session<T: Read + Write> {
    h: Hidpp<T>,
    firmware: String,
    /// The mouse's own number: private, so only ever compared (`Unsaved`, `Cut`). A mouse that
    /// reports only zeros is told from another one by its port alone.
    unit: [u8; 4],
    profiles: u16,
    /// The mouse has a G-Shift bank (descriptor mechanical layout, bits 0-1 = 2).
    gshift: bool,
    /// The descriptor's macro format; only format 1 (hidpp's MacroFormat) is decoded.
    macro_format: u8,
    /// Sectors read for the macro scan; cleared on every reload and write.
    sector_cache: std::collections::HashMap<u16, [u8; SECTOR_SIZE]>,
    /// All flash sectors: directory, profiles, then macros.
    sectors: u16,
    roms: u16,
    dpi_range: (u16, u16, u16),
    /// Supported report intervals in ms.
    rates: Vec<u8>,
    /// Effect IDs of each zone, in effect-index order.
    effect_ids: [Vec<u8>; ZONES],
    dir: Vec<(u16, bool)>,
    /// Sector of the active profile.
    active: u16,
    /// The active profile as it is in flash, and with the user's unsaved edits.
    flash: Profile,
    staged: Profile,
    /// Zones whose unsaved look the mouse may not show: the connection was lost (`resume`), or
    /// the mouse was on another profile or in host mode. The page keeps the look, but nothing
    /// sends it again before the next edit of the zone or Save.
    unlit: [bool; ZONES],
    /// Each zone's last colour, period (ms) and brightness in the shown profile: another effect
    /// starts with them, as not every effect holds all three.
    last_led: [([u8; 3], u16, u8); ZONES],
    /// Why the mouse is read-only right now, if it is: a bad CRC, a failed read, host mode,
    /// or no current user profile.
    read_only: Option<String>,
    /// The shown state may be stale (host mode, or no user profile, was seen since the last
    /// reload): reload once onboard mode is back with a user profile and nothing is staged.
    reload_pending: bool,
    backup_root: PathBuf,
    /// Each macro slot's steps as the page last showed them; empty until it did (#365).
    shown_macros: Vec<Option<Vec<Step>>>,
    /// Where this session's backup is, once it's made.
    backup_dir: Option<PathBuf>,
    /// The last backup made, for the page: it stays when `backup_dir` is cleared for a new one.
    shown_backup: Option<PathBuf>,
    /// Our Save left the shown profile half written on the mouse: only Save works until then.
    cut: Option<Cut>,
    /// The macro sectors (#391) and the directory (#413) our own write left half written: only
    /// these are written although their CRC is wrong. In memory only, like `cut`.
    cut_sectors: CutSectors,
    /// What the page says about a macro slot whose CRC is wrong, from the last scan, and
    /// whether our own save left it so.
    macro_note: Option<(String, bool)>,
    /// Edits kept for other G502s, which this one took the place of: one for each mouse.
    waiting: Vec<Unsaved>,
    /// Bindings read from the mouse that have no name, in the order first seen: the KeyMap
    /// options after the named actions and macro slots (append-only, as the model requires).
    customs: Vec<[u8; 4]>,
    /// The profiles and macro sectors as a page last showed them or this app wrote them.
    on_page: HashMap<u16, [u8; SECTOR_SIZE]>,
    /// For `take_changed`.
    changed: Option<Changed>,
}

/// A Save that failed, and whose old contents couldn't be written back (#352): what must still
/// be so for Save to write over that profile although its CRC is wrong.
#[derive(Clone)]
struct Cut {
    unit: [u8; 4],
    dir: Vec<(u16, bool)>,
    /// The backup with the intact profile.
    backup: PathBuf,
    /// A repair was refused or failed: Discard is open again, so nobody is trapped.
    stuck: bool,
}

/// The shown profile with its unsaved edits, kept while the mouse can't be reached (#342).
struct Unsaved {
    unit: [u8; 4],
    active: u16,
    flash: Profile,
    staged: Profile,
    customs: Vec<[u8; 4]>,
    last_led: [([u8; 3], u16, u8); ZONES],
    cut: Option<Cut>,
}

impl Unsaved {
    fn more_than_lights(&self) -> bool {
        self.cut.is_some() || differ_beyond_lights(&self.flash, &self.staged)
    }
}

/// Whether two profiles differ in more than the lighting (each zone's LED and its alternate
/// slot, see `Profile::set_led`) and the CRC.
fn differ_beyond_lights(a: &Profile, b: &Profile) -> bool {
    let lights = P_LEDS..P_LEDS + 2 * 11 * ZONES;
    (0..SECTOR_SIZE - 2).any(|i| !lights.contains(&i) && a.0[i] != b.0[i])
}

/// See `Device::unsaved`. Edits also wait in `kept` while the mouse can't be reached, and in
/// `waiting` while another one is connected.
fn unsaved<T: Read + Write>(session: &Option<Session<T>>, kept: &Kept) -> Option<String> {
    let kept = match session {
        Some(s) if s.cut.is_some() || differ_beyond_lights(&s.flash, &s.staged) => true,
        Some(s) => s.waiting.iter().any(Unsaved::more_than_lights),
        None => kept.unsaved.iter().any(Unsaved::more_than_lights),
    };
    kept.then(|| "changes not saved to the mouse".into())
}

/// By the mouse's `unit` and the sector: every content our writes can have left there, for
/// `is_cut`. The directory's first one is the intact one from before.
type CutSectors = HashMap<([u8; 4], u16), Vec<[u8; SECTOR_SIZE]>>;

/// What outlives a session while the mouse can't be reached.
#[derive(Default)]
struct Kept {
    unsaved: Vec<Unsaved>,
    cut_sectors: CutSectors,
    /// The last mouse, with its `on_page`, `changed` and `shown_backup`.
    unit: Option<[u8; 4]>,
    on_page: HashMap<u16, [u8; SECTOR_SIZE]>,
    changed: Option<Changed>,
    shown_backup: Option<PathBuf>,
}

/// In a backup folder: the `unit` of the mouse it's from. Never shown.
const UNIT_FILE: &str = "unit-id.bin";

const KEPT_FOR_OTHER: &str = "the unsaved changes are for the G502 that was connected before, and are kept until it's back \
     or you discard them";

impl<T: Read + Write> Session<T> {
    /// The unsaved edits, if there are any, to `resume` in the next session.
    fn unsaved(mut self) -> Vec<Unsaved> {
        if self.dirty() {
            self.waiting.push(Unsaved {
                unit: self.unit,
                active: self.active,
                flash: self.flash,
                staged: self.staged,
                customs: self.customs,
                last_led: self.last_led,
                cut: self.cut,
            });
        }
        self.waiting
    }

    /// Shows the profile and the edits of the session before, whatever the mouse runs now. The
    /// old `flash` comes along, so Save refuses if that profile was changed meanwhile.
    fn resume(&mut self, u: Unsaved) {
        if u.unit != self.unit {
            self.waiting.push(u);
            return;
        }
        // another profile's damage doesn't keep this one from being saved
        if self.active != u.active && self.shown_damaged() {
            self.read_only = None;
        }
        self.active = u.active;
        self.flash = u.flash;
        self.staged = u.staged;
        self.customs = u.customs;
        self.last_led = u.last_led;
        self.cut = u.cut;
        // edits on a damaged profile: Save would seal the damage as valid
        if self.cut.is_none() && !crc_ok(&self.flash.0) {
            let whole = self.read_sector(self.active).is_ok_and(|d| crc_ok(&d));
            self.read_only = Some(match whole {
                true => format!(
                    "profile {} was damaged and has changed on the mouse since; discard your \
                     changes to see it",
                    self.active
                ),
                false => self.damaged(self.active),
            });
        }
        self.unlit = self.unsaved_lights();
    }

    fn scene(&self, scene: &Scene) -> ScenePlan {
        let mut after = Profile(self.staged.0);
        for z in 0..ZONES {
            after.pick_led(z, scene_led(scene, z), &self.flash);
        }
        let saved = self.cut.is_none() && after.same(&self.flash);
        scene_plan(scene, self.read_only.as_deref(), saved)
    }

    /// The zones whose lighting has unsaved edits.
    fn unsaved_lights(&self) -> [bool; ZONES] {
        std::array::from_fn(|z| self.staged.led_bytes(z) != self.flash.led_bytes(z))
    }

    pub fn open(io: T, backup_root: PathBuf) -> io::Result<Self> {
        let mut h = Hidpp::new(io, DEVICE_INDEX_WIRED);
        let (firmware, unit) = read_firmware(&mut h)?;
        let d = h.call(F_ONBOARD_PROFILES, 0, &[]).map_err(hid)?;
        // Guard: only the onboard-memory layout researched in #9 (format 3, 255-byte sectors).
        if d[0] != 1 || d[1] != 3 || u16::from_be_bytes([d[7], d[8]]) as usize != SECTOR_SIZE {
            return Err(io::Error::other(format!(
                "unsupported onboard-profile layout {:02X?}",
                &d[..9]
            )));
        }
        let dpi = h.call(F_ADJUSTABLE_DPI, 1, &[0]).map_err(hid)?;
        let dpi_range = decode_dpi_range(&dpi).ok_or_else(|| io::Error::other("bad DPI list"))?;
        let rates = decode_rate_list(h.call(F_REPORT_RATE, 0, &[]).map_err(hid)?[0]);
        let mut effect_ids: [Vec<u8>; ZONES] = Default::default();
        for (z, ids) in effect_ids.iter_mut().enumerate() {
            let n = h.call(F_COLOR_LED_EFFECTS, 1, &[z as u8]).map_err(hid)?[3];
            for i in 0..n {
                let e = h.call(F_COLOR_LED_EFFECTS, 2, &[z as u8, i]).map_err(hid)?;
                ids.push(e[3]);
            }
        }
        let blank = Profile([0xFF; SECTOR_SIZE]);
        let mut s = Session {
            h,
            firmware,
            unit,
            profiles: d[3] as u16,
            gshift: d[9] & 0x03 == 2,
            macro_format: d[2],
            sector_cache: std::collections::HashMap::new(),
            sectors: d[6] as u16,
            roms: d[4] as u16,
            dpi_range,
            rates,
            effect_ids,
            dir: Vec::new(),
            active: 0,
            flash: blank.clone(),
            staged: blank,
            unlit: [false; ZONES],
            last_led: [FIRST_LED; ZONES],
            read_only: None,
            reload_pending: false,
            backup_root,
            shown_macros: Vec::new(),
            backup_dir: None,
            shown_backup: None,
            cut: None,
            cut_sectors: HashMap::new(),
            macro_note: None,
            waiting: Vec::new(),
            customs: Vec::new(),
            on_page: HashMap::new(),
            changed: None,
        };
        s.reload()?;
        Ok(s)
    }

    fn call(&mut self, feature: u16, function: u8, params: &[u8]) -> io::Result<[u8; 16]> {
        self.h.call(feature, function, params).map_err(hid)
    }

    /// Re-reads the onboard mode, the directory, the current profile and its sector; drops
    /// staged edits. A bad CRC, host mode, or no current user profile (then the last or first
    /// user profile is shown) makes the session read-only. Nothing is replaced until every
    /// read has succeeded, and a failed reload leaves the session read-only.
    fn reload(&mut self) -> io::Result<()> {
        self.read_only = Some(READ_FAILED.into());
        let host = self.call(F_ONBOARD_PROFILES, 2, &[])?[0] != 1;
        let dir = self.read_sector(0)?;
        let c = self.call(F_ONBOARD_PROFILES, 4, &[])?;
        let current = u16::from_be_bytes([c[0], c[1]]);
        let profiles = 1..=self.profiles;
        // No user profile (host mode, or a ROM profile in onboard mode): show the last (or
        // first) one, read-only, instead of failing to open.
        let in_range = profiles.contains(&current);
        let active = if in_range {
            current
        } else if profiles.contains(&self.active) {
            self.active
        } else {
            1
        };
        let flash = Profile(self.read_sector(active)?);
        // CRC reasons first: check_writable clears only the host-mode reason.
        let dir = self.whole_directory(&dir);
        self.read_only = if let Err(why) = &dir {
            Some(why.clone())
        } else if dir.as_ref().is_ok_and(|(_, cut)| *cut) {
            Some(LIST_CUT.into())
        } else if !crc_ok(&flash.0) {
            Some(self.damaged(active))
        } else if host {
            // Solaar's "Onboard Profiles: Disabled" (host mode) does this.
            Some(HOST_MODE.into())
        } else if !in_range {
            Some(NO_PROFILE.into())
        } else {
            None
        };
        self.dir = dir.map_or(Vec::new(), |(d, _)| parse_directory(&d));
        self.active = active;
        self.staged = flash.clone();
        self.flash = flash;
        self.unlit = [false; ZONES];
        self.last_led = [FIRST_LED; ZONES];
        self.cut = None;
        self.reload_pending = matches!(self.read_only.as_deref(), Some(HOST_MODE | NO_PROFILE));
        self.sector_cache.clear();
        Ok(())
    }

    /// The intact directory for the one read from the mouse, and whether our own write left that
    /// one half written; or why there is none.
    fn whole_directory(
        &mut self,
        now: &[u8; SECTOR_SIZE],
    ) -> Result<([u8; SECTOR_SIZE], bool), String> {
        if crc_ok(now) {
            self.cut_sectors.remove(&(self.unit, 0));
            return Ok((*now, false));
        }
        if self.is_cut(0, now) {
            return Ok((self.cut_sectors[&(self.unit, 0)][0], true));
        }
        Err(format!(
            "the list of profiles on the mouse is damaged (its CRC is wrong), and the app can't \
             repair it. To go on, write the profiles again with another program, such as Logitech \
             G HUB.{}",
            self.last_backup(0)
        ))
    }

    fn damaged(&self, profile: u16) -> String {
        format!(
            "profile {profile} on the mouse is damaged (its CRC is wrong), perhaps by a Save that \
             was cut off, and the app can't repair it. To go on, discard any changes and pick \
             another one under Active profile.{}",
            self.last_backup(profile)
        )
    }

    /// Whether `damaged` is why the shown profile is read-only.
    fn shown_damaged(&self) -> bool {
        let start = format!("profile {} ", self.active);
        self.read_only
            .as_ref()
            .is_some_and(|w| w.starts_with(&start))
    }

    /// `check_writable` for picking a profile, which never touches a damaged profile and
    /// repairs a directory our own write left half written (#413).
    fn check_pick(&mut self) -> io::Result<()> {
        let (onboard, _) = self.refresh_mode()?;
        match self.read_only.as_deref() {
            Some(HOST_MODE | READ_FAILED) => self.writable(),
            _ if !onboard => Err(refuse(format!("read-only: {HOST_MODE}"))),
            _ => Ok(()),
        }
    }

    /// Refuses unless writes are allowed, after rereading the onboard mode (fn2) and the
    /// current profile (fn4): another tool can switch to host mode, or the mouse can report no
    /// user profile, at any time.
    fn check_writable(&mut self) -> io::Result<()> {
        self.refresh_mode()?;
        self.writable()
    }

    /// Reads the onboard mode (fn2) and the current profile (fn4) and follows them: host mode
    /// sets the host-mode reason, onboard mode with no user profile the no-profile reason
    /// (either way a reload becomes pending), and the host-mode reason clears once onboard
    /// mode is back with a user profile. A no-profile reason clears only in `controls()`: by
    /// the pending reload, or, with staged edits, by keeping them. The bad-CRC and failed-read
    /// reasons are never touched here. Returns (onboard, current profile).
    fn refresh_mode(&mut self) -> io::Result<(bool, u16)> {
        let onboard = self.call(F_ONBOARD_PROFILES, 2, &[])?[0] == 1;
        let c = self.call(F_ONBOARD_PROFILES, 4, &[])?;
        let current = u16::from_be_bytes([c[0], c[1]]);
        let in_range = (1..=self.profiles).contains(&current);
        let reason = self.read_only.as_deref();
        if matches!(reason, None | Some(HOST_MODE) | Some(NO_PROFILE)) {
            if !onboard {
                self.read_only = Some(HOST_MODE.into());
                self.reload_pending = true;
            } else if !in_range {
                self.read_only = Some(NO_PROFILE.into());
                self.reload_pending = true;
            } else if reason == Some(HOST_MODE) {
                self.read_only = None;
            }
        }
        Ok((onboard, current))
    }

    /// `check_writable`, and refuses when the mouse runs another profile than the shown one:
    /// it was changed on the mouse since the last read (#334). For what acts on the running
    /// profile; edits and Save go to the shown profile's sector whatever the mouse runs.
    fn check_shown(&mut self) -> io::Result<()> {
        let (_, current) = self.refresh_mode()?;
        self.writable()?;
        if current != self.active {
            let first = if self.dirty() {
                format!("; save or discard profile {}'s changes first", self.active)
            } else {
                String::new()
            };
            return Err(refuse(format!(
                "the mouse changed to profile {current}, so nothing was changed{first}"
            )));
        }
        Ok(())
    }

    fn writable(&self) -> io::Result<()> {
        match &self.read_only {
            Some(why) => Err(refuse(format!("read-only: {why}"))),
            None => Ok(()),
        }
    }

    /// Unsaved edits; the CRC bytes don't count. A profile left half written isn't saved.
    pub fn dirty(&self) -> bool {
        self.cut.is_some() || !self.staged.same(&self.flash)
    }

    /// One with a wrong checksum is read again until two readings in a row agree: a memory
    /// answer names no address, so one can be another program's (#604).
    pub fn read_sector(&mut self, sector: u16) -> io::Result<[u8; SECTOR_SIZE]> {
        let mut last = self.read_sector_once(sector)?;
        for _ in 0..3 {
            if crc_ok(&last) || last.iter().all(|&b| b == 0xFF) {
                break;
            }
            let again = self.read_sector_once(sector)?;
            if std::mem::replace(&mut last, again) == again {
                break;
            }
        }
        Ok(last)
    }

    fn read_sector_once(&mut self, sector: u16) -> io::Result<[u8; SECTOR_SIZE]> {
        let mut out = [0u8; SECTOR_SIZE];
        let [sh, sl] = sector.to_be_bytes();
        let mut off = 0;
        while off < SECTOR_SIZE {
            // Reads may not start past size-16, so the last chunk overlaps the one before.
            let o = off.min(SECTOR_SIZE - 16);
            let [oh, ol] = (o as u16).to_be_bytes();
            let p = self.call(F_ONBOARD_PROFILES, 5, &[sh, sl, oh, ol])?;
            out[o..o + 16].copy_from_slice(&p);
            off += 16;
        }
        Ok(out)
    }

    /// Writes the directory or a user profile (sealed) and reads it back.
    fn write_sector(&mut self, sector: u16, data: &[u8; SECTOR_SIZE]) -> io::Result<()> {
        // Guard: the directory and the user profiles only, never ROM (0x01xx) or macro sectors.
        if sector > self.profiles {
            return Err(refuse(format!("sector {sector:#06X} is not writable")));
        }
        if !crc_ok(data) {
            return Err(refuse("sector CRC is wrong"));
        }
        self.write_raw(sector, data)
    }

    /// Macro sectors: after the user profiles, before the sector count; never ROM.
    fn is_macro_sector(&self, sector: u16) -> bool {
        sector > self.profiles && sector < self.sectors
    }

    /// Whether our own save can have left `now` in this macro sector: each byte is one that was
    /// there or was sent. Anything else is someone else's damage.
    /// FF counts too: a sector is erased to it before it's written.
    fn is_cut(&self, sector: u16, now: &[u8; SECTOR_SIZE]) -> bool {
        let known = self.cut_sectors.get(&(self.unit, sector));
        known.is_some_and(|k| {
            (0..SECTOR_SIZE).all(|i| now[i] == 0xFF || k.iter().any(|d| d[i] == now[i]))
        })
    }

    /// Writes one macro sector, sealed, over `original` (the bytes read from the mouse just
    /// before). Backs up first, and refuses if the sector changed on the mouse, in host mode,
    /// or when `original` is neither sealed nor erased, unless our own save left it so
    /// (`cut_sectors`). If the write fails it writes `original` back, an erased one as the
    /// sealed empty macro: nothing here writes a sector without a CRC (#24 caution 5), so a
    /// half-written one never goes back. If that fails too, the error says what the sector
    /// holds now, and the next save may repair it.
    /// `set_macro` calls it, after its own checks.
    pub fn write_macro_sector(
        &mut self,
        sector: u16,
        data: &[u8; SECTOR_SIZE],
        original: &[u8; SECTOR_SIZE],
    ) -> io::Result<()> {
        if !self.is_macro_sector(sector) {
            return Err(refuse(format!(
                "sector {sector:#06X} is not a macro sector"
            )));
        }
        if self.macro_format != 1 {
            return Err(refuse(format!(
                "macro format {} isn't supported",
                self.macro_format
            )));
        }
        if !crc_ok(data) {
            return Err(refuse("macro sectors are written sealed (CRC)"));
        }
        let erased = original.iter().all(|&b| b == 0xFF);
        let repair = !crc_ok(original) && !erased;
        let ours = (self.unit, sector);
        let n = sector - self.profiles; // as the page counts them
        if repair && !self.is_cut(sector, original) {
            return Err(refuse(format!(
                "Macro {n} on the mouse is damaged (its CRC is wrong); it stays as it is"
            )));
        }
        self.check_writable()?;
        self.backup_sector(sector, original)?;
        self.check_writable()?;
        if self.read_sector(sector)? != *original {
            return Err(refuse(format!("Macro {n} changed on the mouse")));
        }
        let Err(e) = self.write_raw(sector, data) else {
            return Ok(());
        };
        if repair {
            // what this try sent and left is ours too
            let left = self.read_sector(sector).ok();
            let known = self.cut_sectors.entry(ours).or_default();
            known.extend([*data].into_iter().chain(left));
            return Err(io::Error::other(format!(
                "repairing Macro {n} failed: {e}; save the macro again to retry"
            )));
        }
        let back = if erased { sealed_macro(&[]) } else { *original };
        let restore = match self.write_raw(sector, &back) {
            Ok(()) if erased => "it holds an empty macro again".to_string(),
            Ok(()) => "the old contents were written back".to_string(),
            Err(r) => {
                // the next scan forgets it if the sector turns out whole
                let left = self.read_sector(sector);
                let mut known = vec![*original, back, *data];
                known.extend(left.as_ref().ok());
                self.cut_sectors.insert(ours, known);
                let failed = |now| {
                    format!(
                        "writing the old contents back failed too ({r}); it holds {now} now; a \
                         backup is in {}",
                        self.backup_root.display()
                    )
                };
                match left {
                    Ok(d) if d == *original => "it holds its old contents".to_string(),
                    Ok(d) if d == back => failed("an empty macro"),
                    Ok(_) => failed("something else"),
                    Err(_) => failed("something unreadable"),
                }
            }
        };
        // first: the banner of a small window cuts a long text at its end
        Err(io::Error::other(format!(
            "Your changes are still on this page: press Save macro again.\nWriting Macro {n} \
             failed: {e}; {restore}"
        )))
    }

    /// The only function that sends flash writes: memoryAddrWrite, 16 memoryWrite frames,
    /// memoryWriteEnd, then a read-back. Callers do the guarding.
    fn write_raw(&mut self, sector: u16, data: &[u8; SECTOR_SIZE]) -> io::Result<()> {
        self.sector_cache.clear();
        let [sh, sl] = sector.to_be_bytes();
        let [nh, nl] = (SECTOR_SIZE as u16).to_be_bytes();
        self.call(F_ONBOARD_PROFILES, 6, &[sh, sl, 0, 0, nh, nl])?;
        // 16 frames of 16 bytes; the last carries the final 15 bytes plus one 0x00 pad.
        for o in (0..SECTOR_SIZE).step_by(16) {
            let mut chunk = [0u8; 16];
            let n = (SECTOR_SIZE - o).min(16);
            chunk[..n].copy_from_slice(&data[o..o + n]);
            self.call(F_ONBOARD_PROFILES, 7, &chunk)?;
        }
        self.call(F_ONBOARD_PROFILES, 8, &[])?;
        if self.read_sector(sector)? != *data {
            return Err(io::Error::other(format!(
                "sector {sector:#06X} read back differently"
            )));
        }
        self.on_page.insert(sector, *data);
        Ok(())
    }

    /// Where the newest intact copy of `sector` from this mouse is, for the end of a text: in a
    /// folder `backup` made, in this run of the app or an earlier one. Without one, the newest
    /// that can't be told from another G502's: an older app didn't record the mouse, and a unit
    /// id of zeros tells nothing (#402). The copy may be in a later file (`backup_sector`).
    fn last_backup(&self, sector: u16) -> String {
        let made = |p: &PathBuf| -> Option<u64> {
            let name = p.file_name()?.to_str()?;
            name.strip_prefix("g502-")?.rsplit('-').next()?.parse().ok()
        };
        let copy = format!("sector-{sector:04X}");
        let intact = |p: &PathBuf| {
            std::fs::read_dir(p).is_ok_and(|mut files| {
                files.any(|f| {
                    f.is_ok_and(|f| {
                        f.file_name().to_string_lossy().starts_with(&copy)
                            && std::fs::read(f.path()).is_ok_and(|d| crc_ok(&d))
                    })
                })
            })
        };
        // whether it's surely this mouse's; `None` for another one's
        let mine = |p: &PathBuf| match std::fs::read(p.join(UNIT_FILE)) {
            Ok(unit) if unit.len() == self.unit.len() => {
                (unit == self.unit).then_some(self.unit != [0; 4])
            }
            _ => Some(false),
        };
        let dirs = std::fs::read_dir(&self.backup_root).into_iter().flatten();
        let best = dirs
            .filter_map(|d| Some(d.ok()?.path()))
            .filter(intact)
            .filter_map(|p| Some((mine(&p)?, made(&p), p)))
            .max();
        match best {
            Some((true, _, dir)) => format!(" A backup is in {}", dir.display()),
            Some((false, _, dir)) => format!(
                " A backup, which may be from another G502, is in {}",
                dir.display()
            ),
            None => String::new(),
        }
    }

    /// Saves every user and ROM sector to disk once per session, before the first write.
    fn backup(&mut self) -> io::Result<()> {
        if self.backup_dir.is_some() {
            return Ok(());
        }
        let mut secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let fw: String = self
            .firmware
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let named = |secs| self.backup_root.join(format!("g502-{fw}-{secs}"));
        while named(secs).exists() {
            secs += 1; // never over an earlier backup
        }
        let dir = named(secs);
        let sectors: Vec<u16> = (0..self.sectors.max(self.profiles + 1))
            .chain(ROM_BASE..=ROM_BASE + self.roms)
            .collect();
        let mut data = Vec::with_capacity(sectors.len());
        for s in sectors {
            data.push((s, self.read_sector(s)?));
        }
        let files = data
            .iter()
            .map(|(s, d)| (format!("sector-{s:04X}.bin"), &d[..]));
        let files = files.chain([(UNIT_FILE.to_string(), &self.unit[..])]);
        write_backup(&dir, files).map_err(|e| {
            io::Error::other(format!(
                "backing up the mouse to {} failed ({e}); nothing was written",
                dir.display()
            ))
        })?;
        self.shown_backup = Some(dir.clone());
        self.backup_dir = Some(dir);
        Ok(())
    }

    /// `backup`, and makes sure it holds what a write is about to replace: the session's backup
    /// may be older than that (#365, #410). A newer one goes into a file of its own beside it.
    fn backup_sector(&mut self, sector: u16, original: &[u8; SECTOR_SIZE]) -> io::Result<()> {
        self.backup()?;
        let dir = self.backup_dir.clone().unwrap_or_default();
        let mut file = format!("sector-{sector:04X}.bin");
        let mut n = 1;
        while dir.join(&file).exists() {
            if std::fs::read(dir.join(&file)).is_ok_and(|d| d == original) {
                return Ok(());
            }
            n += 1;
            file = format!("sector-{sector:04X}-{n}.bin");
        }
        write_backup(&dir, [(&file, original)]).map_err(|e| {
            io::Error::other(format!(
                "backing up to {} failed ({e}); nothing was written",
                dir.join(&file).display()
            ))
        })
    }

    /// Only what changed is checked, so whatever another tool left in a profile (an all-zero
    /// button, a macro pointer of its own, an odd report rate) never blocks saving other edits.
    fn validate(&self, p: &Profile) -> io::Result<()> {
        let old = &self.flash;
        let left = Binding::Mouse(0x01);
        if p.binding(0) != left && p.binding(0) != old.binding(0) {
            return Err(refuse("left click must stay bound to left click"));
        }
        // another tool may have put it on another button (#579)
        let has_left = |p: &Profile| (0..BUTTONS).any(|i| p.binding(i) == left);
        if has_left(old) && !has_left(p) {
            return Err(refuse("one button must stay bound to left click"));
        }
        for i in 0..16 {
            for (now, saved) in [
                (p.binding(i), self.flash.binding(i)),
                (p.gshift_binding(i), self.flash.gshift_binding(i)),
            ] {
                if now == saved {
                    continue;
                }
                let problem = match now {
                    Binding::Raw(_) => Some("a binding the app can't set".to_string()),
                    Binding::Macro { sector, .. } if !self.is_macro_sector(sector as u16) => {
                        Some(format!("sector {sector}, outside the macro sectors"))
                    }
                    _ => None,
                };
                if let Some(what) = problem {
                    return Err(refuse(format!("button {} would get {what}", i + 1)));
                }
            }
            if !self.gshift && p.gshift_binding(i) != self.flash.gshift_binding(i) {
                return Err(refuse("this mouse has no G-Shift bank"));
            }
        }
        let (min, max, step) = self.dpi_range;
        for i in 0..DPI_LEVELS {
            let d = p.dpi(i);
            if d != old.dpi(i) && d != 0 && (d < min || d > max || !(d - min).is_multiple_of(step))
            {
                return Err(refuse(format!("DPI level {} is out of range: {d}", i + 1)));
            }
        }
        let level = |p: &Profile, i: u8| {
            let i = i as usize;
            (i, if i < DPI_LEVELS { p.dpi(i) } else { 0 })
        };
        for (now, saved) in [
            (p.default_dpi_index(), old.default_dpi_index()),
            (p.shift_dpi_index(), old.shift_dpi_index()),
        ] {
            let (i, dpi) = level(p, now);
            if dpi == 0 && (i, dpi) != level(old, saved) {
                return Err(refuse(format!(
                    "DPI level {} is off, so it can't be the default or sniper level",
                    i + 1
                )));
            }
        }
        let rate = p.report_interval_ms();
        if rate != old.report_interval_ms() && !self.rates.contains(&rate) {
            return Err(refuse("unsupported report rate"));
        }
        Ok(())
    }

    /// Writes `new` over `original`; if that fails, writes `original` back and reports both.
    fn write_or_restore(
        &mut self,
        sector: u16,
        new: &[u8; SECTOR_SIZE],
        original: &[u8; SECTOR_SIZE],
        what: &str,
    ) -> io::Result<()> {
        let Err(e) = self.write_sector(sector, new) else {
            return Ok(());
        };
        let restore = match self.write_sector(sector, original) {
            Ok(()) => {
                // the mouse read its profile again, with the saved lights
                self.unlit = self.unsaved_lights();
                "the old contents were written back".to_string()
            }
            Err(r) => {
                // taken, so the repair makes a new backup before it writes
                let backup = self.backup_dir.take().unwrap_or(self.backup_root.clone());
                // of the list: a repair that fails has only the broken one in its own folder
                let shown = match sector {
                    0 => self.last_backup(0),
                    _ => format!(" A backup is in {}", backup.display()),
                };
                if sector == self.active {
                    self.cut = Some(Cut {
                        unit: self.unit,
                        dir: self.dir.clone(),
                        backup,
                        stuck: false,
                    });
                } else {
                    let left = self.read_sector(sector).ok();
                    let known = self.cut_sectors.entry((self.unit, sector)).or_default();
                    known.insert(0, *original);
                    known.extend([*new].into_iter().chain(left));
                }
                format!("writing the old contents back failed too ({r}).{shown}")
            }
        };
        Err(io::Error::other(format!("{what} failed: {e}; {restore}")))
    }

    /// Refuses if the active profile on the mouse differs from what we read (another tool
    /// wrote it, or a read went wrong).
    fn check_unchanged(&mut self) -> io::Result<()> {
        if self.read_sector(self.active)? != self.flash.0 {
            return Err(refuse(
                "the profile changed on the mouse; discard the changes to reload it",
            ));
        }
        Ok(())
    }

    /// Finds out what a Save that was cut off left on the mouse. `cut` stays only while the
    /// profile is broken, on the same mouse with the same directory; if all of the Save got
    /// through, it's saved.
    fn settle(&mut self) -> io::Result<()> {
        let Some(cut) = self.cut.clone() else {
            return Ok(());
        };
        let now = self.read_sector(self.active)?;
        let dir = self.read_sector(0)?;
        let same = self.unit == cut.unit && crc_ok(&dir) && parse_directory(&dir) == cut.dir;
        if !crc_ok(&now) && same {
            return Ok(());
        }
        self.cut = None;
        if !crc_ok(&now) {
            self.read_only = Some(self.damaged(self.active)); // never "Saved" over that
            return Ok(());
        }
        if self.shown_damaged() && crc_ok(&dir) {
            self.read_only = None; // it's whole again
        }
        if now == self.staged.sealed() {
            self.on_page.insert(self.active, now);
            self.flash = Profile(now);
            self.staged = self.flash.clone();
            self.unlit = [false; ZONES];
        }
        Ok(())
    }

    /// Writes the whole profile over the one our Save left half written, whatever profile the
    /// mouse runs: with a broken one it may run none. The broken contents are backed up first,
    /// and never written back.
    fn repair(&mut self) -> io::Result<()> {
        self.check_repair()?;
        self.backup()?;
        self.check_repair()?;
        // both again right before writing, as in `save`
        if !self.refresh_mode()?.0 {
            return Err(refuse(format!("read-only: {HOST_MODE}")));
        }
        self.settle()?;
        if self.cut.is_none() {
            self.changed = self.changed.max(Some(Changed::Contents));
            return Err(refuse(
                "the mouse changed meanwhile, so nothing was written; look at the page again",
            ));
        }
        // what gets overwritten must be in the backup
        let dir = self.backup_dir.clone().unwrap_or_default();
        let kept = std::fs::read(dir.join(format!("sector-{:04X}.bin", self.active)))?;
        if self.read_sector(self.active)?[..] != kept[..] {
            self.backup_dir = None; // the next try makes a new one
            self.changed = self.changed.max(Some(Changed::Contents));
            return Err(refuse(
                "the profile changed on the mouse meanwhile, so nothing was written; save again",
            ));
        }
        let data = self.staged.sealed();
        self.write_sector(self.active, &data).map_err(|e| {
            // the next try backs up what this one left
            self.backup_dir = None;
            io::Error::other(format!(
                "repairing profile {} failed: {e}; your changes are kept, so you can save again or discard them",
                self.active
            ))
        })?;
        // written and read back: a failed reload is retried by the next read
        let _ = self.reload();
        Ok(())
    }

    /// The staged profile's own checks before a repair. A refusal here can't be solved by
    /// saving again, so it says the way on.
    fn check_repair(&mut self) -> io::Result<()> {
        let checked = self.validate(&self.staged);
        let checked = checked.and_then(|()| self.check_new_macro_bindings());
        checked.map_err(|e| match is_refusal(&e) {
            true => refuse(format!(
                "{e}. Profile {} isn't repaired yet: give the button that runs the macro \
                 another action, or discard the changes",
                self.active
            )),
            false => e,
        })
    }

    fn stuck(&mut self) {
        if let Some(cut) = &mut self.cut {
            cut.stuck = true;
        }
    }

    /// Why nothing but Save works while the profile is half written on the mouse, except another
    /// action for a button that runs a macro, and Discard once a repair is stuck.
    fn save_first(&self) -> Option<String> {
        let give_up = match self.cut.as_ref()?.stuck {
            true => "discard them",
            false => "quit the app",
        };
        Some(format!(
            "save first: profile {} is incomplete on the mouse, and this page has its only \
             complete copy with your changes. To give them up, {give_up}",
            self.active
        ))
    }

    /// The kept changes of another G502 that Discard would drop next, if only they can repair
    /// its profile. This mouse's own edits go first, and alone.
    fn next_repair(&self) -> Option<usize> {
        match self.dirty() {
            true => None,
            false => self.waiting.iter().position(|w| w.cut.is_some()),
        }
    }

    fn discard_control(&self) -> Control {
        let control = |id| Control::new(id, "Discard changes", Kind::Action).group("Profile");
        // An id of its own, so a second press of Discard doesn't stand for the answer (#581).
        if let Some(w) = self.next_repair().map(|i| &self.waiting[i])
            && let Some(cut) = &w.cut
        {
            return control("discard_other").confirm(&format!(
                "This drops the unsaved changes for the G502 that was connected before. Profile \
                 {} is incomplete on that mouse, and only these changes can repair it. A backup \
                 from before is in {}",
                w.active,
                cut.backup.display()
            ));
        }
        let c = Control {
            // always on: with nothing unsaved it's the way back to the saved lighting (#866), and
            // out of a read-only state ("discard to try again")
            ..control("discard").help(
                "Also shows the saved lighting again if the mouse still shows an unsaved look, for \
                 example after a restart of the app.",
            )
        };
        match &self.cut {
            Some(cut) if cut.stuck => c.confirm(&format!(
                "Profile {} stays damaged on the mouse, and your changes are lost. A backup from \
                 before is in {}",
                self.active,
                cut.backup.display()
            )),
            _ => c.unavailable(self.save_first().as_deref()),
        }
    }

    /// Writes the staged edits to the active profile's sector.
    pub fn save(&mut self) -> io::Result<()> {
        self.settle()?;
        if self.cut.is_some() {
            // whatever stopped it, Discard opens: nobody is trapped
            return self.repair().inspect_err(|_| self.stuck());
        }
        if !self.waiting.is_empty() && !self.dirty() {
            return Err(refuse(KEPT_FOR_OTHER));
        }
        if !self.dirty() {
            return Ok(());
        }
        self.check_writable()?;
        self.validate(&self.staged)?;
        // A new macro binding must run a macro written and readable now: rescanned, in case
        // the slot changed after the binding was staged.
        self.check_new_macro_bindings()?;
        self.check_unchanged()?;
        // `flash` is what gets replaced: checked against the mouse again below
        let original = self.flash.0;
        self.backup_sector(self.active, &original)?;
        // The slots again after the backup, then the mode and the profile right before
        // writing (the backup and the rescan take ~290 and ~256 reads), to keep the window
        // for another tool small.
        self.check_new_macro_bindings()?;
        // If this Save breaks off, `settle` knows the mouse by its list, which another tool may
        // have changed since (#1137). A damaged list stops no Save.
        let dir = self.read_sector(0)?;
        if crc_ok(&dir) {
            self.dir = parse_directory(&dir);
        }
        self.check_writable()?;
        self.check_unchanged()?;
        let data = self.staged.sealed();
        if let Err(e) = self.write_or_restore(self.active, &data, &original, "Saving the profile") {
            // `cut`: the write-back failed too, so only a look tells whether the old one is whole
            let whole = self.cut.is_none()
                || self
                    .read_sector(self.active)
                    .is_ok_and(|now| now == original);
            return Err(match whole {
                // first: the banner of a small window cuts a long text at its end
                true => io::Error::other(format!(
                    "Your changes are still on this page: press Save to mouse again.\n{e}"
                )),
                false => e, // the Status says what to do
            });
        }
        self.flash = Profile(data);
        self.staged = self.flash.clone();
        self.unlit = [false; ZONES];
        // The firmware reloads the active profile after a write and keeps the current DPI
        // level (live test live_save_active_profile), so no reselect is needed.
        Ok(())
    }

    /// Makes `sector` the active profile, enabling it in the directory if needed.
    pub fn select_profile(&mut self, sector: u16) -> io::Result<()> {
        self.check_pick()?;
        if self.dirty() {
            // Save is off then
            return Err(refuse(match self.read_only {
                Some(_) => "discard the changes first",
                None => "save or discard the changes first",
            }));
        }
        if !(1..=self.profiles).contains(&sector) {
            return Err(refuse(format!("no profile {sector}")));
        }
        // Decide from the directory on the mouse, not the cached one.
        let now = self.read_sector(0)?;
        let damaged = |why| refuse(format!("read-only: {why}"));
        let (whole, cut) = self.whole_directory(&now).map_err(damaged)?;
        // the app can't turn a profile off again
        if !crc_ok(&self.read_sector(sector)?) {
            return Err(refuse(format!(
                "profile {sector} on the mouse is empty or damaged, so it wasn't picked; pick \
                 another one"
            )));
        }
        if cut || !parse_directory(&whole).contains(&(sector, true)) {
            // Back up first, then read the directory again and recheck the mode right
            // before the write, so another tool's change during the backup isn't lost.
            self.backup()?;
            self.check_pick()?;
            let now = self.read_sector(0)?;
            let (whole, _) = self.whole_directory(&now).map_err(damaged)?;
            let mut dir = whole;
            enable_in_directory(&mut dir, sector)?;
            // Another tool may have enabled it during the backup.
            if dir != now {
                self.backup_sector(0, &now)?;
                self.check_pick()?;
                if self.read_sector(0)? != now {
                    return Err(refuse(
                        "the list of profiles changed on the mouse meanwhile, so nothing was \
                         written; pick again",
                    ));
                }
                let written = self.write_or_restore(0, &dir, &whole, "Turning the profile on");
                if let Err(e) = written {
                    let _ = self.reload(); // shows what the mouse holds now
                    return Err(match self.read_only {
                        // first, as in `save`
                        None => io::Error::other(format!(
                            "Nothing on the mouse was damaged: pick the profile again.\n{e}"
                        )),
                        Some(_) => e, // the Status says what to do
                    });
                }
            }
        }
        let [h, l] = sector.to_be_bytes();
        let switched = self.call(F_ONBOARD_PROFILES, 3, &[h, l]);
        // also when the mouse refused: the list may be a new one
        let shown = self.reload();
        switched.and(shown)
    }

    /// The factory profile in the mouse's ROM.
    fn factory_profile(&mut self) -> io::Result<Profile> {
        let rom = parse_directory(&self.cached_sector(ROM_BASE)?);
        match rom.first() {
            Some(&(sector, _)) if (ROM_BASE..=ROM_BASE + self.roms).contains(&sector) => {
                Ok(Profile(self.cached_sector(sector)?))
            }
            _ => Err(refuse(
                "the mouse shows no factory settings the app can read",
            )),
        }
    }

    /// Stages the ROM factory profile into the active profile; Save writes it.
    pub fn stage_factory(&mut self) -> io::Result<()> {
        self.staged = self.factory_profile()?;
        self.last_led = [FIRST_LED; ZONES];
        Ok(())
    }

    /// Sends a zone's staged effect to the LEDs (RAM only, persistence 0).
    fn send_staged_led(&mut self, zone: usize) -> io::Result<()> {
        match zone_effect_params(
            &self.staged.led_bytes(zone),
            zone as u8,
            &self.effect_ids[zone],
        ) {
            Some(p) => {
                self.call(F_COLOR_LED_EFFECTS, 3, &p)?;
                self.unlit[zone] = false;
                Ok(())
            }
            None => Err(io::Error::other(format!(
                "zone {zone} has an effect this mouse lacks"
            ))),
        }
    }

    /// True when it's fine to drive the LEDs: writable and on the shown profile, with the mode
    /// read just now. In host mode another tool owns the lighting, and a bad-CRC profile's LED
    /// bytes can't be trusted.
    fn may_drive_leds(&mut self) -> bool {
        self.check_shown().is_ok()
    }

    /// Shows a zone's staged effect right away, without touching flash (best effort;
    /// staging works either way).
    fn preview_led(&mut self, zone: usize) {
        if self.may_drive_leds() {
            let _ = self.send_staged_led(zone);
        }
    }

    /// Re-sends every zone's staged effect. Reselecting the active profile doesn't bring
    /// its LEDs back after a preview (live logo check, #32), so Discard and Save use this.
    fn show_staged_leds(&mut self) {
        if self.may_drive_leds() {
            for zone in 0..ZONES {
                let _ = self.send_staged_led(zone);
            }
        }
    }

    // ---- KeyMap and Macros (#41, #24): the button banks as key maps, and the macro slots.

    /// The macro slots: one macro per macro sector, at offset 0.
    fn macro_slot_sectors(&self) -> std::ops::Range<u16> {
        self.profiles + 1..self.sectors
    }

    /// What KeyMap option `n` stands for: a binding to write, or a custom word read from the
    /// mouse (which can only stay where it is). Not `OWN_FUNCTION`, which each button has its own.
    fn option_target(&self, n: usize) -> Option<Result<Binding, [u8; 4]>> {
        let named = actions();
        let slots = self.macro_slot_sectors();
        if let Some((_, b)) = named.get(n) {
            return Some(Ok(*b));
        }
        let n = n.checked_sub(actions_names().len())?;
        if n < slots.len() {
            let sector = (slots.start as usize + n) as u8;
            return Some(Ok(Binding::Macro { sector, address: 0 }));
        }
        self.customs.get(n - slots.len()).copied().map(Err)
    }

    /// The KeyMap action of a binding word, appending it to the customs if it has no name.
    fn binding_action(&mut self, word: [u8; 4]) -> Action {
        let b = Binding::decode(&word);
        let slots = self.macro_slot_sectors();
        if let Some(i) = actions().iter().position(|(_, x)| *x == b) {
            return Action::Named(i);
        }
        let named = actions_names().len();
        if let Binding::Macro { sector, address: 0 } = b
            && slots.contains(&(sector as u16))
        {
            return Action::Named(named + (sector as u16 - slots.start) as usize);
        }
        if let Some(u) = binding_usages(b) {
            return Action::Keys(u);
        }
        let i = match self.customs.iter().position(|x| *x == word) {
            Some(i) => i,
            None => {
                self.customs.push(word);
                self.customs.len() - 1
            }
        };
        Action::Named(named + slots.len() + i)
    }

    /// The KeyMap of one bank (`gshift`: the G-Shift bank) from the staged profile.
    pub fn key_map(&mut self, gshift: bool) -> Kind {
        let words: Vec<[u8; 4]> = (0..BUTTONS)
            .map(|i| self.staged.binding_word(i, gshift))
            .collect();
        let actions = words
            .into_iter()
            .map(|w| Some(self.binding_action(w)))
            .collect();
        let mut options: Vec<String> = actions_names();
        options.extend((1..=self.macro_slot_sectors().len()).map(|n| format!("Macro {n}")));
        options.extend(
            self.customs
                .iter()
                .map(|[a, c, d, e]| format!("Custom {a:02X} {c:02X} {d:02X} {e:02X}")),
        );
        let keys = BUTTON_NAMES
            .iter()
            .enumerate()
            .map(|(i, name)| Key {
                label: name.to_string(),
                // Wide keys, so labels such as "Wheel tilt left" or a chord fit (rgbgui-9e).
                x: 0.0,
                y: i as f32,
                w: 4.0,
                h: 1.0,
                led_index: 0,
            })
            .collect();
        Kind::KeyMap {
            keys,
            actions,
            options,
            max_keys: 9,
        }
    }

    /// Applies a KeyMap action to button `i` of one bank (staged; Save writes it).
    pub fn set_action(&mut self, gshift: bool, i: usize, action: &Action) -> io::Result<()> {
        if gshift && !self.gshift {
            return Err(refuse("this mouse has no G-Shift bank"));
        }
        if i >= BUTTONS {
            return Err(refuse(format!("no button {i}")));
        }
        let current = if gshift {
            self.staged.gshift_binding(i)
        } else {
            self.staged.binding(i)
        };
        // while a repair waits, only a macro that stops it can be replaced
        if !matches!(current, Binding::Macro { .. })
            && let Some(why) = self.save_first()
        {
            return Err(refuse(why));
        }
        // what the button has on the mouse can always come back, whatever it is (#821)
        let saved = if gshift {
            self.flash.gshift_binding(i)
        } else {
            self.flash.binding(i)
        };
        let word = self.flash.binding_word(i, gshift);
        let binding = match action {
            Action::Keys(usages) => usages_binding(usages).ok_or_else(|| {
                refuse("this mouse binds one key with modifiers, or one media key")
            })?,
            Action::Named(n) => match self.option_target(*n) {
                None if *n == actions().len() => {
                    Binding::decode(&self.factory_profile()?.binding_word(i, gshift))
                }
                Some(Ok(b @ Binding::Macro { sector, .. })) => {
                    // Re-applying the binding a button has is a no-op (#24 caution 2).
                    if b == current {
                        return Ok(());
                    }
                    if b != saved {
                        let n = (sector as u16 - self.macro_slot_sectors().start) as usize;
                        let macros = self.macro_slots()?;
                        self.check_macro_slot(&macros, n)?;
                    }
                    b
                }
                Some(Ok(b)) => b,
                // A custom word can only stay where it is: nothing to write.
                Some(Err(word)) if word == self.staged.binding_word(i, gshift) => return Ok(()),
                Some(Err(custom)) if custom == word => saved,
                Some(Err(_)) => {
                    return Err(refuse(
                        "another program set this action, and it can only stay on its own button; \
                         pick another one",
                    ));
                }
                None => return Err(refuse(format!("no option {n}"))),
            },
        };
        // byte for byte: the app can't name every byte of an action. Not G-Shift: picking it
        // again repairs one that doesn't work
        let binding = match binding == saved && binding != G_SHIFT {
            true => Binding::Raw(word),
            false => binding,
        };
        if !gshift && i == 0 && ![Binding::Mouse(0x01), Binding::Raw(word)].contains(&binding) {
            return Err(refuse("left click must stay bound to left click"));
        }
        if gshift {
            self.staged.set_gshift_binding(i, binding);
        } else {
            self.staged.set_binding(i, binding);
        }
        Ok(())
    }

    /// A sector for the macro scan, read once until the next reload or write.
    fn cached_sector(&mut self, sector: u16) -> io::Result<[u8; SECTOR_SIZE]> {
        if let Some(d) = self.sector_cache.get(&sector) {
            return Ok(*d);
        }
        let d = self.read_sector(sector)?;
        self.sector_cache.insert(sector, d);
        Ok(d)
    }

    /// The Macros control: one slot per macro sector, its macro at offset 0. A slot shows
    /// its steps only when its sector is CRC-valid (or erased) and holds nothing but that
    /// macro: a sector that a cleanly ending walk jumps into, or that a binding into the
    /// slots points into past offset 0 and reads cleanly from, is `steps: None` and kept as
    /// it is, as is anything the model can't show; a failing walk a button can fire makes
    /// every slot `None` (#24 caution 3). `bound` counts bindings a button can fire, in
    /// every profile, both banks.
    pub fn macros_kind(&mut self) -> io::Result<Kind> {
        let slots = self.macro_slot_sectors();
        // Macro starts from every profile's bindings, with whether a button can fire them (a
        // slot past the mouse's buttons can't, nor a G-Shift bank on a mouse without one).
        // Only starts inside the macro slots are walked; any other macro word stays as it is.
        let mut starts: Vec<(u16, u16, bool)> = Vec::new();
        let mut profiles: Vec<Profile> = vec![self.staged.clone()];
        for sector in 1..=self.profiles {
            profiles.push(Profile(self.cached_sector(sector)?));
        }
        for p in &profiles {
            for i in 0..16 {
                for gshift in [false, true] {
                    if let Binding::Macro { sector, address } =
                        Binding::decode(&p.binding_word(i, gshift))
                        && slots.contains(&(sector as u16))
                    {
                        let fires = i < BUTTONS && (!gshift || self.gshift);
                        starts.push((sector as u16, address, fires));
                    }
                }
            }
        }
        let starts_at = |sector: u16| starts.iter().any(|&(s, a, _)| s == sector && a == 0);
        let mut data = std::collections::HashMap::new();
        for sector in slots.clone() {
            data.insert(sector, self.cached_sector(sector)?);
        }
        let usable = |d: &[u8; SECTOR_SIZE]| crc_ok(d) || d.iter().all(|&b| b == 0xFF);
        // A slot our own save left half written stands in as an empty macro (#391): what it held
        // was whole and is being replaced by a macro of one sector, so no walk goes on from it.
        self.macro_note = None;
        for (n, sector) in slots.clone().enumerate() {
            let cut = (self.unit, sector);
            if usable(&data[&sector]) {
                self.cut_sectors.remove(&cut);
                continue;
            }
            let ours = self.is_cut(sector, &data[&sector]);
            if ours {
                data.insert(sector, sealed_macro(&[]));
            }
            let what = match ours {
                true => format!(
                    "The last save of Macro {0} was cut off, so it's incomplete on the mouse. \
                     Save Macro {0} again to repair it.",
                    n + 1
                ),
                false => format!(
                    "Macro {} on the mouse is damaged (its CRC is wrong), and the app can't \
                     repair it. It leaves all macros as they are, because the damaged one may \
                     be part of another. To go on, write the macros again with another program, \
                     such as Logitech G HUB.",
                    n + 1
                ),
            };
            let backup = self.last_backup(sector);
            // one that stops every slot comes first
            if self.macro_note.is_none() || !ours {
                self.macro_note = Some((what + &backup, ours));
            }
        }
        let sector_bytes = |s: u16| data.get(&s).filter(|d| usable(d)).copied();
        // Sectors holding part of some other macro: a jump target, or a start past offset 0.
        let mut shared = HashSet::new();
        // Walks that don't reach a clean End (an unknown op, a bad CRC, a jump loop) may hide
        // where some macro continues (#24 caution 3): (sector, the scan's own slot walk).
        let mut failed = Vec::new();
        let walks = (starts.iter().map(|&(s, a, fires)| (s, a, Some(fires))))
            .chain(slots.clone().map(|s| (s, 0, None)));
        for (sector, address, fires) in walks {
            let mut seen = Vec::new();
            let ok = decode_macro(
                |s| {
                    seen.push(s);
                    sector_bytes(s)
                },
                sector,
                address as usize,
            )
            .is_ok();
            match fires {
                _ if ok => {}
                Some(false) => {} // no button can run it
                Some(true) => failed.push((sector, false)),
                None => failed.push((sector, true)),
            }
            // Only a walk that reached a clean End says where a macro goes, so only those mark
            // sectors shared; a failed walk can't vouch for another (a 6-7 loop locks too). A
            // walk from offset 0 owns its start sector, revisits included.
            if ok {
                shared.extend(seen.into_iter().filter(|&s| !(address == 0 && s == sector)));
            }
        }
        // Only the scan's own walk of a slot may fail, when another walk continues into that
        // slot and no binding starts there: its offset 0 isn't a macro start. Any other
        // failure turns every slot unreadable.
        let clean = failed.iter().all(|&(sector, slot_walk)| {
            slot_walk && shared.contains(&sector) && !starts_at(sector)
        });
        let body = SECTOR_SIZE - 2;
        let macros: Vec<Macro> = slots
            .clone()
            .enumerate()
            .map(|(n, sector)| {
                let readable = clean
                    && self.macro_format == 1
                    && data.get(&sector).is_some_and(usable)
                    && !shared.contains(&sector);
                let steps = readable
                    .then(|| decode_macro(sector_bytes, sector, 0).ok())
                    .flatten()
                    .and_then(|ops| ops_to_steps(&ops));
                Macro {
                    name: format!("Macro {}", n + 1),
                    repeat: None,
                    steps,
                    bound: starts
                        .iter()
                        .any(|&(s, a, fires)| s == sector && a == 0 && fires),
                }
            })
            .collect();
        let readable = macros.iter().any(|m| m.steps.is_some());
        Ok(Kind::Macros {
            macros,
            steps: MACRO_STEPS.to_vec(),
            buttons: 5,
            max_bytes: body,
            // a sector for each slot, so none takes room from another (#580)
            max_total: if readable { usize::MAX } else { 0 },
            keeps_unread: true, // see `set_macro`
            keeps_bound: true,
            size: MacroSize(macro_size),
        })
    }

    /// Notes whether something else changed what the page is about to show (`take_changed`):
    /// the shown profile or a macro sector, against what a page showed or this app wrote last.
    /// Reads nothing. A sector no page showed yet is no change; one our own write left half
    /// written is, so nothing that waits is saved before the page tells it.
    fn compare_with_page(&mut self) {
        let macros = self.macro_slot_sectors();
        let scanned = macros.filter_map(|s| Some((s, *self.sector_cache.get(&s)?)));
        for (sector, now) in scanned
            .chain([(self.active, self.flash.0)])
            .collect::<Vec<_>>()
        {
            if self
                .on_page
                .insert(sector, now)
                .is_some_and(|old| old != now)
            {
                self.changed = self.changed.max(Some(Changed::Contents));
            }
        }
    }

    /// The macro slots, scanned from the mouse now (the scan cache cleared first).
    fn macro_slots(&mut self) -> io::Result<Vec<Macro>> {
        self.sector_cache.clear();
        match self.macros_kind()? {
            Kind::Macros { macros, .. } => Ok(macros),
            _ => unreachable!("macros_kind returns Macros"),
        }
    }

    /// A button may run only a slot that holds a macro the app can read and that isn't empty:
    /// an erased slot has no CRC, and an empty one does nothing (#222 review).
    fn check_macro_slot(&self, macros: &[Macro], n: usize) -> io::Result<()> {
        let m = &macros[n];
        match m.steps.as_deref() {
            // someone else's damage stops every slot, whole or not (#580)
            None if let Some((note, false)) = &self.macro_note => Err(refuse(note.clone())),
            None if macros.iter().all(|m| m.steps.is_none()) => Err(refuse(
                "at least one macro on the mouse has bytes the app can't read, so it can't tell \
                 which macros are whole; no button can be set to one",
            )),
            None => Err(refuse(format!(
                "{} holds bytes the app can't read; pick another",
                m.name
            ))),
            Some([]) => Err(refuse(format!(
                "{} is empty; write the macro first",
                m.name
            ))),
            Some(_) => Ok(()),
        }
    }

    /// A new macro binding must run a macro written and readable now: rescanned, in case the
    /// slot changed after the binding was staged. Save checks before and after its backup.
    fn check_new_macro_bindings(&mut self) -> io::Result<()> {
        let new = self.new_macro_bindings();
        if !new.is_empty() {
            let macros = self.macro_slots()?;
            for n in new {
                self.check_macro_slot(&macros, n)?;
            }
        }
        Ok(())
    }

    /// The macro bindings the staged profile adds or changes, as macro slot indices.
    fn new_macro_bindings(&self) -> Vec<usize> {
        let slots = self.macro_slot_sectors();
        let mut v = Vec::new();
        for i in 0..BUTTONS {
            for gshift in [false, true] {
                let b = |p: &Profile| {
                    if gshift {
                        p.gshift_binding(i)
                    } else {
                        p.binding(i)
                    }
                };
                if let Binding::Macro { sector, address: 0 } = b(&self.staged)
                    && b(&self.staged) != b(&self.flash)
                    && slots.contains(&(sector as u16))
                {
                    v.push((sector as u16 - slots.start) as usize);
                }
            }
        }
        v
    }

    /// Replaces macro slot `i` (its sector, at offset 0) right away, like the other devices'
    /// macro editors; bindings to it stay staged until Save. Refused, before anything is
    /// written, for a mouse button left pressed (`held_button`), a macro over one sector, or a
    /// slot the app can't read (#24 caution 1). An unchanged macro, compared as steps
    /// (caution 4), writes nothing. An empty macro is written as a sealed End.
    pub fn set_macro(&mut self, i: usize, m: &Macro) -> io::Result<()> {
        let sector = self
            .macro_slot_sectors()
            .nth(i)
            .ok_or_else(|| refuse(format!("no macro slot {}", i + 1)))?;
        let steps = m
            .steps
            .as_deref()
            .ok_or_else(|| refuse("a macro needs its steps"))?;
        if let Some(b) = held_button(steps) {
            return Err(refuse(format!(
                "the macro presses mouse button {b} but doesn't release it afterwards; add its release"
            )));
        }
        let bytes = steps_to_ops(steps)
            .map(|ops| encode_macro(&ops))
            .ok_or_else(|| refuse("a step this mouse can't store"))?;
        if bytes.len() > SECTOR_SIZE - 2 {
            return Err(refuse(format!(
                "the macro needs {} bytes; a slot holds {}",
                bytes.len(),
                SECTOR_SIZE - 2
            )));
        }
        self.check_writable()?;
        let now = self.macro_slots()?.swap_remove(i);
        // Never over a macro the page didn't show. The re-read after this refusal shows it, so
        // saving again replaces it.
        if let Some(old) = &now.steps
            && !old.is_empty()
            && old != steps
            && self.shown_macros.get(i) != Some(&now.steps)
        {
            let why = match self.shown_macros.is_empty() {
                true => "wasn't loaded yet",
                false => "has changed on the mouse",
            };
            return Err(refuse(format!(
                "{} {why}, so nothing was saved; save again to replace it, or discard your \
                 changes to see it",
                now.name
            )));
        }
        // A button never runs an empty macro (End only, whatever the steps were): emptying a
        // bound slot waits until it's unbound, and the unbinding is saved.
        if bytes == [0xFF] && now.bound {
            let target = Binding::Macro {
                sector: sector as u8,
                address: 0,
            };
            // the buttons that run it, and "that button" or "those buttons"
            let gshift = self.gshift;
            let runs = |p: &Profile| {
                let on = |held: &str, runs: &dyn Fn(usize) -> bool| -> Vec<String> {
                    let names = BUTTON_NAMES.iter().enumerate().filter(|(b, _)| runs(*b));
                    names.map(|(_, name)| format!("{held}{name}")).collect()
                };
                let mut names = on("", &|b| p.binding(b) == target);
                names.extend(on("G-Shift + ", &|b| {
                    gshift && p.gshift_binding(b) == target
                }));
                let (last, rest) = names.split_last()?;
                Some(match rest {
                    [] => (last.clone(), "runs", "that button"),
                    _ => (
                        format!("{} and {last}", rest.join(", ")),
                        "run",
                        "those buttons",
                    ),
                })
            };
            let name = now.name;
            if let Some((buttons, run, those)) = runs(&self.staged) {
                return Err(refuse(format!(
                    "{buttons} {run} {name}; give {those} another action and save that to the \
                     mouse first"
                )));
            }
            if let Some((buttons, run, _)) = runs(&self.flash) {
                return Err(refuse(format!(
                    "{buttons} still {run} {name} on the mouse; press Save to mouse first"
                )));
            }
            for n in 1..=self.profiles {
                let p = Profile(self.cached_sector(n)?); // read by the scan just now
                if let Some((buttons, _, those)) = runs(&p) {
                    return Err(refuse(format!(
                        "profile {n} still runs {name} with {buttons}; give {those} another \
                         action there and save that to the mouse first"
                    )));
                }
            }
            return Err(refuse(format!(
                "a button runs {name}; it's in another onboard profile, so unbind it there before \
                 emptying the macro"
            )));
        }
        match now.steps {
            None => {
                // someone else's damage stops every slot; ours is never why one can't be read
                let why = self.macro_note.clone().filter(|(_, ours)| !ours);
                return Err(refuse(why.map_or_else(
                    || "this macro slot holds bytes the app can't read; it stays as it is".into(),
                    |(note, _)| note,
                )));
            }
            // a half-written slot only stands in as an empty macro
            Some(old) if old == steps && !self.cut_sectors.contains_key(&(self.unit, sector)) => {
                return Ok(());
            }
            Some(_) => {}
        }
        let original = self.cached_sector(sector)?; // read by the scan just now
        let mut data = [0xFF; SECTOR_SIZE];
        data[..bytes.len()].copy_from_slice(&bytes);
        seal(&mut data);
        self.write_macro_sector(sector, &data, &original)
    }

    pub fn controls(&mut self) -> io::Result<Vec<Control>> {
        // The profile buttons can switch profiles behind our back.
        // Sets the host-mode or no-profile reason, so nothing below needs to.
        let (onboard, current) = self.refresh_mode()?;
        self.settle()?;
        let in_range = (1..=self.profiles).contains(&current);
        let reason = self.read_only.as_deref();
        if !self.dirty() {
            // Reload on a profile switch, to retry a failed read, or once onboard mode is back
            // with a user profile after host mode or no profile (the reload pending then).
            let retry = reason == Some(READ_FAILED) || (onboard && in_range && self.reload_pending);
            if (in_range && current != self.active) || retry {
                self.reload()?;
            }
        } else if onboard && in_range && reason == Some(NO_PROFILE) {
            // A profile is back; keep the staged edits on the shown profile (if the mouse came
            // back on another one, Save still writes the shown sector, as before #52). Only the
            // no-profile reason clears; save() rechecks fn2, fn4 and the sector itself.
            self.read_only = None;
        }
        if !onboard || current != self.active {
            // the mouse shows something else now, and nothing sends these again by itself
            self.unlit = self.unsaved_lights();
        }
        let dpi_index = self.call(F_ONBOARD_PROFILES, 0xB, &[])?[0] as usize;
        let (mv, charge) = decode_battery(&self.call(F_BATTERY_VOLTAGE, 0, &[])?);
        let p = &self.staged;
        let dirty = self.dirty();
        let lights = self.unsaved_lights();
        let mut v = Vec::new();

        let profiles = (1..=self.profiles)
            .map(|s| {
                // empty: the list is damaged, so nobody knows
                let on = self.dir.is_empty() || self.dir.contains(&(s, true));
                format!("Profile {s}{}", if on { "" } else { " (off)" })
            })
            .collect();
        v.push(
            Control::new(
                "profile",
                "Active profile",
                choice(profiles, self.active as usize - 1),
            )
            // always there, so the page doesn't move once every profile is on
            .help(
                "Picking a profile marked (off) also turns it on in the mouse's memory at once, \
                 and RGB GUI can't turn it off again.",
            )
            .group("Profile"),
        );
        let status = match (&self.read_only, dirty) {
            _ if self.cut.is_some() && !onboard => format!("Read-only: {HOST_MODE}"),
            _ if self.cut.is_some() => {
                let backup = self.cut.as_ref().unwrap().backup.display();
                format!(
                    "The last Save was cut off, so profile {} on the mouse is incomplete. Save to \
                     mouse again to repair it. A backup from before is in {backup}",
                    self.active
                )
            }
            (Some(why), _) => format!("Read-only: {why}"),
            // why the lights differ from the page, when they do
            (None, true) if in_range && current != self.active => {
                let lights = match lights.contains(&true) {
                    true => ", so its lights don't show them",
                    false => "",
                };
                format!("Unsaved changes; the mouse is on profile {current}{lights}")
            }
            (None, true) if self.unlit.contains(&true) => {
                "Unsaved changes; the lights may not show them until you save".into()
            }
            (None, true) => "Unsaved changes".into(),
            (None, false) if !self.waiting.is_empty() => format!("Saved; {KEPT_FOR_OTHER}"),
            (None, false) => "Saved".into(),
        };
        v.push(Control::new("status", "Status", Kind::Readout(status)).group("Profile"));
        v.push(Control {
            enabled: dirty && (self.read_only.is_none() || (self.cut.is_some() && onboard)),
            ..Control::new("save", "Save to mouse", Kind::Action).group("Profile")
        });
        v.push(self.discard_control());
        v.push(
            Control::new("factory", "Load factory settings", Kind::Action)
                .confirm(
                    "This replaces the shown profile's settings (report rate, DPI levels, \
                     buttons, G-Shift buttons, lighting and name) with the factory settings. \
                     The lights can change at once, but nothing is stored on the mouse until \
                     Save to mouse; Discard changes goes back to the saved settings.",
                )
                .group("Profile"),
        );

        let (min, max, step) = self.dpi_range;
        let labels = |p: &Profile| -> Vec<String> {
            (0..DPI_LEVELS)
                .map(|i| match p.dpi(i) {
                    0 => format!("{}: off", i + 1),
                    dpi => format!("{}: {dpi} DPI", i + 1),
                })
                .collect()
        };
        let levels = labels(p);
        for i in 0..DPI_LEVELS {
            let dpi = p.dpi(i);
            // on the slider's step too, or it would show another number
            let known = (min..=max).contains(&dpi) && (dpi - min).is_multiple_of(step);
            let note = match dpi {
                0 => " (off)".into(),
                _ if !known => format!(" ({dpi} DPI)"),
                _ => String::new(),
            };
            let kind = Kind::Slider {
                // no value, so nothing sends the lowest DPI unless the slider is moved (#485)
                value: if known { dpi as f32 } else { f32::NAN },
                min: min as f32,
                max: max as f32,
                step: step as f32,
                unit: "DPI".into(),
            };
            v.push(
                Control::new(
                    &format!("dpi{}", i + 1),
                    &format!("DPI level {}{note}", i + 1),
                    kind,
                )
                .group("Sensitivity"),
            );
        }
        // what the page can't name is shown as unknown (#579)
        let level = |i: usize| (i < DPI_LEVELS).then_some(i);
        // the levels here are the shown profile's
        let running = level(dpi_index).filter(|_| current == self.active);
        v.push(
            // The mouse runs the saved levels, so this one is labelled from flash.
            Control {
                enabled: self.read_only.is_none(),
                ..Control::new(
                    "dpi_active",
                    "Current level",
                    choice(labels(&self.flash), running),
                )
                .help("Switches the mouse at once. Save to mouse and Discard changes leave it as it is.")
                .group("Sensitivity")
            },
        );
        v.push(
            Control::new(
                "dpi_default",
                "Default level",
                choice(levels.clone(), level(p.default_dpi_index() as usize)),
            )
            .group("Sensitivity"),
        );
        v.push(
            Control::new(
                "dpi_shift",
                "Sniper (DPI shift) level",
                choice(levels, level(p.shift_dpi_index() as usize)),
            )
            .group("Sensitivity"),
        );
        let rates = self
            .rates
            .iter()
            .map(|ms| format!("{} Hz", 1000 / *ms as u32))
            .collect();
        let rate = self
            .rates
            .iter()
            .position(|&ms| ms == p.report_interval_ms());
        v.push(Control::new("rate", "Report rate", choice(rates, rate)).group("Sensitivity"));

        for (z, zone) in ZONE_NAMES.iter().enumerate() {
            let led = p.led(z);
            let mut effects: Vec<String> = EFFECTS.iter().map(|s| s.to_string()).collect();
            let index = match led {
                Led::Off => 0,
                Led::Fixed(_) => 1,
                Led::Cycle { .. } => 2,
                Led::Breathing { .. } => 3,
                Led::Other(_) => {
                    effects.push("Other (set by G HUB)".into());
                    4
                }
            };
            let g = "Lighting";
            v.push(
                Control::new(
                    &format!("led{z}_effect"),
                    &format!("{zone} effect"),
                    choice(effects, index),
                )
                .group(g),
            );
            if let Led::Fixed(c) | Led::Breathing { color: c, .. } = led {
                v.push(
                    Control::new(
                        &format!("led{z}_color"),
                        &format!("{zone} colour"),
                        Kind::Color(Some(c)),
                    )
                    .group(g),
                );
            }
            if let Led::Cycle {
                period_ms,
                brightness,
            }
            | Led::Breathing {
                period_ms,
                brightness,
                ..
            } = led
            {
                let known = (PERIOD_MIN..=PERIOD_MAX).contains(&period_ms)
                    && period_ms.is_multiple_of(PERIOD_STEP);
                let label = match known {
                    true => format!("{zone} period"),
                    false => format!("{zone} period ({period_ms} ms)"),
                };
                let speed = Kind::Slider {
                    // no value for another program's, as for the DPI levels
                    value: if known { period_ms as f32 } else { f32::NAN },
                    min: PERIOD_MIN as f32,
                    max: PERIOD_MAX as f32,
                    step: PERIOD_STEP as f32,
                    unit: "ms".into(),
                };
                v.push(Control::new(&format!("led{z}_period"), &label, speed).group(g));
                let b = Kind::Slider {
                    value: brightness as f32,
                    min: 1.0,
                    max: 100.0,
                    step: 1.0,
                    unit: "%".into(),
                };
                v.push(
                    Control::new(
                        &format!("led{z}_brightness"),
                        &format!("{zone} brightness"),
                        b,
                    )
                    .group(g),
                );
            }
        }

        // The buttons as key maps, the G-Shift bank (what each button does while a "G-Shift"
        // button is held) only on a mouse that has one, then the macro slots they can run.
        let buttons = Control::new("buttons", "Buttons", self.key_map(false)).group("Buttons");
        // the Status that says so is at the top, out of view here
        v.push(buttons.help(
            "Changes wait until you press Save to mouse at the top of the page. \"The button's own \
             function\" puts a button back. A key combination is one key with any of Ctrl, Shift, \
             Alt and Win, or a single media key.",
        ));
        if self.gshift {
            let bank = self.key_map(true);
            let bank = Control::new("gshift_buttons", "G-Shift buttons", bank).group("Buttons");
            v.push(bank.help(
                "What each button does while you hold a button that is set to G-Shift under \
                 Buttons. Without such a button, these are never used.",
            ));
        }
        let macros = self.macros_kind()?;
        if let Kind::Macros { macros, .. } = &macros {
            self.shown_macros = macros.iter().map(|m| m.steps.clone()).collect();
        }
        self.compare_with_page();
        if let Some((note, _)) = self.macro_note.clone() {
            let note = Control::new("macro_note", "Status", Kind::Readout(note));
            v.push(note.group("Macros"));
        }
        let macros = Control::new("macros", "Macros", macros).group("Macros");
        v.push(macros.help(
            "A saved macro is on the mouse at once. To use it, put it on a button under Buttons, \
             then press Save to mouse. \
             Mouse buttons: 1 is left, 2 right, 3 middle, 4 back and 5 forward. A key or \
             button that is pressed needs a release after it.",
        ));
        if let Some(dir) = &self.shown_backup {
            let text = format!(
                "What your changes replaced on the mouse is in {}; earlier backups are beside it",
                dir.display()
            );
            v.push(Control::new("backup", "Backup", Kind::Readout(text)).group("Macros"));
        }

        let battery = match charge {
            Some(state) => format!("{state} ({mv} mV)"),
            None => format!("{} % ({mv} mV)", battery_percent(mv)),
        };
        v.push(Control::new("battery", "Battery", Kind::Readout(battery)).group("Device"));
        v.push(
            Control::new("firmware", "Firmware", Kind::Readout(self.firmware.clone()))
                .group("Device"),
        );
        if self.cut.is_some() {
            v.iter_mut()
                .filter(|c| !["save", "discard", "buttons", "gshift_buttons"].contains(&&*c.id))
                .filter(|c| !matches!(c.kind, Kind::Readout(_)))
                .for_each(|c| c.enabled = false);
        }
        Ok(v)
    }

    /// `controls()` for the page: the id of a control that acts on the shown profile names it
    /// ("dpi1@2"), so a command still queued when the page moves to another profile, by a
    /// re-read or a reconnect, can't act on that one (#334).
    fn page(&mut self) -> io::Result<Vec<Control>> {
        let mut controls = self.controls()?;
        for c in &mut controls {
            if of_profile(&c.id) {
                c.id = format!("{}@{}", c.id, self.active);
            }
        }
        Ok(controls)
    }

    /// Runs a command by its id on the page (see `page`). A scene's lighting ids name no
    /// profile: it has to show now, so it's refused unless the mouse runs the shown profile.
    fn command(&mut self, id: &str, value: &Value) -> io::Result<()> {
        let Some((control, profile)) = id.split_once('@') else {
            if id.starts_with("led") {
                self.check_shown()?;
            } else if of_profile(id) {
                return Err(refuse(format!("{id} names no profile")));
            }
            return self.set(id, value);
        };
        if profile != self.active.to_string() {
            return Err(refuse(format!(
                "the mouse changed to profile {}, so this change to profile {profile} wasn't made",
                self.active
            )));
        }
        self.set(control, value)
    }

    pub fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        let bad = || refuse(format!("{control} can't take this value"));
        let give_up = control == "discard" && self.cut.as_ref().is_some_and(|c| c.stuck);
        if !give_up
            && !["save", "buttons", "gshift_buttons"].contains(&control)
            && let Some(why) = self.save_first()
        {
            return Err(refuse(why));
        }
        match (control, value) {
            ("profile", Value::Index(i)) if *i < self.profiles as usize => {
                self.select_profile(*i as u16 + 1)
            }
            ("save", Value::Trigger) => {
                self.save()?;
                self.show_staged_leds();
                Ok(())
            }
            ("discard_other", Value::Trigger) => {
                if let Some(i) = self.next_repair() {
                    self.waiting.remove(i);
                }
                Ok(())
            }
            ("discard", Value::Trigger) if self.next_repair().is_some() => Err(refuse(
                "the changes for the G502 that was connected before are still kept: only they can \
                 repair its profile",
            )),
            ("discard", Value::Trigger) => {
                let ours = self.dirty();
                self.reload()?;
                if !ours {
                    self.waiting.clear();
                }
                self.show_staged_leds(); // skipped while read-only, see preview_led
                Ok(())
            }
            ("factory", Value::Trigger) => {
                self.stage_factory()?;
                self.show_staged_leds();
                Ok(())
            }
            ("dpi_active", Value::Index(i)) if *i < DPI_LEVELS => {
                self.check_shown()?;
                // The mouse runs the saved levels, not the staged ones.
                if self.flash.dpi(*i) == 0 {
                    return Err(refuse(format!(
                        "DPI level {} is off on the mouse; set its DPI and save first",
                        i + 1
                    )));
                }
                self.call(F_ONBOARD_PROFILES, 0xC, &[*i as u8]).map(drop)
            }
            ("dpi_default", Value::Index(i)) if *i < DPI_LEVELS => {
                self.staged.set_default_dpi_index(*i as u8);
                Ok(())
            }
            ("dpi_shift", Value::Index(i)) if *i < DPI_LEVELS => {
                self.staged.set_shift_dpi_index(*i as u8);
                Ok(())
            }
            ("rate", Value::Index(i)) => {
                let ms = *self.rates.get(*i).ok_or_else(bad)?;
                self.staged.set_report_interval_ms(ms);
                Ok(())
            }
            ("buttons", Value::Action(i, action)) => self.set_action(false, *i, action),
            ("gshift_buttons", Value::Action(i, action)) => self.set_action(true, *i, action),
            ("macros", Value::Macro(i, m)) => self.set_macro(*i, m),
            (c, Value::Number(n)) if c.starts_with("dpi") => {
                let i = c[3..]
                    .parse::<usize>()
                    .ok()
                    .filter(|i| (1..=DPI_LEVELS).contains(i))
                    .ok_or_else(bad)?;
                let (min, max, step) = self.dpi_range;
                if !n.is_finite() || *n < min as f32 || *n > max as f32 {
                    return Err(bad());
                }
                let snapped = min + ((*n - min as f32) / step as f32).round() as u16 * step;
                self.staged.set_dpi(i - 1, snapped.min(max));
                Ok(())
            }
            (c, v) if c.starts_with("led") && c.len() > 4 => {
                let zone = c[3..4]
                    .parse::<usize>()
                    .ok()
                    .filter(|z| *z < ZONES)
                    .ok_or_else(bad)?;
                let led = self.staged.led(zone);
                // "Other", which stays as it is
                if (&c[4..], v, matches!(led, Led::Other(_))) == ("_effect", &Value::Index(4), true)
                {
                    return Ok(());
                }
                let last = &mut self.last_led[zone];
                match led {
                    Led::Fixed(c) => last.0 = c,
                    Led::Cycle {
                        period_ms,
                        brightness,
                    } => (last.1, last.2) = (period_ms, brightness),
                    Led::Breathing {
                        color,
                        period_ms,
                        brightness,
                    } => *last = (color, period_ms, brightness),
                    _ => {}
                }
                let (color, period, bright) = *last;
                let new = match (&c[4..], v) {
                    ("_effect", Value::Index(0)) => Led::Off,
                    ("_effect", Value::Index(1)) => Led::Fixed(color),
                    ("_effect", Value::Index(2)) => Led::Cycle {
                        period_ms: period,
                        brightness: bright,
                    },
                    ("_effect", Value::Index(3)) => Led::Breathing {
                        color,
                        period_ms: period,
                        brightness: bright,
                    },
                    ("_color", Value::Color(c)) => match led {
                        Led::Fixed(_) => Led::Fixed(*c),
                        Led::Breathing {
                            period_ms,
                            brightness,
                            ..
                        } => Led::Breathing {
                            color: *c,
                            period_ms,
                            brightness,
                        },
                        _ => return Err(bad()),
                    },
                    ("_period", Value::Number(n))
                        if (PERIOD_MIN as f32..=PERIOD_MAX as f32).contains(n) =>
                    {
                        let ms = (*n / 100.0).round() as u16 * 100;
                        match led {
                            Led::Cycle { brightness, .. } => Led::Cycle {
                                period_ms: ms,
                                brightness,
                            },
                            Led::Breathing {
                                color, brightness, ..
                            } => Led::Breathing {
                                color,
                                period_ms: ms,
                                brightness,
                            },
                            _ => return Err(bad()),
                        }
                    }
                    ("_brightness", Value::Number(n)) if (1.0..=100.0).contains(n) => {
                        let b = n.round() as u8;
                        match led {
                            Led::Cycle { period_ms, .. } => Led::Cycle {
                                period_ms,
                                brightness: b,
                            },
                            Led::Breathing {
                                color, period_ms, ..
                            } => Led::Breathing {
                                color,
                                period_ms,
                                brightness: b,
                            },
                            _ => return Err(bad()),
                        }
                    }
                    _ => return Err(bad()),
                };
                self.staged.pick_led(zone, new, &self.flash);
                self.preview_led(zone);
                Ok(())
            }
            _ => Err(bad()),
        }
    }
}

/// Whether a control acts on the shown profile. The others act on the whole mouse, and
/// Discard only re-reads it.
fn of_profile(id: &str) -> bool {
    id.starts_with("dpi")
        || id.starts_with("led")
        || matches!(
            id,
            "rate" | "buttons" | "gshift_buttons" | "factory" | "save"
        )
}

fn choice(options: Vec<String>, index: impl Into<Option<usize>>) -> Kind {
    Kind::Choice {
        options,
        index: index.into(),
    }
}

/// "MPM 17.00 B0008" from the main-firmware entity of 0x0003, and the mouse's unit id.
fn read_firmware<T: Read + Write>(h: &mut Hidpp<T>) -> io::Result<(String, [u8; 4])> {
    let info = h.call(F_DEVICE_FW, 0, &[]).map_err(hid)?;
    let unit = [info[1], info[2], info[3], info[4]];
    for e in 0..info[0] {
        let f = h.call(F_DEVICE_FW, 1, &[e]).map_err(hid)?;
        if f[0] == 0 {
            let prefix = String::from_utf8_lossy(&f[1..4]).into_owned();
            let name = format!(
                "{prefix} {:02X}.{:02X} B{:02X}{:02X}",
                f[4], f[5], f[6], f[7]
            );
            return Ok((name, unit));
        }
    }
    Ok(("unknown".into(), unit))
}

// ---------------------------------------------------------------------------------------
// Device: finds the HID++ node, opens it lazily.
// ---------------------------------------------------------------------------------------

const VID: u16 = 0x046D;
const PID: u16 = 0xC08D;

/// The kernel's HID device for the G502 behind its LIGHTSPEED receiver: wireless ID 0x407F
/// (the kernel's, libratbag's and Solaar's tables agree), `0003:046D:407F.<n>` (#136).
const RECEIVER_CHILD: &str = "0003:046D:407F.";

/// The HID++ node of each G502 on a cable under `sys`: the interface whose descriptor starts on
/// the vendor page 0xFF00.
fn wired_nodes(sys: &Path) -> Vec<hidraw::HidrawNode> {
    let mut nodes = hidraw::find_in(sys, VID, PID);
    nodes.retain(|n| {
        n.report_descriptor()
            .is_ok_and(|d| d.starts_with(&[0x06, 0x00, 0xFF]))
    });
    nodes
}

/// Whether the kernel has the G502 behind its receiver (paired; it may be off or asleep).
fn receiver_child(sys: &Path) -> bool {
    std::fs::read_dir(sys.join("bus/hid/devices"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with(RECEIVER_CHILD))
}

/// The G502's battery through its receiver, as the kernel's hid-logitech-hidpp publishes it
/// (`class/power_supply/hidpp_battery_N`, its device the receiver child): nothing is sent to
/// the receiver or the mouse. In the forms the low-battery watch reads. `None` (unknown) when
/// there's no such entry, its status is "Unknown" (the kernel's disconnect path: the mouse
/// off, asleep or out of range) or an attribute can't be read: never a stale capacity.
/// `online` isn't the link: 0 with "Not charging" is a live reading on power.
fn receiver_battery(sys: &Path) -> Option<String> {
    let dir = std::fs::read_dir(sys.join("class/power_supply"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            read_attr(p, "type").as_deref() == Some("Battery")
                && std::fs::canonicalize(p.join("device")).is_ok_and(|d| {
                    d.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with(RECEIVER_CHILD))
                })
        })?;
    let status = read_attr(&dir, "status")?;
    if status == "Unknown" {
        return None;
    }
    let pct: u8 = read_attr(&dir, "capacity")?
        .parse()
        .ok()
        .filter(|&p| p <= 100)?;
    let mv = read_attr(&dir, "voltage_now")?.parse::<u32>().ok()? / 1000;
    Some(match status.as_str() {
        "Charging" => format!("{pct} % ({mv} mV), charging"),
        "Full" => format!("{pct} % ({mv} mV), full"),
        "Not charging" => format!("{pct} % ({mv} mV), not charging"),
        _ => format!("{pct} % ({mv} mV)"),
    })
}

fn read_attr(dir: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(name))
        .ok()
        .map(|s| s.trim().to_string())
}

/// What the page shows while the cable is out and the receiver has the mouse: its battery
/// only. Settings need the cable (driving them over wireless is out of scope, #136). With no
/// reading there's no battery readout at all, as on the G733: an "unknown" one would restart
/// the low-battery watch's hold on every doze.
fn wireless_controls(sys: &Path) -> io::Result<Vec<Control>> {
    if !receiver_child(sys) {
        return Err(io::ErrorKind::NotFound.into());
    }
    let battery = receiver_battery(sys);
    let connection = match battery {
        Some(_) => "through its receiver: connect the cable to change settings",
        None => {
            "through its receiver: the mouse is off, asleep or out of range; connect the cable \
             to change settings"
        }
    };
    let mut v: Vec<Control> = battery
        .map(|b| Control::new("battery", "Battery", Kind::Readout(b)).group("Device"))
        .into_iter()
        .collect();
    v.push(
        Control::new("connection", "Connection", Kind::Readout(connection.into())).group("Device"),
    );
    Ok(v)
}

pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    let sys = Path::new("/sys");
    let mice = mice(sys, wired_nodes(sys)).into_iter();
    Ok(mice.map(|m| Box::new(m) as Box<dyn Device>).collect())
}

/// Each mouse on a cable; with none, the one paired behind its receiver.
fn mice(sys: &Path, wired: Vec<hidraw::HidrawNode>) -> Vec<G502> {
    const ID: &str = "g502:046d:c08d";
    let alone = wired.len() < 2;
    let mut found: Vec<_> = super::unit_ids(ID, wired)
        .into_iter()
        .map(|(id, node)| (id, Some(node)))
        .collect();
    if found.is_empty() && receiver_child(sys) {
        found.push((ID.into(), None));
    }
    let mice = found.into_iter().map(|(id, node)| G502 {
        id,
        sys: sys.into(),
        node,
        alone,
        session: None,
        kept: Kept::default(),
    });
    mice.collect()
}

/// One G502, on its cable or behind its receiver. The cable is authoritative: it's looked for
/// on every open, and the receiver's battery is used only while the cable is out.
struct G502 {
    id: String,
    sys: PathBuf,
    /// Where its cable was last.
    node: Option<hidraw::HidrawNode>,
    /// The only one at start: found on any port, or behind the receiver. With several, each
    /// keeps to its port, so a change never reaches another one (#424), and none shows the
    /// receiver's battery, as nothing says whose it is.
    alone: bool,
    session: Option<Session<File>>,
    kept: Kept,
}

impl G502 {
    /// Its cable's node now: on the port it was on last, else, for one alone, on any.
    fn cable(&self) -> Option<hidraw::HidrawNode> {
        let mut wired = wired_nodes(&self.sys);
        let last = self.node.as_ref().map(|n| &n.phys);
        let same = wired.iter().position(|n| Some(&n.phys) == last);
        same.or((self.alone && !wired.is_empty()).then_some(0))
            .map(|i| wired.swap_remove(i))
    }

    /// No open session and no cable: only the receiver's battery to show.
    fn cable_out(&self) -> bool {
        self.alone && self.session.is_none() && self.cable().is_none()
    }

    fn with<R>(&mut self, f: impl FnOnce(&mut Session<File>) -> io::Result<R>) -> io::Result<R> {
        if self.session.is_none() {
            // Looked for on every open: the cable may have been plugged in since.
            self.node = self.cable().or(self.node.take());
        }
        let node = &self.node;
        with_session(
            &mut self.session,
            &mut self.kept,
            || {
                let node = node.as_ref().ok_or(io::ErrorKind::NotFound)?;
                let file = hidraw::open_with(node, |p| hidpp::open_hidraw(p))?;
                Session::open(file, backup_root())
            },
            f,
        )
    }
}

/// Runs `f` on the open session. Opens it first if there is none, with what was `kept` when the
/// last one was dropped.
fn with_session<T: Read + Write, R>(
    session: &mut Option<Session<T>>,
    kept: &mut Kept,
    open: impl FnOnce() -> io::Result<Session<T>>,
    f: impl FnOnce(&mut Session<T>) -> io::Result<R>,
) -> io::Result<R> {
    if session.is_none() {
        let mut new = open()?;
        // units of zeros can't be told apart
        if kept.unit.is_some_and(|u| u != new.unit || u == [0; 4]) {
            new.changed = Some(Changed::OtherDevice);
        } else {
            new.on_page = std::mem::take(&mut kept.on_page);
            new.changed = kept.changed.take();
            new.shown_backup = kept.shown_backup.take();
        }
        kept.unit = Some(new.unit);
        new.cut_sectors = std::mem::take(&mut kept.cut_sectors);
        if new.cut_sectors.contains_key(&(new.unit, 0)) {
            let _ = new.reload(); // `open` didn't know that the directory is ours to repair
        }
        for u in std::mem::take(&mut kept.unsaved) {
            new.resume(u);
        }
        *session = Some(new);
    }
    let r = f(session.as_mut().unwrap());
    // Reopen next time only when the device is gone.
    if r.as_ref().is_err_and(device_gone)
        && let Some(mut old) = session.take()
    {
        kept.cut_sectors = std::mem::take(&mut old.cut_sectors);
        kept.on_page = std::mem::take(&mut old.on_page);
        kept.changed = old.changed;
        kept.shown_backup = old.shown_backup.take();
        kept.unsaved = old.unsaved();
    }
    r
}

impl Device for G502 {
    fn id(&self) -> String {
        self.id.clone()
    }
    fn name(&self) -> String {
        "Logitech G502 LIGHTSPEED".into()
    }
    fn kind(&self) -> DeviceKind {
        DeviceKind::Mouse
    }
    fn controls(&mut self) -> io::Result<Vec<Control>> {
        if self.cable_out() {
            return wireless_controls(&self.sys);
        }
        self.with(|s| s.page())
    }
    fn unsaved(&self) -> Option<String> {
        unsaved(&self.session, &self.kept)
    }
    fn gone(&self) -> bool {
        match &self.session {
            Some(s) => hidraw::gone(s.h.io()),
            None => !self.cable_out(),
        }
    }
    fn tells_changes(&self) -> bool {
        true
    }
    fn take_changed(&mut self) -> Option<Changed> {
        self.session.as_mut()?.changed.take()
    }
    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        if self.session.is_none() {
            return Err(refuse("connect the mouse's cable to change its settings"));
        }
        self.with(|s| s.command(control, value))
    }
    fn scene(&self, scene: &Scene) -> ScenePlan {
        // Not open yet, or dropped after an error: whether the mouse can show changes is
        // unknown, and a read-only mouse would stage the edit without showing it.
        let Some(session) = &self.session else {
            if self.cable().is_none() {
                return ScenePlan::unsupported("connect the mouse's cable to change its lights");
            }
            return ScenePlan::unsupported("the mouse can't be reached; see its page");
        };
        session.scene(scene)
    }
}

/// A scene on both zones (DPI lights, then logo), each zone's effect before its values. Period and
/// brightness are fixed, so a zone set dim or slow doesn't keep the scene dark.
/// LED edits only preview and stage: a scene never saves to the mouse's flash. So the plan says
/// that it's unsaved, unless the profile holds just this already (`saved`). While the mouse is
/// read-only (`read_only`: host mode, a bad CRC, no user profile) an edit is staged but not
/// shown, so the scene is unsupported then instead of applying invisibly.
fn scene_plan(scene: &Scene, read_only: Option<&str>, saved: bool) -> ScenePlan {
    if let Some(why) = read_only {
        return ScenePlan::unsupported(&format!("the mouse can't show changes now: {why}"));
    }
    const UNSAVED: &str = "not saved to the mouse: Save or Discard before switching profiles; after a replug the change is still unsaved, but the lights may be the saved ones again";
    let mut changes = Vec::new();
    for z in 0..ZONES {
        let (effect, color, moving) = match scene_led(scene, z) {
            Led::Fixed(c) => (1, Some(c), None),
            Led::Cycle {
                period_ms,
                brightness,
            } => (2, None, Some((period_ms, brightness))),
            Led::Breathing {
                color,
                period_ms,
                brightness,
            } => (3, Some(color), Some((period_ms, brightness))),
            _ => (0, None, None),
        };
        changes.push((format!("led{z}_effect"), Value::Index(effect)));
        if let Some(c) = color {
            changes.push((format!("led{z}_color"), Value::Color(c)));
        }
        if let Some((period, brightness)) = moving {
            changes.push((format!("led{z}_period"), Value::Number(period.into())));
            changes.push((
                format!("led{z}_brightness"),
                Value::Number(brightness.into()),
            ));
        }
    }
    let look = match scene {
        Scene::Off | Scene::Static(_) => None,
        Scene::Rainbow => Some("each zone cycles through the colours"),
        Scene::TwoColour(..) => {
            Some("the DPI lights breathe in the first colour, the logo in the second")
        }
    };
    let why: Vec<_> = look
        .into_iter()
        .chain((!saved).then_some(UNSAVED))
        .collect();
    match why.is_empty() {
        true => ScenePlan::exact(changes),
        false => ScenePlan::close(changes, &why.join("; ")),
    }
}

/// What a zone shows in a scene.
fn scene_led(scene: &Scene, zone: usize) -> Led {
    let (_, period_ms, brightness) = FIRST_LED;
    match *scene {
        Scene::Off => Led::Off,
        Scene::Static(c) => Led::Fixed(c),
        Scene::Rainbow => Led::Cycle {
            period_ms,
            brightness,
        },
        Scene::TwoColour(a, b) => Led::Breathing {
            color: if zone == 0 { a } else { b },
            period_ms,
            brightness,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // the profile button since the last refresh: the page shows profile 1, the mouse runs 2
    #[test]
    fn current_level_is_refused_on_another_profile() {
        let (mut s, st, _tmp) = session_with("other-level", |f| {
            let mut p = Profile(f.sectors[&2]);
            p.set_dpi(0, 1000);
            f.sectors.insert(2, p.sealed());
        });
        s.controls().unwrap();
        st.borrow_mut().current = 2;
        let r = s.set("dpi_active", &Value::Index(0));
        assert!(
            r.is_err(),
            "profile 2 now on level {}",
            st.borrow().dpi_index
        );
        // with unsaved edits the page stays on profile 1, so the message says the way out
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        let e = s.set("dpi_active", &Value::Index(0)).unwrap_err();
        assert!(e.to_string().contains("save or discard profile 1"), "{e}");
        assert_eq!(st.borrow().dpi_index, 2);
    }
    #[test]
    fn a_preview_leaves_another_profiles_lights() {
        let (mut s, st, _tmp) = session("other-led");
        s.controls().unwrap();
        st.borrow_mut().current = 2;
        s.set("led1_effect", &Value::Index(1)).unwrap();
        assert_eq!(led_frames(&st), 0, "profile 1's light shown on profile 2");
    }
    #[test]
    fn save_goes_to_the_shown_profile() {
        let (mut s, st, _tmp) = session("other-save");
        s.controls().unwrap();
        st.borrow_mut().current = 2;
        let two = st.borrow().sectors[&2];
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        s.controls().unwrap();
        s.set("save", &Value::Trigger).unwrap();
        assert_eq!(st.borrow().sectors[&2], two);
        assert_eq!(Profile(st.borrow().sectors[&1]).dpi(0), 500);
        assert_eq!(led_frames(&st), 0, "nor its lights");
    }
    // the mouse was gone for a moment and came back on profile 2, with an edit and Save queued
    #[test]
    fn edits_queued_over_a_replug_stay_with_their_profile() {
        let (mut s, st, tmp) = session("replug");
        let shown = s.page().unwrap(); // profile 1
        drop(s);
        st.borrow_mut().current = 2;
        let two = st.borrow().sectors[&2];
        let mut s = Session::open(Fake(st.clone()), tmp.0.clone()).unwrap();
        queued_edits_are_refused(&mut s, &shown);
        assert_eq!(st.borrow().sectors[&2], two);
    }
    // no replug: a refused Current level makes the worker re-read, which moves the page on
    #[test]
    fn edits_queued_over_a_reread_stay_with_their_profile() {
        let (mut s, st, _tmp) = session("reread");
        let shown = s.page().unwrap();
        st.borrow_mut().current = 2;
        let two = st.borrow().sectors[&2];
        queued_edits_are_refused(&mut s, &shown);
        assert_eq!(st.borrow().sectors[&2], two);
        // the page now shows profile 2, and its own ids work
        let now = s.page().unwrap();
        s.command(id_on(&now, "dpi1"), &Value::Number(500.0))
            .unwrap();
        s.command(id_on(&now, "save"), &Value::Trigger).unwrap();
        assert_eq!(Profile(st.borrow().sectors[&2]).dpi(0), 500);
        assert_eq!(st.borrow().sectors[&1], P1, "profile 1 untouched");
    }

    fn id_on<'a>(page: &'a [Control], name: &str) -> &'a str {
        let named = |c: &&Control| c.id.split('@').next() == Some(name);
        &page.iter().find(named).unwrap().id
    }

    /// Runs every kind of command a page of another profile can have queued, each followed by
    /// the worker's read: all are refused, with nothing staged.
    fn queued_edits_are_refused(s: &mut Session<Fake>, shown: &[Control]) {
        let key = Value::Action(3, Action::Keys(vec![0x0007_0004]));
        for (name, value) in [
            ("dpi_active", Value::Index(0)),
            ("dpi1", Value::Number(500.0)),
            ("dpi_default", Value::Index(0)),
            ("dpi_shift", Value::Index(0)),
            ("rate", Value::Index(0)),
            ("led0_effect", Value::Index(1)),
            ("buttons", key.clone()),
            ("gshift_buttons", key),
            ("factory", Value::Trigger),
            ("save", Value::Trigger),
        ] {
            let e = s.command(id_on(shown, name), &value).unwrap_err();
            assert!(
                e.to_string().contains("changed to profile 2"),
                "{name}: {e}"
            );
            s.page().unwrap();
            assert!(!s.dirty(), "{name} staged");
        }
    }

    #[test]
    fn a_scene_is_refused_on_another_profile() {
        let (mut s, st, _tmp) = session("scene-profile");
        s.page().unwrap();
        st.borrow_mut().current = 2;
        let plan = scene_plan(&Scene::Off, None, false);
        let (id, value) = &plan.changes[0];
        let e = s.command(id, value).unwrap_err();
        assert!(e.to_string().contains("changed to profile 2"), "{e}");
        assert!(!s.dirty() && led_frames(&st) == 0);
        s.page().unwrap(); // the worker's read: profile 2 is shown now, so again works
        for (id, value) in &plan.changes {
            s.command(id, value).unwrap();
        }
        assert_eq!(led_frames(&st), ZONES);
    }

    #[test]
    fn scene_plans_only_preview_and_never_save() {
        let scenes = [
            Scene::Off,
            Scene::Static([1, 2, 3]),
            Scene::Rainbow,
            Scene::TwoColour([255, 0, 0], [0, 0, 255]),
        ];
        // the mouse shows these two exactly: only the missing save is remarked on (#666)
        for sc in &scenes[..2] {
            let crate::model::Fit::Close(why) = scene_plan(sc, None, false).fit else {
                panic!("{sc:?}")
            };
            assert!(why.starts_with("not saved to the mouse: "), "{why}");
        }
        for sc in &scenes {
            let (mut s, st, _tmp) = session("scene");
            let before = st.borrow().log.len();
            for (id, v) in &scene_plan(sc, None, false).changes {
                s.set(id, v)
                    .unwrap_or_else(|e| panic!("{sc:?} {id}: {e:?}"));
            }
            // Only setZoneEffect previews (0x8070 fn 3), plus the onboard mode and current
            // profile reads before each (0x8100 fn 2 and 4): no flash write, no profile switch.
            let calls: Vec<(u16, u8)> = st.borrow().log[before..]
                .iter()
                .map(|(f, n, _)| (*f, *n))
                .collect();
            let allowed = [
                (F_COLOR_LED_EFFECTS, 3),
                (F_ONBOARD_PROFILES, 2),
                (F_ONBOARD_PROFILES, 4),
            ];
            assert!(calls.contains(&(F_COLOR_LED_EFFECTS, 3)), "{sc:?}");
            assert!(
                calls.iter().all(|c| allowed.contains(c)),
                "{sc:?}: {calls:x?}"
            );
        }
        let (mut s, _st, _tmp) = session("scene2");
        for (id, v) in &scene_plan(&Scene::TwoColour([1, 1, 1], [2, 2, 2]), None, false).changes {
            s.set(id, v).unwrap();
        }
        // #815: a dim, slow zone doesn't stay so
        for sc in &scenes[2..] {
            let (mut s, _st, _tmp) = session("scene-dim");
            for (id, v) in [
                ("led1_effect", Value::Index(3)),
                ("led1_brightness", Value::Number(2.0)),
                ("led1_period", Value::Number(20000.0)),
            ] {
                s.set(id, &v).unwrap();
            }
            for (id, v) in &scene_plan(sc, None, false).changes {
                s.set(id, v).unwrap();
            }
            for z in 0..ZONES {
                let (Led::Cycle {
                    period_ms,
                    brightness,
                }
                | Led::Breathing {
                    period_ms,
                    brightness,
                    ..
                }) = s.staged.led(z)
                else {
                    panic!("{sc:?}")
                };
                assert_eq!((period_ms, brightness), (8000, 100), "{sc:?}, zone {z}");
            }
        }
        assert!(matches!(
            s.staged.led(0),
            Led::Breathing {
                color: [1, 1, 1],
                ..
            }
        ));
        assert!(matches!(
            s.staged.led(1),
            Led::Breathing {
                color: [2, 2, 2],
                ..
            }
        ));
        assert_eq!(
            EFFECTS,
            ["Off", "Fixed colour", "Colour cycle", "Breathing"]
        );
        let ro = scene_plan(&Scene::Static([1, 1, 1]), Some(HOST_MODE), false);
        assert!(ro.changes.is_empty() && matches!(ro.fit, crate::model::Fit::Unsupported(_)));
    }

    const DIR: &[u8] = include_bytes!("../../tests/fixtures/g502/sector-0000.bin");
    const P1: &[u8] = include_bytes!("../../tests/fixtures/g502/sector-0001.bin");
    const P2: &[u8] = include_bytes!("../../tests/fixtures/g502/sector-0002.bin");
    /// First bytes of ROM sector 0x0100; the rest is not profile data.
    const ROM_DIR: &[u8] = &[0x01, 0x01, 0x01, 0xFF, 0xFF, 0xFF, 0x00, 0x00];
    const ROM_P: &[u8] = include_bytes!("../../tests/fixtures/g502/sector-0101.bin");

    #[test]
    fn crc_matches_real_sectors() {
        assert_eq!(crc16(b"123456789"), 0x29B1); // CRC-16/CCITT-FALSE check value
        assert!(crc_ok(DIR) && crc_ok(P1) && crc_ok(P2));
        assert_eq!(crc16(&DIR[..253]), 0x1B6F);
        assert_eq!(crc16(&P1[..253]), 0x8D82);
        // The ROM factory profile isn't CRC'd but equals profile 2 apart from the CRC.
        assert!(!crc_ok(ROM_P));
        assert_eq!(&ROM_P[..253], &P2[..253]);
    }

    #[test]
    fn directory_round_trips() {
        let d = parse_directory(DIR);
        assert_eq!(
            d,
            vec![(1, true), (2, false), (3, false), (4, false), (5, false)]
        );
        // Enabling profile 2 changes its enabled byte and the CRC, nothing else.
        let mut dir: [u8; SECTOR_SIZE] = DIR.try_into().unwrap();
        enable_in_directory(&mut dir, 2).unwrap();
        let mut want = DIR.to_vec();
        want[6] = 1;
        let crc = crc16(&want[..253]);
        want[253..].copy_from_slice(&crc.to_be_bytes());
        assert_eq!(&dir[..], &want[..]);
        // Enabling an unlisted sector appends it and moves the terminator.
        let mut dir: [u8; SECTOR_SIZE] = DIR.try_into().unwrap();
        enable_in_directory(&mut dir, 6).unwrap();
        assert_eq!(
            &dir[20..28],
            &[0x00, 0x06, 0x01, 0x00, 0xFF, 0xFF, 0x00, 0x00]
        );
        assert_eq!(&dir[28..253], &DIR[28..253]);
        assert!(crc_ok(&dir));
        assert_eq!(parse_directory(ROM_DIR), vec![(0x0101, true)]);
    }

    #[test]
    fn decodes_active_profile() {
        let p = Profile::from_sector(P1).unwrap();
        assert_eq!(p.report_interval_ms(), 1);
        assert_eq!(p.default_dpi_index(), 1);
        assert_eq!(p.shift_dpi_index(), 0);
        let dpi: Vec<u16> = (0..DPI_LEVELS).map(|i| p.dpi(i)).collect();
        assert_eq!(dpi, [400, 800, 1600, 3200, 6400]);
        let b: Vec<Binding> = (0..BUTTONS).map(|i| p.binding(i)).collect();
        use Binding::*;
        assert_eq!(
            b,
            [
                Mouse(1),
                Mouse(2),
                Mouse(4),
                Mouse(8),
                Mouse(0x10),
                Special(7),
                Special(4),
                Special(3),
                Special(0x0C),
                Special(2),
                Special(1)
            ]
        );
        let cycle = Led::Cycle {
            period_ms: 8000,
            brightness: 100,
        };
        assert_eq!((p.led(0), p.led(1)), (cycle, cycle));
        assert_eq!(
            p.sealed(),
            p.0,
            "unchanged profile reseals to the same bytes"
        );
    }

    #[test]
    fn edits_touch_only_their_bytes() {
        let mut p = Profile::from_sector(P1).unwrap();
        p.set_report_interval_ms(2);
        p.set_default_dpi_index(3);
        p.set_shift_dpi_index(1);
        p.set_dpi(4, 25600);
        p.set_binding(
            8,
            Binding::Key {
                modifiers: 0x01,
                key: 0x06,
            },
        );
        p.set_led(1, Led::Fixed([0x12, 0x34, 0x56]));
        let s = p.sealed();
        assert!(crc_ok(&s));
        let mut want = P1.to_vec();
        want[0] = 2;
        want[1] = 3;
        want[2] = 1;
        want[11..13].copy_from_slice(&[0x00, 0x64]); // 25600 LE
        want[64..68].copy_from_slice(&[0x80, 0x02, 0x01, 0x06]);
        let fixed = [0x01, 0x12, 0x34, 0x56, 0, 0, 0, 0, 0, 0, 0];
        want[219..230].copy_from_slice(&fixed);
        want[241..252].copy_from_slice(&fixed); // alternate slot follows
        let crc = crc16(&want[..253]);
        want[253..255].copy_from_slice(&crc.to_be_bytes());
        assert_eq!(&s[..], &want[..]);

        // A profile without alternate slots (all FF) keeps them FF.
        let mut p2 = Profile::from_sector(P2).unwrap();
        p2.set_led(0, Led::Off);
        assert_eq!(&p2.0[230..241], &[0xFF; 11]);
        assert_eq!(&p2.0[208..219], &[0; 11]);
    }

    #[test]
    fn led_structs_round_trip() {
        let cases: [(Led, [u8; 11]); 5] = [
            (Led::Off, [0; 11]),
            (Led::Fixed([1, 2, 3]), [1, 1, 2, 3, 0, 0, 0, 0, 0, 0, 0]),
            (
                Led::Cycle {
                    period_ms: 8000,
                    brightness: 50,
                },
                [3, 0, 0, 0, 0, 0, 0x1F, 0x40, 50, 0, 0],
            ),
            (
                Led::Breathing {
                    color: [9, 8, 7],
                    period_ms: 0x0BB8,
                    brightness: 100,
                },
                [0x0A, 9, 8, 7, 0x0B, 0xB8, 0, 100, 0, 0, 0],
            ),
            (
                Led::Other([0x0B, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]),
                [0x0B, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
            ),
        ];
        for (led, bytes) in cases {
            assert_eq!(led.encode(), bytes, "{led:?}");
            assert_eq!(Led::decode(&bytes), led);
        }
        // Intensity 0 reads as 100 %.
        assert_eq!(
            Led::decode(&[3, 0, 0, 0, 0, 0, 0x03, 0xE8, 0, 0, 0]),
            Led::Cycle {
                period_ms: 1000,
                brightness: 100
            }
        );
    }

    #[test]
    fn zone_effect_uses_effect_index() {
        // This mouse's effect list: index 0 off, 1 fixed, 2 cycle (ID 3), 3 breathing (ID 0x0A).
        let ids = [0x00, 0x01, 0x03, 0x0A];
        let b = Led::Breathing {
            color: [0xFF, 0, 0x80],
            period_ms: 3000,
            brightness: 60,
        };
        assert_eq!(
            zone_effect_params(&b.encode(), 1, &ids).unwrap(),
            [1, 3, 0xFF, 0, 0x80, 0x0B, 0xB8, 0, 60, 0, 0, 0, 0]
        );
        let c = Led::Cycle {
            period_ms: 8000,
            brightness: 100,
        };
        assert_eq!(
            zone_effect_params(&c.encode(), 0, &ids).unwrap(),
            [0, 2, 0, 0, 0, 0, 0, 0x1F, 0x40, 100, 0, 0, 0]
        );
        assert_eq!(zone_effect_params(&[0x0B; 11], 0, &ids), None);
    }

    #[test]
    fn bindings_round_trip() {
        let cases: [(Binding, [u8; 4]); 6] = [
            (Binding::Mouse(0x10), [0x80, 0x01, 0x00, 0x10]),
            (
                Binding::Key {
                    modifiers: 0x02,
                    key: 0x04,
                },
                [0x80, 0x02, 0x02, 0x04],
            ),
            (Binding::Consumer(0x00E9), [0x80, 0x03, 0x00, 0xE9]),
            (Binding::Special(0x0C), [0x90, 0x0C, 0x00, 0x00]),
            (Binding::Disabled, [0xFF; 4]),
            (
                Binding::Macro {
                    sector: 5,
                    address: 0x10,
                },
                [0x00, 0x05, 0x00, 0x10],
            ),
        ];
        for (b, bytes) in cases {
            assert_eq!(b.encode(), bytes, "{b:?}");
            assert_eq!(Binding::decode(&bytes), b);
        }
        // libratbag (the last writer of the user's profile 1) puts FF in byte 2 of specials;
        // ROM has 00. Both decode as the same special.
        assert_eq!(
            Binding::decode(&[0x90, 0x07, 0xFF, 0x00]),
            Binding::Special(7)
        );
    }

    #[test]
    fn decodes_getters_from_the_live_mouse() {
        assert_eq!(decode_battery(&[0x10, 0x77, 0x81]), (4215, Some("Full")));
        assert_eq!(
            decode_battery(&[0x0F, 0xA0, 0x80]),
            (4000, Some("Charging"))
        );
        assert_eq!(
            decode_battery(&[0x0F, 0xA0, 0x90]),
            (4000, Some("Trickle charging"))
        );
        assert_eq!(
            decode_battery(&[0x0F, 0xA0, 0x82]),
            (4000, Some("Not charging"))
        );
        // Without external power the low bits mean nothing.
        assert_eq!(decode_battery(&[0x0E, 0xD8, 0x01]), (3800, None));
        // Linear 3.50 V (0 %) to 4.15 V (100 %), rounded to 10 %.
        assert_eq!(battery_percent(4215), 100);
        assert_eq!(battery_percent(4150), 100);
        assert_eq!(battery_percent(3825), 50);
        assert_eq!(battery_percent(3760), 40);
        assert_eq!(battery_percent(3500), 0);
        assert_eq!(battery_percent(3400), 0);
        assert_eq!(
            decode_dpi_range(&[0x00, 0x00, 0x64, 0xE0, 0x32, 0x64, 0x00, 0x00, 0x00]),
            Some((100, 25600, 50))
        );
        assert_eq!(decode_dpi_range(&[0x00, 0x00, 0x64, 0x00, 0x00]), None);
        assert_eq!(
            decode_dpi_range(&[0, 0x00, 0x64, 0xE0, 0x00, 0x64, 0x00]),
            None,
            "step 0"
        );
        assert_eq!(
            decode_dpi_range(&[0, 0x64, 0x00, 0xE0, 0x32, 0x00, 0x64]),
            None,
            "min > max"
        );
        assert_eq!(decode_rate_list(0x8B), [1, 2, 4, 8]);
    }

    // ---- Session against an in-memory mouse built from the real dumps ----

    use std::cell::RefCell;
    use std::collections::{HashMap, VecDeque};
    use std::rc::Rc;

    const FEATURES: [(u16, u8); 6] = [
        (F_DEVICE_FW, 2),
        (F_BATTERY_VOLTAGE, 6),
        (F_COLOR_LED_EFFECTS, 7),
        (F_ONBOARD_PROFILES, 9),
        (F_REPORT_RATE, 11),
        (F_ADJUSTABLE_DPI, 12),
    ];

    type Trigger = Box<dyn FnOnce(&mut State)>;

    struct State {
        sectors: HashMap<u16, [u8; SECTOR_SIZE]>,
        current: u16,
        dpi_index: u8,
        onboard_mode: u8,
        /// Fails the next request to (feature, function) with this HID++ 2.0 error.
        fail_next: Option<(u16, u8, u8)>,
        /// Fails the memoryRead after this many more reads, with this error.
        fail_after_reads: Option<(usize, u8)>,
        /// Before this many answers to a memoryRead comes another program's, with the same ID.
        foreign: usize,
        /// Runs once when this sector's first chunk is read (another tool acting mid-save).
        trigger: Option<(u16, Trigger)>,
        pending: Option<(u16, Vec<u8>)>,
        corrupt_next_write: bool,
        unit: [u8; 4],
        /// The answer to getDescription: format 3 with 255-byte sectors.
        layout: Vec<u8>,
        /// A `Cable` is lost at the next memoryWrite frame, so a Save is cut off.
        cut_writes: bool,
        /// Refuses every memoryAddrWrite (error 5), so nothing gets written.
        fail_writes: bool,
        /// (feature, function, params) of every request.
        log: Vec<(u16, u8, Vec<u8>)>,
        out: VecDeque<Vec<u8>>,
    }

    /// Shared so a test can look inside while the session owns the handle.
    #[derive(Clone)]
    struct Fake(Rc<RefCell<State>>);

    fn fake() -> Fake {
        let mut sectors = HashMap::new();
        sectors.insert(0, DIR.try_into().unwrap());
        sectors.insert(1, P1.try_into().unwrap());
        for s in 2..=5 {
            sectors.insert(s, P2.try_into().unwrap());
        }
        let mut rom_dir = [0xA5u8; SECTOR_SIZE];
        rom_dir[..ROM_DIR.len()].copy_from_slice(ROM_DIR);
        sectors.insert(0x0100, rom_dir);
        sectors.insert(0x0101, ROM_P.try_into().unwrap());
        for s in 6..16 {
            sectors.insert(s, [0xFF; SECTOR_SIZE]); // erased macro sectors, as on the mouse
        }
        Fake(Rc::new(RefCell::new(State {
            sectors,
            current: 1,
            dpi_index: 2,
            onboard_mode: 1,
            fail_next: None,
            fail_after_reads: None,
            foreign: 0,
            trigger: None,
            pending: None,
            corrupt_next_write: false,
            unit: [1, 2, 3, 4],
            layout: vec![1, 3, 1, 5, 1, 11, 16, 0x00, 0xFF, 0x0A, 0x04],
            cut_writes: false,
            fail_writes: false,
            log: vec![],
            out: VecDeque::new(),
        })))
    }

    impl State {
        fn reply(&mut self, feature: u16, f: u8, p: &[u8]) -> Result<Vec<u8>, u8> {
            if let Some((ff, fnum, code)) = self.fail_next
                && (ff, fnum) == (feature, f)
            {
                self.fail_next = None;
                return Err(code);
            }
            if (feature, f) == (F_ONBOARD_PROFILES, 5) {
                let at = (
                    u16::from_be_bytes([p[0], p[1]]),
                    u16::from_be_bytes([p[2], p[3]]),
                );
                if self
                    .trigger
                    .as_ref()
                    .is_some_and(|(sector, _)| at == (*sector, 0))
                {
                    let (_, run) = self.trigger.take().unwrap();
                    run(self);
                }
                if let Some((n, code)) = self.fail_after_reads {
                    self.fail_after_reads = n.checked_sub(1).map(|m| (m, code));
                    if n == 0 {
                        return Err(code);
                    }
                }
            }
            Ok(match (feature, f) {
                (0x0000, 0) => {
                    let id = u16::from_be_bytes([p[0], p[1]]);
                    let i = FEATURES.iter().find(|x| x.0 == id).map_or(0, |x| x.1);
                    vec![i, 0, 0]
                }
                (F_DEVICE_FW, 0) => [&[3][..], &self.unit].concat(),
                (F_DEVICE_FW, 1) => match p[0] {
                    0 => vec![0x01, b'B', b'O', b'T', 0x92, 0x00, 0x00, 0x08, 0x00],
                    1 => vec![
                        0x00, b'M', b'P', b'M', 0x17, 0x00, 0x00, 0x08, 0x01, 0xC0, 0x8D,
                    ],
                    _ => vec![0x05],
                },
                (F_BATTERY_VOLTAGE, 0) => vec![0x10, 0x77, 0x81],
                (F_COLOR_LED_EFFECTS, 1) => vec![p[0], 0x00, p[0] + 1, 4, 0],
                (F_COLOR_LED_EFFECTS, 2) => {
                    vec![p[0], p[1], 0x00, [0x00, 0x01, 0x03, 0x0A][p[1] as usize]]
                }
                (F_COLOR_LED_EFFECTS, 3) => p[..1].to_vec(),
                (F_ADJUSTABLE_DPI, 1) => vec![0x00, 0x00, 0x64, 0xE0, 0x32, 0x64, 0x00],
                (F_REPORT_RATE, 0) => vec![0x8B],
                (F_ONBOARD_PROFILES, 0) => self.layout.clone(),
                (F_ONBOARD_PROFILES, 3) => {
                    self.current = u16::from_be_bytes([p[0], p[1]]);
                    vec![]
                }
                (F_ONBOARD_PROFILES, 2) => vec![self.onboard_mode],
                (F_ONBOARD_PROFILES, 4) => self.current.to_be_bytes().to_vec(),
                (F_ONBOARD_PROFILES, 5) => {
                    let s = u16::from_be_bytes([p[0], p[1]]);
                    let o = u16::from_be_bytes([p[2], p[3]]) as usize;
                    match self.sectors.get(&s) {
                        Some(d) if o <= SECTOR_SIZE - 16 => d[o..o + 16].to_vec(),
                        _ => return Err(0x02),
                    }
                }
                (F_ONBOARD_PROFILES, 6) if self.fail_writes => return Err(0x05),
                (F_ONBOARD_PROFILES, 6) => {
                    assert_eq!(&p[2..6], &[0, 0, 0x00, 0xFF], "offset 0, length 255");
                    self.pending = Some((u16::from_be_bytes([p[0], p[1]]), vec![]));
                    vec![]
                }
                (F_ONBOARD_PROFILES, 7) => {
                    self.pending
                        .as_mut()
                        .ok_or(0x05)?
                        .1
                        .extend_from_slice(&p[..16]);
                    vec![]
                }
                (F_ONBOARD_PROFILES, 8) => {
                    let (s, data) = self.pending.take().ok_or(0x05)?;
                    let mut d: [u8; SECTOR_SIZE] = data[..SECTOR_SIZE].try_into().unwrap();
                    // Like the mouse: a sector without a valid CRC is stored, then refused.
                    let sealed = crc_ok(&d);
                    if std::mem::take(&mut self.corrupt_next_write) {
                        d[100] ^= 0xFF;
                    }
                    self.sectors.insert(s, d);
                    if !sealed {
                        return Err(0x04);
                    }
                    vec![]
                }
                (F_ONBOARD_PROFILES, 0xB) => vec![self.dpi_index],
                (F_ONBOARD_PROFILES, 0xC) => {
                    self.dpi_index = p[0];
                    vec![]
                }
                _ => return Err(0x07),
            })
        }
    }

    impl Write for Fake {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            let mut st = self.0.borrow_mut();
            let feature = if b[2] == 0 {
                0
            } else {
                FEATURES.iter().find(|x| x.1 == b[2]).unwrap().0
            };
            let (f, p) = (b[3] >> 4, &b[4..20]);
            st.log.push((feature, f, p.to_vec()));
            let mut r = vec![0u8; 20];
            r[0] = 0x11;
            r[1] = 0xFF;
            match st.reply(feature, f, p) {
                Ok(params) => {
                    r[2] = b[2];
                    r[3] = b[3];
                    r[4..4 + params.len()].copy_from_slice(&params);
                }
                Err(code) => r[2..6].copy_from_slice(&[0xFF, b[2], b[3], code]),
            }
            if (feature, f) == (F_ONBOARD_PROFILES, 5) && st.foreign > 0 {
                st.foreign -= 1;
                st.out.push_back([&b[..4], &[0x5A; 16]].concat());
            }
            st.out.push_back(r);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for Fake {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let r = self
                .0
                .borrow_mut()
                .out
                .pop_front()
                .ok_or(io::ErrorKind::WouldBlock)?;
            buf[..r.len()].copy_from_slice(&r);
            Ok(r.len())
        }
    }

    /// A test's backup directory, removed when the test ends.
    struct TmpDir(PathBuf);

    impl Drop for TmpDir {
        fn drop(&mut self) {
            // A directory, or the blocker file of the backup-failure test.
            let _ = std::fs::remove_dir_all(&self.0).or_else(|_| std::fs::remove_file(&self.0));
        }
    }

    fn tmp(name: &str) -> TmpDir {
        let d = std::env::temp_dir().join(format!("rgbgui-g502-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        TmpDir(d)
    }

    fn session(name: &str) -> (Session<Fake>, Rc<RefCell<State>>, TmpDir) {
        session_with(name, |_| {})
    }

    /// A session on a fake mouse changed by `tweak` before it is opened.
    fn session_with(
        name: &str,
        tweak: impl FnOnce(&mut State),
    ) -> (Session<Fake>, Rc<RefCell<State>>, TmpDir) {
        let f = fake();
        tweak(&mut f.0.borrow_mut());
        let state = f.0.clone();
        let dir = tmp(name);
        (Session::open(f, dir.0.clone()).unwrap(), state, dir)
    }

    fn find<'a>(c: &'a [Control], id: &str) -> &'a Kind {
        &c.iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("no {id}"))
            .kind
    }

    /// #700: a Save would write 255-byte sectors into a memory of another kind.
    #[test]
    fn another_memory_layout_is_refused_untouched() {
        for (at, bytes) in [(0, &[2][..]), (1, &[2]), (7, &[0x01, 0x00])] {
            let f = fake();
            f.0.borrow_mut().layout[at..at + bytes.len()].copy_from_slice(bytes);
            let dir = tmp("layout");
            let e = Session::open(f.clone(), dir.0.clone())
                .err()
                .expect("refused");
            assert!(
                e.to_string().contains("unsupported onboard-profile layout"),
                "{at}: {e}"
            );
            // 6 to 8: the memory writes
            let st = f.0.borrow();
            assert!(
                !st.log
                    .iter()
                    .any(|(f, n, _)| *f == F_ONBOARD_PROFILES && *n >= 6)
            );
        }
    }

    #[test]
    fn session_reads_the_mouse() {
        let (mut s, st, _tmp) = session("read");
        assert_eq!(s.firmware, "MPM 17.00 B0008");
        assert_eq!(s.effect_ids, [vec![0, 1, 3, 0x0A], vec![0, 1, 3, 0x0A]]);
        let c = s.controls().unwrap();
        assert_eq!(find(&c, "battery"), &Kind::Readout("Full (4215 mV)".into()));
        assert!(matches!(
            find(&c, "dpi3"),
            Kind::Slider {
                value: 1600.0,
                min: 100.0,
                max: 25600.0,
                step: 50.0,
                ..
            }
        ));
        assert!(matches!(
            find(&c, "dpi_active"),
            Kind::Choice { index: Some(2), .. }
        ));
        assert!(
            matches!(find(&c, "rate"), Kind::Choice { index: Some(0), options } if options[0] == "1000 Hz")
        );
        assert!(
            matches!(find(&c, "profile"), Kind::Choice { index: Some(0), options } if options[1] == "Profile 2 (off)")
        );
        let help = |id: &str| c.iter().find(|c| c.id == id).unwrap().help.clone().unwrap();
        assert!(help("profile").contains("can't turn it off again"));
        // as the key list calls it
        assert!(
            help("buttons").contains("Alt and Win"),
            "{}",
            help("buttons")
        );
        let Kind::KeyMap {
            actions, options, ..
        } = find(&c, "buttons")
        else {
            panic!()
        };
        let name = |i: usize| match &actions[i] {
            Some(Action::Named(n)) => options[*n].as_str(),
            a => panic!("{a:?}"),
        };
        assert_eq!(name(8), "Battery indicator");
        assert_eq!(name(5), "DPI shift");
        assert!(!options.iter().any(|o| o.starts_with("Custom")));
        // a second `help` would replace the first
        let help = c.iter().find(|c| c.id == "buttons").unwrap().help.clone();
        let help = help.unwrap();
        assert!(
            help.contains("Save to mouse") && help.contains("A key combination is one key"),
            "{help}"
        );
        let Kind::Macros { macros, steps, .. } = find(&c, "macros") else {
            panic!()
        };
        assert_eq!(macros.len(), 10, "sectors 6-15");
        assert!(
            macros.iter().all(|m| m.steps == Some(vec![]) && !m.bound),
            "all erased"
        );
        assert_eq!(*steps, MACRO_STEPS, "the kinds run live");
        assert!(!c.iter().find(|c| c.id == "save").unwrap().enabled);
        // Reading never writes.
        let writes = |&(f, n): &(u16, u8)| {
            f == F_ONBOARD_PROFILES && [3, 6, 7, 8, 0xC].contains(&n)
                || f == F_COLOR_LED_EFFECTS && n == 3
        };
        assert!(!st.borrow().log.iter().any(|(f, n, _)| writes(&(*f, *n))));
    }

    #[test]
    fn save_backs_up_writes_and_reads_back() {
        let (mut s, st, tmp) = session("save");
        s.set("dpi5", &Value::Number(12345.0)).unwrap(); // snaps to 12350
        s.set("rate", &Value::Index(3)).unwrap(); // 125 Hz
        let vol = actions()
            .iter()
            .position(|(n, _)| n == "Volume up")
            .unwrap();
        s.set("buttons", &Value::Action(8, Action::Named(vol)))
            .unwrap(); // G9
        assert!(s.dirty());
        assert_eq!(
            st.borrow_mut().sectors[&1],
            <[u8; 255]>::try_from(P1).unwrap(),
            "nothing written before Save"
        );
        s.set("save", &Value::Trigger).unwrap();

        let mut want = Profile::from_sector(P1).unwrap();
        want.set_dpi(4, 12350);
        want.set_report_interval_ms(8);
        want.set_binding(8, Binding::Consumer(0x00E9));
        let f = st.borrow();
        assert_eq!(f.sectors[&1], want.sealed());
        // fn6 + 16 x fn7 + fn8, the last chunk padded.
        let writes: Vec<_> = f
            .log
            .iter()
            .filter(|(_, n, _)| (6..=8).contains(n))
            .collect();
        assert_eq!(writes.len(), 18);
        assert_eq!(writes[0].2[..6], [0x00, 0x01, 0x00, 0x00, 0x00, 0xFF]);
        assert_eq!(writes[16].2[..15], want.sealed()[240..255]);
        assert_eq!(writes[16].2[15], 0);
        // No reselect: the firmware reloads the active profile itself.
        assert!(
            !f.log
                .iter()
                .any(|(ff, n, _)| *ff == F_ONBOARD_PROFILES && (*n == 3 || *n == 0xC))
        );
        assert_eq!((f.current, f.dpi_index), (1, 2));
        assert!(!s.dirty());

        let dir = std::fs::read_dir(&tmp.0)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names.pop().unwrap(), UNIT_FILE);
        assert_eq!(std::fs::read(dir.join(UNIT_FILE)).unwrap(), [1, 2, 3, 4]);
        assert_eq!(names.len(), 18, "16 flash sectors and 2 ROM");
        assert_eq!(names[0], "sector-0000.bin");
        assert_eq!(names[15], "sector-000F.bin");
        assert_eq!(names[17], "sector-0101.bin");
        assert_eq!(
            std::fs::read(dir.join("sector-0001.bin")).unwrap(),
            P1,
            "backup holds the old profile"
        );
    }

    #[test]
    fn bad_read_back_restores_the_old_profile() {
        let (mut s, st, _tmp) = session("restore");
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        s.set("led1_effect", &Value::Index(0)).unwrap();
        st.borrow_mut().corrupt_next_write = true;
        let e = s.save().unwrap_err();
        assert!(e.to_string().contains("written back"), "{e}");
        assert_eq!(
            st.borrow_mut().sectors[&1],
            <[u8; 255]>::try_from(P1).unwrap()
        );
        assert!(s.dirty(), "edits survive for another try");
        assert_eq!(s.unlit, [false, true], "the saved lights are back");
    }

    #[test]
    fn guards_refuse_unsafe_edits() {
        let (mut s, st, _tmp) = session("guards");
        let acts = actions();
        let right = acts.iter().position(|(n, _)| n == "Right click").unwrap();
        let e = s
            .set("buttons", &Value::Action(0, Action::Named(right)))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(
            s.set("buttons", &Value::Action(3, Action::Named(acts.len() + 10)))
                .is_err(),
            "past the actions and the 10 macro slots there's no option"
        );
        assert!(s.set("dpi1", &Value::Number(30000.0)).is_err());
        assert!(
            s.write_sector(6, &Profile::from_sector(P2).unwrap().sealed())
                .is_err()
        );
        assert!(
            s.write_sector(0x0101, &Profile::from_sector(P2).unwrap().sealed())
                .is_err()
        );
        let mut bad_crc = Profile::from_sector(P1).unwrap().0;
        bad_crc[0] = 2;
        assert!(s.write_sector(1, &bad_crc).is_err());
        s.set("dpi_default", &Value::Index(4)).unwrap();
        s.staged.set_dpi(4, 0);
        assert!(s.save().is_err(), "default level must not be off");
        assert!(s.select_profile(2).is_err(), "dirty");
        assert!(
            !st.borrow_mut()
                .log
                .iter()
                .any(|(_, n, _)| (6..=8).contains(n)),
            "nothing written"
        );
    }

    /// #485: a level stored as 0 is off. It's shown so, stays so, and can't be used.
    #[test]
    fn a_dpi_level_that_is_off_is_shown_and_kept_off() {
        let (mut s, st, _tmp) = session_with("level-off", |f| {
            let mut p = Profile(f.sectors[&1]);
            p.set_dpi(4, 0);
            f.sectors.insert(1, p.sealed());
        });
        let level5 = |s: &mut Session<_>| {
            let c = s.controls().unwrap();
            let c = c.into_iter().find(|c| c.id == "dpi5").unwrap();
            let Kind::Slider { value, .. } = c.kind else {
                panic!()
            };
            (c.label, value)
        };
        let (label, value) = level5(&mut s);
        assert_eq!(label, "DPI level 5 (off)");
        assert!(value.is_nan(), "{value}");
        let c = s.controls().unwrap();
        for id in ["dpi_active", "dpi_default", "dpi_shift"] {
            let Kind::Choice { options, .. } = find(&c, id) else {
                panic!()
            };
            assert_eq!(options[3..], ["4: 3200 DPI", "5: off"], "{id}");
        }

        let e = s.set("dpi_active", &Value::Index(4)).unwrap_err();
        assert!(e.to_string().contains("DPI level 5 is off"), "{e}");
        assert_eq!(st.borrow().dpi_index, 2);
        for id in ["dpi_default", "dpi_shift"] {
            s.set(id, &Value::Index(4)).unwrap();
            let e = s.save().unwrap_err();
            assert!(e.to_string().contains("DPI level 5 is off"), "{e}");
            s.set("discard", &Value::Trigger).unwrap();
        }

        // another change saved: still off
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        s.save().unwrap();
        let saved = Profile(st.borrow().sectors[&1]);
        assert_eq!((saved.dpi(0), saved.dpi(4)), (500, 0));
        // turned on by moving its slider, and usable once saved
        s.set("dpi5", &Value::Number(1200.0)).unwrap();
        assert_eq!(level5(&mut s), ("DPI level 5".into(), 1200.0));
        s.set("dpi_shift", &Value::Index(4)).unwrap();
        assert!(s.set("dpi_active", &Value::Index(4)).is_err());
        s.save().unwrap();
        s.set("dpi_active", &Value::Index(4)).unwrap();
        assert_eq!(st.borrow().dpi_index, 4);
    }

    #[test]
    fn selecting_a_disabled_profile_enables_it() {
        let (mut s, st, _tmp) = session("select");
        s.set("profile", &Value::Index(1)).unwrap();
        let f = st.borrow();
        assert_eq!(f.current, 2);
        assert_eq!(
            parse_directory(&f.sectors[&0]),
            vec![(1, true), (2, true), (3, false), (4, false), (5, false)]
        );
        assert!(crc_ok(&f.sectors[&0]));
        assert_eq!(s.active, 2);
        assert_eq!(s.staged.0[..], P2[..]);
    }

    #[test]
    fn led_edits_preview_and_stage() {
        let (mut s, st, _tmp) = session("led");
        s.set("led1_effect", &Value::Index(3)).unwrap(); // breathing, keeps period/brightness
        s.set("led1_color", &Value::Color([0x10, 0x20, 0x30]))
            .unwrap();
        s.set("led1_period", &Value::Number(3000.0)).unwrap();
        assert_eq!(
            s.staged.led(1),
            Led::Breathing {
                color: [0x10, 0x20, 0x30],
                period_ms: 3000,
                brightness: 100
            }
        );
        let previews: Vec<_> = st
            .borrow_mut()
            .log
            .iter()
            .filter(|(f, n, _)| *f == F_COLOR_LED_EFFECTS && *n == 3)
            .map(|x| x.2.clone())
            .collect();
        assert_eq!(previews.len(), 3);
        assert_eq!(
            previews[2][..13],
            [1, 3, 0x10, 0x20, 0x30, 0x0B, 0xB8, 0, 100, 0, 0, 0, 0]
        );
        assert!(
            s.set("led0_color", &Value::Color([1, 2, 3])).is_err(),
            "cycle has no colour"
        );
        let c = s.controls().unwrap();
        assert!(c.iter().any(|c| c.id == "led1_color"));
        assert!(!c.iter().any(|c| c.id == "led0_color"));
    }

    /// #698: trying another effect doesn't cost a zone its colour, period and brightness.
    #[test]
    fn an_effect_picked_again_looks_as_before() {
        let (mut s, st, _tmp) = session("led-again");
        let red = Led::Fixed([0xFF, 0, 0]);
        let slow = Led::Breathing {
            color: [0, 0xFF, 0],
            period_ms: 3000,
            brightness: 50,
        };
        let pick = |s: &mut Session<Fake>, effect| {
            s.set("led1_effect", &Value::Index(effect)).unwrap();
            s.staged.led(1)
        };
        // off, fixed, colour cycle, breathing
        for (led, effect, others) in [(red, 1, [0, 2, 3]), (slow, 3, [0, 1, 2])] {
            for other in others {
                s.staged.set_led(1, led);
                assert_ne!(pick(&mut s, other), led);
                assert_eq!(pick(&mut s, effect), led, "after effect {other}");
            }
        }
        // the other zone has its own
        s.set("led0_effect", &Value::Index(0)).unwrap();
        s.set("led0_effect", &Value::Index(1)).unwrap();
        assert_eq!(s.staged.led(0), Led::Fixed([0xFF; 3]));
        // and so has another profile
        s.set("discard", &Value::Trigger).unwrap();
        s.staged.set_led(1, red);
        pick(&mut s, 0);
        s.set("discard", &Value::Trigger).unwrap();
        let mut two = Profile(st.borrow().sectors[&2]);
        two.set_led(1, Led::Off);
        st.borrow_mut().sectors.insert(2, two.sealed());
        s.set("profile", &Value::Index(1)).unwrap();
        assert_eq!(pick(&mut s, 1), Led::Fixed([0xFF; 3]));
        // the factory profile, too
        s.staged.set_led(1, slow);
        pick(&mut s, 0);
        s.stage_factory().unwrap();
        s.staged.set_led(1, Led::Off);
        assert_eq!(pick(&mut s, 1), Led::Fixed([0xFF; 3]));
    }

    /// Profile 1 with a look of its own: neither the factory's nor a scene's.
    fn red_lights(f: &mut State) {
        let mut p = Profile(f.sectors[&1]);
        for z in 0..ZONES {
            p.set_led(z, Led::Fixed([0xFF, 0, 0]));
        }
        f.sectors.insert(1, p.sealed());
    }

    /// #866: the bytes the page doesn't show come back too, and then nothing is unsaved.
    #[test]
    fn an_effect_picked_again_has_its_old_bytes() {
        let wave = [0x0A, 1, 2, 3, 0x0B, 0xB8, 2, 0x32, 0, 0, 7];
        let ramp = [0x01, 1, 2, 3, 5, 0, 0, 0, 0, 0, 0];
        // the profile's own colour cycle has brightness byte 0, which means 100 %
        let own = Profile(P1.try_into().unwrap()).led_bytes(0);
        assert_eq!((own[0], own[8]), (0x03, 0));
        for (name, bytes, effect) in [("wave", wave, 3), ("ramp", ramp, 1), ("own", own, 2)] {
            let (mut s, _st, _tmp) = session_with(name, |f| {
                let mut p = Profile(f.sectors[&1]);
                p.set_led(0, Led::Other(bytes));
                f.sectors.insert(1, p.sealed());
            });
            s.set("led0_effect", &Value::Index(0)).unwrap();
            assert!(s.dirty());
            s.set("led0_effect", &Value::Index(effect)).unwrap();
            assert_eq!(s.staged.led_bytes(0), bytes, "{name}");
            assert!(!s.dirty(), "{name}");
        }
    }

    /// #866: a look the mouse can't have shown is told, also after another profile or program.
    #[test]
    fn lights_changed_while_the_mouse_was_away_are_told() {
        let told = Kind::Readout(UNSAVED_LIGHTS.into());
        for (id, value, before) in [
            ("led1_effect", Value::Index(0), false),
            ("led1_effect", Value::Index(0), true),
            ("factory", Value::Trigger, false),
        ] {
            for host in [false, true] {
                let (mut s, st, _tmp) = session_with("away-lights", red_lights);
                s.set("dpi1", &Value::Number(500.0)).unwrap();
                if before {
                    s.set(id, &value).unwrap();
                }
                match host {
                    true => st.borrow_mut().onboard_mode = 2,
                    false => st.borrow_mut().current = 2,
                }
                s.controls().unwrap();
                if !before {
                    s.set(id, &value).unwrap();
                    s.controls().unwrap();
                }
                let sent = led_frames(&st);
                st.borrow_mut().onboard_mode = 1;
                st.borrow_mut().current = 1;
                assert_eq!(
                    status(&s.controls().unwrap()),
                    &told,
                    "{id} {before} {host}"
                );
                assert_eq!(led_frames(&st), sent, "nothing sent by itself");
                s.save().unwrap();
                let page = s.controls().unwrap();
                assert_eq!(status(&page), &Kind::Readout("Saved".into()));
            }
        }
    }

    /// #866: a scene the profile holds already is no unsaved change.
    #[test]
    fn a_saved_scene_isnt_called_unsaved() {
        let unsaved = |s: &Session<Fake>, scene: &Scene| match s.scene(scene).fit {
            crate::model::Fit::Exact => false,
            crate::model::Fit::Close(why) => why.contains("not saved to the mouse"),
            fit => panic!("{fit:?}"),
        };
        for scene in [
            Scene::Off,
            Scene::Static([1, 2, 3]),
            Scene::Rainbow,
            Scene::TwoColour([255, 0, 0], [0, 0, 255]),
        ] {
            let (mut s, _st, _tmp) = session_with("saved-scene", red_lights);
            let show = |s: &mut Session<Fake>| {
                for (id, v) in s.scene(&scene).changes {
                    s.set(&id, &v).unwrap();
                }
            };
            // before the first one is staged, too: it says what the changes leave
            assert!(unsaved(&s, &scene), "{scene:?}");
            show(&mut s);
            assert!(s.dirty() && unsaved(&s, &scene));
            s.save().unwrap();
            assert!(!unsaved(&s, &scene), "{scene:?}");
            show(&mut s);
            assert!(!s.dirty(), "{scene:?}");
            // another look, not saved, and then the saved scene again
            s.set("led0_effect", &Value::Index(0)).unwrap();
            s.set("led0_effect", &Value::Index(3)).unwrap();
            assert!(!unsaved(&s, &scene), "{scene:?}");
            // something else is unsaved
            s.set("dpi1", &Value::Number(500.0)).unwrap();
            assert!(unsaved(&s, &scene));
        }
    }

    /// #899: profile 1 stores Colour cycle with brightness 00, and the app writes 64 for 100 %.
    #[test]
    fn a_look_that_equals_the_saved_one_is_the_saved_one() {
        let edits: [&[(&str, Value)]; 3] = [
            &[
                ("led1_effect", Value::Index(3)),
                ("led1_brightness", Value::Number(50.0)),
            ],
            &[
                ("led0_effect", Value::Index(3)),
                ("led0_period", Value::Number(3000.0)),
            ],
            &[("led0_brightness", Value::Number(50.0))],
        ];
        for edit in edits {
            let (mut s, _st, _tmp) = session("saved-look");
            for (id, v) in edit {
                s.set(id, v).unwrap();
            }
            assert!(s.dirty());
            let plan = s.scene(&Scene::Rainbow);
            if let crate::model::Fit::Close(why) = &plan.fit {
                assert!(!why.contains("not saved to the mouse"), "{why}");
            }
            for (id, v) in plan.changes {
                s.set(&id, &v).unwrap();
            }
            assert!(!s.dirty(), "{edit:?}");
        }
        // by hand, too
        let (mut s, _st, _tmp) = session("saved-look");
        for b in [50.0, 100.0] {
            s.set("led0_brightness", &Value::Number(b)).unwrap();
        }
        assert!(!s.dirty());
        assert_eq!(
            s.staged.led_bytes(0),
            [3, 0, 0, 0, 0, 0, 0x1F, 0x40, 0, 0, 0]
        );
    }

    /// #899: with the bytes of libratbag and Solaar G-Shift may not work (#97).
    #[test]
    fn g_shift_picked_again_goes_in_the_factory_form() {
        let g_shift = Action::Named(actions().iter().position(|(n, _)| n == "G-Shift").unwrap());
        let other = Action::Keys(vec![0x0007_0004]);
        let good = [0x90, 0x0B, 0, 0];
        for word in [[0x90, 0x0B, 0xFF, 0], good] {
            for first in [None, Some(&other)] {
                let (mut s, _st, _tmp) = session_with("g-shift", |f| {
                    let mut p = Profile(f.sectors[&1]);
                    p.0[P_BUTTONS + 4 * 8..][..4].copy_from_slice(&word);
                    f.sectors.insert(1, p.sealed());
                });
                if let Some(first) = first {
                    s.set_action(false, 8, first).unwrap();
                }
                s.set_action(false, 8, &g_shift).unwrap();
                assert_eq!(s.staged.binding_word(8, false), good);
                assert_eq!(s.dirty(), word != good);
            }
        }
    }

    /// #866: after a restart the mouse may still show a scene: Discard shows the saved lighting.
    #[test]
    fn discard_shows_the_saved_lights_with_nothing_unsaved() {
        let (mut s, st, _tmp) = session("discard-saved");
        let page = s.controls().unwrap();
        let discard = page.iter().find(|c| c.id == "discard").unwrap();
        assert!(discard.enabled && !s.dirty());
        assert_eq!(led_frames(&st), 0);
        s.set("discard", &Value::Trigger).unwrap();
        assert_eq!(led_frames(&st), ZONES);
        assert!(no_writes(&st));
    }

    #[test]
    fn factory_settings_stage_the_rom_profile() {
        let (mut s, st, _tmp) = session("factory");
        // The UI asks first, naming what it replaces and that Save writes it (#241).
        let c = s.controls().unwrap();
        let ask = c
            .iter()
            .find(|c| c.id == "factory")
            .unwrap()
            .confirm
            .clone();
        let ask = ask.expect("a confirm");
        // The whole ROM sector is staged: rate (byte 0), DPI, both banks, name, lighting.
        for what in [
            "report rate",
            "DPI levels",
            "G-Shift buttons",
            "lighting",
            "name",
        ] {
            assert!(ask.contains(what), "{what}: {ask}");
        }
        for what in ["lights can change at once", "Save to mouse", "Discard"] {
            assert!(ask.contains(what), "{what}: {ask}");
        }
        s.set("factory", &Value::Trigger).unwrap();
        assert_eq!(s.staged.0[..253], P2[..253]);
        // both zones show it at once (#735), and nothing is stored
        let shown = |f: &(u16, u8, Vec<u8>)| (f.0, f.1) == (F_COLOR_LED_EFFECTS, 3);
        assert_eq!(st.borrow().log.iter().filter(|f| shown(f)).count(), 2);
        assert!(no_writes(&st));
        s.save().unwrap();
        assert!(crc_ok(&st.borrow_mut().sectors[&1]));
        assert_eq!(st.borrow_mut().sectors[&1][..], P2[..]);
    }

    /// #1071: each button gets what the ROM's profile has for it, in its own bank, and Save alone
    /// writes it.
    #[test]
    fn a_buttons_own_function_is_the_factory_profiles() {
        let own = Action::Named(actions().len());
        // the factory's G-Shift bank has nothing on G7; here it has, to tell the banks apart
        let (mut s, st, _tmp) = session_with("own", |f| {
            let rom = f.sectors.get_mut(&0x0101).unwrap();
            rom[P_GSHIFT + 6 * 4..][..4].copy_from_slice(&Binding::Mouse(0x04).encode());
        });
        let Kind::KeyMap { options, .. } = s.key_map(false) else {
            panic!()
        };
        assert_eq!(options[actions().len()], OWN_FUNCTION);
        let rom = Profile(st.borrow().sectors[&0x0101]);
        for (map, gshift) in [("buttons", false), ("gshift_buttons", true)] {
            for i in 0..BUTTONS {
                if gshift || i > 0 {
                    let other = Action::Keys(vec![0x0007_0004]);
                    s.set(map, &Value::Action(i, other)).unwrap();
                    assert_ne!(
                        s.staged.binding_word(i, gshift),
                        rom.binding_word(i, gshift)
                    );
                }
                s.set(map, &Value::Action(i, own.clone())).unwrap();
                let (now, want) = (
                    s.staged.binding_word(i, gshift),
                    rom.binding_word(i, gshift),
                );
                assert_eq!(Binding::decode(&now), Binding::decode(&want), "{map} {i}");
            }
        }
        let Kind::KeyMap { actions: shown, .. } = s.key_map(false) else {
            panic!()
        };
        assert!(!shown.contains(&Some(own)), "each shows what it does");
        assert!(no_writes(&st));
        s.save().unwrap();
        assert!(crc_ok(&st.borrow().sectors[&1]));
        assert_eq!(st.borrow().sectors[&0x0101], rom.0, "only read");
    }

    #[test]
    fn without_a_factory_profile_a_button_stays_as_it_is() {
        for dir in [[0xFF; 4], [0x00, 0x02, 0x01, 0xFF]] {
            let (mut s, st, _tmp) = session_with("no-own", |f| {
                f.sectors.get_mut(&ROM_BASE).unwrap()[..4].copy_from_slice(&dir);
            });
            let before = s.staged.clone();
            let own = Value::Action(6, Action::Named(actions().len()));
            let e = s.set("buttons", &own).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
            assert!(e.to_string().contains("no factory settings"), "{e}");
            assert!(s.set("factory", &Value::Trigger).is_err());
            assert!(s.staged == before && no_writes(&st));
        }
    }

    fn no_writes(st: &Rc<RefCell<State>>) -> bool {
        !st.borrow()
            .log
            .iter()
            .any(|(f, n, _)| *f == F_ONBOARD_PROFILES && [3, 6, 7, 8, 0xC].contains(n))
    }

    #[test]
    fn host_mode_is_read_only() {
        let (mut s, st, _tmp) = session_with("host", |f| f.onboard_mode = 2);
        s.set("dpi1", &Value::Number(500.0)).unwrap(); // staging still works
        for (id, v) in [
            ("save", Value::Trigger),
            ("profile", Value::Index(1)),
            ("dpi_active", Value::Index(0)),
        ] {
            let e = s.set(id, &v).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{id}");
            assert!(e.to_string().contains("host mode"), "{id}: {e}");
        }
        let c = s.controls().unwrap();
        assert!(matches!(find(&c, "status"), Kind::Readout(r) if r.starts_with("Read-only")));
        assert!(!c.iter().find(|c| c.id == "save").unwrap().enabled);
        assert!(no_writes(&st));
    }

    #[test]
    fn bad_crc_is_read_only() {
        let (mut s, st, _tmp) = session_with("crc", |f| f.sectors.get_mut(&1).unwrap()[100] ^= 1);
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        assert!(s.save().unwrap_err().to_string().contains("CRC"));
        let (mut s2, st2, _tmp2) =
            session_with("dircrc", |f| f.sectors.get_mut(&0).unwrap()[40] ^= 1);
        assert!(
            s2.select_profile(2)
                .unwrap_err()
                .to_string()
                .contains("CRC")
        );
        assert!(no_writes(&st) && no_writes(&st2));
    }

    #[test]
    fn save_refuses_a_profile_changed_on_the_mouse() {
        let (mut s, st, _tmp) = session("changed");
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        st.borrow_mut().sectors.get_mut(&1).unwrap()[3] = 0x20; // another tool wrote it
        let e = s.save().unwrap_err();
        assert!(e.to_string().contains("changed on the mouse"), "{e}");
        assert!(no_writes(&st));
        s.set("discard", &Value::Trigger).unwrap();
        assert!(!s.dirty());
        assert_eq!(s.flash.0[3], 0x20, "discard reloads from the mouse");
    }

    #[test]
    fn failed_directory_write_restores_it() {
        let (mut s, st, _tmp) = session("dirfail");
        st.borrow_mut().corrupt_next_write = true;
        let e = s.select_profile(2).unwrap_err();
        assert!(e.to_string().contains("written back"), "{e}");
        assert_eq!(&st.borrow().sectors[&0][..], DIR);
        assert_eq!(st.borrow().current, 1, "no switch after a failed write");
    }

    #[test]
    fn led_edits_keep_unmodelled_bytes() {
        let mut p = Profile::from_sector(P1).unwrap();
        // Breathing with waveform 2 (square) in byte 6 and a stray byte 10.
        let raw = [0x0A, 1, 2, 3, 0x0B, 0xB8, 2, 50, 0, 0, 7];
        p.0[208..219].copy_from_slice(&raw);
        p.set_led(
            0,
            Led::Breathing {
                color: [1, 2, 3],
                period_ms: 4000,
                brightness: 50,
            },
        );
        assert_eq!(p.led_bytes(0), [0x0A, 1, 2, 3, 0x0F, 0xA0, 2, 50, 0, 0, 7]);
        // A different effect starts from zeros.
        p.set_led(0, Led::Fixed([9, 9, 9]));
        assert_eq!(p.led_bytes(0), [1, 9, 9, 9, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn dirty_ignores_the_crc_and_bad_indices_are_refused() {
        let (mut s, _st, _tmp) = session("dirty");
        s.staged.0[253] ^= 0xFF;
        assert!(!s.dirty());
        assert!(s.set("profile", &Value::Index(5)).is_err());
        assert!(s.set("profile", &Value::Index(usize::MAX)).is_err());
    }

    /// The fake mouse behind a cable: while `lost`, every write fails as after an unplug.
    struct Cable(Fake, Rc<std::cell::Cell<bool>>);

    impl Write for Cable {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            if self.0.0.borrow().cut_writes && b[3] >> 4 == 7 {
                self.1.set(true);
            }
            match self.1.get() {
                true => Err(io::Error::from_raw_os_error(libc::ENODEV)),
                false => self.0.write(b),
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for Cable {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            self.0.read(b)
        }
    }

    /// The driver's session and what it keeps between two, on a mouse whose cable can go.
    struct Cabled {
        session: Option<Session<Cable>>,
        kept: Kept,
        mouse: Fake,
        lost: Rc<std::cell::Cell<bool>>,
        dir: TmpDir,
    }

    impl Cabled {
        fn new(name: &str) -> Cabled {
            let (session, kept, lost) = (None, Kept::default(), Default::default());
            Cabled {
                session,
                kept,
                mouse: fake(),
                lost,
                dir: tmp(name),
            }
        }
        fn with<R>(
            &mut self,
            f: impl FnOnce(&mut Session<Cable>) -> io::Result<R>,
        ) -> io::Result<R> {
            let open = || {
                let cable = Cable(self.mouse.clone(), self.lost.clone());
                Session::open(cable, self.dir.0.clone())
            };
            with_session(&mut self.session, &mut self.kept, open, f)
        }
        fn page(&mut self) -> Vec<Control> {
            self.with(|s| s.page()).unwrap()
        }
        fn press(&mut self, id: &str, value: Value) -> io::Result<()> {
            self.with(|s| s.command(id, &value))
        }
        /// Two refreshes without the mouse, `meanwhile`, then it answers again.
        fn drop_out(&mut self, meanwhile: impl FnOnce(&mut State)) {
            self.lost.set(true);
            assert!(self.with(|s| s.page()).is_err());
            assert!(self.with(|s| s.page()).is_err(), "nor can it be reopened");
            meanwhile(&mut self.mouse.0.borrow_mut());
            self.lost.set(false);
        }
        fn dpi1(&self, profile: u16) -> u16 {
            Profile(self.mouse.0.borrow().sectors[&profile]).dpi(0)
        }
    }

    fn status(page: &[Control]) -> &Kind {
        find(page, "status")
    }

    #[test]
    fn unsaved_edits_survive_a_lost_connection() {
        let mut m = Cabled::new("lost-edits");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.drop_out(|_| {});
        let page = m.page();
        assert_eq!(status(&page), &Kind::Readout("Unsaved changes".into()));
        assert!(
            matches!(find(&page, "dpi1@1"), Kind::Slider { value, .. } if *value == 1200.0),
            "the edit is still shown"
        );
        assert_ne!(m.dpi1(1), 1200);
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(m.dpi1(1), 1200);
        assert_eq!(status(&m.page()), &Kind::Readout("Saved".into()));
        // saved, so the next dropout has nothing to bring back
        m.drop_out(|_| {});
        m.page();
        assert!(!m.session.as_ref().unwrap().dirty());
    }

    #[test]
    fn a_save_queued_over_a_lost_connection_really_saves() {
        let mut m = Cabled::new("lost-save");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.drop_out(|_| {});
        m.press("save@1", Value::Trigger).unwrap(); // before any read
        assert_eq!(m.dpi1(1), 1200);
    }

    #[test]
    fn unsaved_edits_stay_with_their_profile_when_the_mouse_returns_on_another() {
        let mut m = Cabled::new("lost-other");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.drop_out(|f| f.current = 2);
        let two = m.mouse.0.borrow().sectors[&2];
        assert_eq!(says(&mut m), "Unsaved changes; the mouse is on profile 2");
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(m.dpi1(1), 1200);
        assert_eq!(m.mouse.0.borrow().sectors[&2], two);
    }

    #[test]
    fn a_damaged_other_profile_doesnt_stop_a_save_of_the_kept_one() {
        let mut m = Cabled::new("lost-damaged");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.drop_out(|f| {
            f.current = 2;
            f.sectors.get_mut(&2).unwrap()[100] ^= 1;
        });
        let two = m.mouse.0.borrow().sectors[&2];
        assert_eq!(says(&mut m), "Unsaved changes; the mouse is on profile 2");
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(m.dpi1(1), 1200);
        // the page follows the mouse again, and that profile stays read-only
        let page = m.page();
        assert!(
            matches!(status(&page), Kind::Readout(t) if t.contains("profile 2") && t.contains("damaged"))
        );
        m.press("dpi1@2", Value::Number(1200.0)).unwrap();
        m.press("save@2", Value::Trigger).unwrap_err();
        assert_eq!(m.mouse.0.borrow().sectors[&2], two);
        // a damaged directory still stops everything
        let mut m = Cabled::new("lost-directory");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.drop_out(|f| {
            f.current = 2;
            f.sectors.get_mut(&0).unwrap()[200] ^= 1;
        });
        m.press("save@1", Value::Trigger).unwrap_err();
        assert_ne!(m.dpi1(1), 1200);
    }

    /// #447
    #[test]
    fn edits_count_as_unsaved_but_lights_dont() {
        let lost = |m: &Cabled| unsaved(&m.session, &m.kept).is_some();
        let mut m = Cabled::new("quit-unsaved");
        // the alternate LED slots in use, which every LED change writes too
        let mut p = Profile(m.mouse.0.borrow().sectors[&1]);
        p.0[P_LEDS + 11 * ZONES..P_LEDS + 2 * 11 * ZONES].fill(1);
        m.mouse.0.borrow_mut().sectors.insert(1, p.sealed());
        m.page();
        for scene in [
            Scene::Off,
            Scene::Static([1, 2, 3]),
            Scene::Rainbow,
            Scene::TwoColour([1, 2, 3], [4, 5, 6]),
        ] {
            for (control, value) in scene_plan(&scene, None, false).changes {
                m.press(&control, value).unwrap();
            }
            assert!(
                m.session.as_ref().unwrap().dirty() && !lost(&m),
                "{scene:?}"
            );
        }
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        assert!(lost(&m));
        // unplugged: the edits are kept, so quitting still loses them
        m.lost.set(true);
        assert!(m.with(|s| s.page()).is_err());
        assert!(m.session.is_none() && lost(&m));
        m.lost.set(false);
        m.press("save@1", Value::Trigger).unwrap();
        assert!(!lost(&m));
        // each other kind of edit, until it's saved or discarded
        let key = || Value::Action(5, Action::Keys(vec![0x0007_0004]));
        for (control, value) in [
            ("rate@1", Value::Index(3)),
            ("buttons@1", key()),
            ("gshift_buttons@1", key()),
        ] {
            for end in ["discard", "save@1"] {
                m.press(control, value.clone()).unwrap();
                assert!(lost(&m), "{control}");
                m.press(end, Value::Trigger).unwrap();
                assert!(!lost(&m), "{control} after {end}");
            }
        }
    }

    /// #447
    #[test]
    fn a_half_written_profile_counts_as_unsaved_until_its_repaired() {
        let lost = |m: &Cabled| unsaved(&m.session, &m.kept).is_some();
        let mut m = cut_off_save("quit-cut", half);
        assert!(lost(&m), "while it's unplugged");
        m.page();
        assert!(lost(&m));
        m.press("save@1", Value::Trigger).unwrap();
        assert!(!lost(&m));
    }

    #[test]
    fn a_profile_changed_during_the_dropout_isnt_overwritten() {
        let mut m = Cabled::new("lost-changed");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.drop_out(|f| {
            let mut p = Profile(f.sectors[&1]);
            p.set_dpi(1, 900);
            f.sectors.insert(1, p.sealed());
        });
        let theirs = m.mouse.0.borrow().sectors[&1];
        let e = m.press("save@1", Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("changed on the mouse"), "{e}");
        assert_eq!(m.mouse.0.borrow().sectors[&1], theirs);
        assert_eq!(status(&m.page()), &Kind::Readout("Unsaved changes".into()));
        m.press("discard", Value::Trigger).unwrap(); // the way out
        assert!(matches!(find(&m.page(), "dpi2@1"), Kind::Slider { value, .. } if *value == 900.0));
    }

    #[test]
    fn the_status_says_why_the_lights_differ_from_the_page() {
        let says = |m: &mut Cabled, what: &str| match status(&m.page()) {
            Kind::Readout(t) => assert!(t.contains(what), "{t}"),
            k => panic!("{k:?}"),
        };
        let mut m = Cabled::new("lost-lights");
        m.press("led0_effect@1", Value::Index(1)).unwrap();
        m.press("led1_effect@1", Value::Index(1)).unwrap();
        assert_eq!(status(&m.page()), &Kind::Readout("Unsaved changes".into()));
        m.drop_out(|_| {});
        let sent = led_frames(&m.mouse.0);
        says(&mut m, "may not show them");
        assert_eq!(led_frames(&m.mouse.0), sent, "nothing sent by itself");
        // each zone shows again with its next edit; the reason goes with the last one
        m.press("led0_effect@1", Value::Index(3)).unwrap();
        says(&mut m, "may not show them");
        m.press("led1_effect@1", Value::Index(3)).unwrap();
        assert_eq!(status(&m.page()), &Kind::Readout("Unsaved changes".into()));
        m.mouse.0.borrow_mut().current = 2;
        says(&mut m, "on profile 2");
        m.mouse.0.borrow_mut().current = 1;
        m.drop_out(|_| {});
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(status(&m.page()), &Kind::Readout("Saved".into()));
    }

    /// The connection goes in the middle of a Save, so the old contents can't go back either.
    fn cut_off_save(name: &str, after: impl FnOnce(&mut State, [u8; SECTOR_SIZE])) -> Cabled {
        let mut m = Cabled::new(name);
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        let new = m.session.as_ref().unwrap().staged.sealed();
        m.mouse.0.borrow_mut().cut_writes = true;
        let e = m.press("save@1", Value::Trigger).unwrap_err();
        assert!(e.to_string().contains("A backup is in"), "{e}");
        m.mouse.0.borrow_mut().cut_writes = false;
        m.drop_out(|f| after(f, new));
        m
    }

    #[test]
    fn a_cut_off_save_that_left_the_old_profile_can_be_saved_again() {
        let mut m = cut_off_save("cut-old", |_, _| {});
        assert_eq!(status(&m.page()), &Kind::Readout("Unsaved changes".into()));
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(m.dpi1(1), 1200);
    }

    /// The first half of the new profile over the old one, as a Save that was cut off may leave.
    fn half(f: &mut State, new: [u8; SECTOR_SIZE]) {
        f.sectors.get_mut(&1).unwrap()[..128].copy_from_slice(&new[..128]);
        assert!(!crc_ok(&f.sectors[&1]));
    }

    fn says(m: &mut Cabled) -> String {
        match status(&m.page()) {
            Kind::Readout(t) => t.clone(),
            k => panic!("{k:?}"),
        }
    }

    /// The flash writes (memoryAddrWrite, memoryWrite, memoryWriteEnd) since request `from`.
    fn writes(m: &Cabled, from: usize) -> Vec<(u8, Vec<u8>)> {
        let st = m.mouse.0.borrow();
        let of = |(f, n, p): &(u16, u8, Vec<u8>)| {
            (*f == F_ONBOARD_PROFILES && (6..=8).contains(n)).then(|| (*n, p.clone()))
        };
        st.log[from..].iter().filter_map(of).collect()
    }

    fn sent(m: &Cabled) -> usize {
        m.mouse.0.borrow().log.len()
    }

    /// Every backup folder's copy of profile 1, oldest first, by its folder.
    fn backups(m: &Cabled) -> Vec<(String, Vec<u8>)> {
        let dirs = std::fs::read_dir(&m.dir.0).unwrap();
        let mut v: Vec<_> = dirs
            .map(|d| d.unwrap().path())
            .map(|p| {
                (
                    p.display().to_string(),
                    std::fs::read(p.join("sector-0001.bin")).unwrap(),
                )
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_half_written_profile_is_repaired_by_saving_again() {
        let mut normal = Cabled::new("cut-normal");
        normal.press("dpi1@1", Value::Number(1200.0)).unwrap();
        let from = sent(&normal);
        normal.press("save@1", Value::Trigger).unwrap();
        let normal = writes(&normal, from);
        assert_eq!(normal.len(), 18);

        // back on the same profile, on another, or, as it can't run this one, on the ROM's
        for current in [1, 2, ROM_BASE + 1] {
            let mut m = cut_off_save("cut-repair", |f, new| {
                half(f, new);
                f.current = current;
            });
            let old = backups(&m);
            assert!(old.len() == 1 && old[0].1 == P1);
            let text = says(&mut m);
            for part in ["cut off", "profile 1", "Save to mouse again", &old[0].0] {
                assert!(text.contains(part), "no {part:?}: {text}");
            }
            // only Save works, and says so
            let page = m.page();
            let on: Vec<_> = page
                .iter()
                .filter(|c| c.enabled && !matches!(c.kind, Kind::Readout(_)))
                .map(|c| c.id.as_str())
                .collect();
            assert_eq!(on, ["save@1", "buttons@1", "gshift_buttons@1"]);
            for (id, value) in [
                ("discard", Value::Trigger),
                ("factory@1", Value::Trigger),
                ("profile", Value::Index(2)),
                ("dpi1@1", Value::Number(500.0)),
                (
                    "buttons@1",
                    Value::Action(5, Action::Keys(vec![0x0007_0004])),
                ),
                ("led0_effect", Value::Index(0)), // a scene's
            ] {
                let e = m.press(id, value).unwrap_err().to_string();
                assert!(e.contains("save first") || id == "led0_effect", "{id}: {e}");
            }
            let broken = m.mouse.0.borrow().sectors[&1];
            let from = sent(&m);
            m.press("save@1", Value::Trigger).unwrap();
            assert_eq!(writes(&m, from), normal, "the frames of a normal Save");
            assert_eq!(m.dpi1(1), 1200);
            // the broken contents went into a backup of their own
            let new = backups(&m);
            assert!(new.len() == 2 && new[0] == old[0] && new[1].1 == broken);
            m.mouse.0.borrow_mut().current = 1;
            assert_eq!(says(&mut m), "Saved");
        }
    }

    /// A macro that types one key, as the page sends it and as its sector holds it.
    fn one_key(usage: u32) -> (Value, [u8; SECTOR_SIZE]) {
        let steps: Vec<_> = [true, false].map(|down| Step::Key { usage, down }).into();
        let bytes = encode_macro(&steps_to_ops(&steps).unwrap());
        let m = Macro {
            name: "Macro 1".into(),
            repeat: None,
            steps: Some(steps),
            bound: false,
        };
        let mut sector = [0xFF; SECTOR_SIZE];
        sector[..bytes.len()].copy_from_slice(&bytes);
        seal(&mut sector);
        (Value::Macro(0, m), sector)
    }

    /// The backed-up copies of the first macro sector, by file name.
    fn macro_backups(m: &Cabled) -> Vec<(String, Vec<u8>)> {
        copies(m, 6)
    }

    /// Every backed up copy of `sector`: file name and contents.
    fn copies(m: &Cabled, sector: u16) -> Vec<(String, Vec<u8>)> {
        let dirs = std::fs::read_dir(&m.dir.0).unwrap();
        let mut v: Vec<_> = dirs
            .flat_map(|d| std::fs::read_dir(d.unwrap().path()).unwrap())
            .map(|f| f.unwrap().path())
            .map(|f| {
                let name = f.file_name().unwrap().to_str().unwrap().to_string();
                (name, std::fs::read(f).unwrap())
            })
            .filter(|(name, _)| name.starts_with(&format!("sector-{sector:04X}")))
            .collect();
        v.sort();
        v
    }

    // another program changed the slot after the page read it (#365)
    #[test]
    fn a_macro_the_page_didnt_show_isnt_overwritten() {
        let mut m = Cabled::new("macro-changed");
        let [a, b, c, d] = [4, 5, 6, 7].map(|k| one_key(0x0007_0000 + k));
        let slot = |m: &Cabled| m.mouse.0.borrow().sectors[&6];
        let other_writes = |m: &Cabled, sector| {
            m.mouse.0.borrow_mut().sectors.insert(6, sector);
        };
        let refused = |m: &mut Cabled, v: &Value, why: &str| {
            let (from, before) = (sent(m), slot(m));
            let e = m.press("macros", v.clone()).unwrap_err().to_string();
            assert!(e.contains(why) && e.contains("save again"), "{e}");
            assert_eq!(writes(m, from), []);
            assert_eq!(slot(m), before);
        };
        m.page();
        m.press("macros", a.0.clone()).unwrap(); // over an empty slot; the session's backup
        m.page();
        other_writes(&m, b.1);
        refused(&mut m, &c.0, "Macro 1 has changed on the mouse");
        // the page shows the other one now; it changes once more
        m.page();
        other_writes(&m, d.1);
        refused(&mut m, &c.0, "Macro 1 has changed on the mouse");
        m.page();
        m.press("macros", c.0.clone()).unwrap();
        assert_eq!(slot(&m), c.1);
        let kept = macro_backups(&m);
        assert!(kept.iter().any(|k| k.1 == d.1), "what it replaced");
        assert!(kept.iter().all(|k| k.1 != b.1), "never replaced by the app");
        // emptied by the other program, or already the same: nothing to lose, so not refused
        m.page();
        other_writes(&m, sealed_macro(&[]));
        m.press("macros", a.0.clone()).unwrap();
        assert_eq!(slot(&m), a.1);
        m.page();
        other_writes(&m, b.1);
        let from = sent(&m);
        m.press("macros", b.0.clone()).unwrap();
        assert_eq!(writes(&m, from), []);
        // a Save queued over a replug: the page hasn't shown this mouse's macros yet
        m.page();
        m.drop_out(|_| {});
        refused(&mut m, &c.0, "Macro 1 wasn't loaded yet");
        m.page();
        m.press("macros", c.0.clone()).unwrap();
        assert_eq!(slot(&m), c.1);
    }

    /// #367: the page showed A; the mouse went away, got B from another program and came back
    /// before the next read; the user saves C.
    #[test]
    fn a_macro_saved_over_a_replug_replaces_only_what_the_page_showed() {
        let mut m = Cabled::new("macro-replug");
        let [a, b, c] = [4, 5, 6].map(|k| one_key(0x0007_0000 + k));
        m.page();
        m.press("macros", a.0).unwrap();
        m.page();
        m.mouse.0.borrow_mut().sectors.insert(6, b.1);
        let from = sent(&m);
        // on the dead handle, and again when no read came in between
        m.lost.set(true);
        let e = m.press("macros", c.0.clone()).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENODEV));
        m.lost.set(false);
        let e = m.press("macros", c.0.clone()).unwrap_err().to_string();
        assert!(e.contains("nothing was saved"), "{e}");
        assert_eq!(writes(&m, from), []);
        // the page has shown B: replaced, with a backup
        m.page();
        m.press("macros", c.0).unwrap();
        assert_eq!(m.mouse.0.borrow().sectors[&6], c.1);
        assert!(macro_backups(&m).iter().any(|k| k.1 == b.1));
    }

    #[test]
    fn two_mice_have_their_own_ids_whatever_order_they_are_found_in() {
        for swapped in [false, true] {
            let nodes = hidraw::tests::Tree::new("mice").two(swapped);
            // a mouse alone is looked for on any port, so one is on a cable here
            let sys = fake_sys("two");
            fake_cable(&sys, 9);
            let two: Vec<_> = mice(&sys, nodes.clone())
                .iter()
                .map(|m| (m.id(), m.node.as_ref().unwrap().phys.clone()))
                .collect();
            let [first, second] = ["usb-11/input2", "usb-12/input2"].map(String::from);
            let want = [
                ("g502:046d:c08d".to_string(), first),
                (format!("g502:046d:c08d:{second}"), second),
            ];
            assert_eq!(two, want, "swapped: {swapped}");
            for node in nodes {
                let one = mice(&sys, vec![node]).remove(0);
                assert_eq!(one.id(), "g502:046d:c08d", "one alone");
                assert!(one.gone(), "not open yet: read before a write (#454)");
                assert!(one.tells_changes());
            }
            std::fs::remove_dir_all(&sys).unwrap();
        }
        assert!(mice(Path::new("/nonexistent"), Vec::new()).is_empty());
    }

    /// The mouse on a port, for the worker: replugged right after the page's first read, with
    /// `after` in the first macro slot and that unit id then. A handle opened before an unplug
    /// is dead for good, and `gone` tells it, as with a real hidraw handle.
    struct Port {
        session: Option<Session<Cable>>,
        kept: Kept,
        mouse: Fake,
        /// The open handle's own.
        dead: Rc<std::cell::Cell<bool>>,
        dir: PathBuf,
        after: Option<([u8; SECTOR_SIZE], [u8; 4])>,
    }

    // SAFETY: `worker::run` serves the devices on the test's own thread.
    unsafe impl Send for Port {}

    impl Port {
        fn with<R>(
            &mut self,
            f: impl FnOnce(&mut Session<Cable>) -> io::Result<R>,
        ) -> io::Result<R> {
            let (mouse, dir, dead) = (self.mouse.clone(), self.dir.clone(), &mut self.dead);
            let open = || {
                *dead = Default::default();
                Session::open(Cable(mouse, dead.clone()), dir)
            };
            with_session(&mut self.session, &mut self.kept, open, f)
        }
    }

    impl Device for Port {
        fn id(&self) -> String {
            "test:port".into()
        }
        fn name(&self) -> String {
            self.id()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Mouse
        }
        fn gone(&self) -> bool {
            self.session.is_none() || self.dead.get()
        }
        fn tells_changes(&self) -> bool {
            true
        }
        fn unsaved(&self) -> Option<String> {
            unsaved(&self.session, &self.kept)
        }
        fn take_changed(&mut self) -> Option<Changed> {
            self.session.as_mut()?.changed.take()
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            let page = self.with(|s| s.page());
            if let Some((sector, unit)) = self.after.take() {
                self.dead.set(true);
                let mut mouse = self.mouse.0.borrow_mut();
                mouse.sectors.insert(6, sector);
                mouse.unit = unit;
            }
            page
        }
        fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
            self.with(|s| s.command(control, value))
        }
    }

    /// A Save right after a replug never replaces a macro the page didn't show (#365), also with
    /// the worker finding the device again by itself (#367).
    #[test]
    fn a_macro_saved_right_after_a_replug_isnt_overwritten_unseen() {
        use crate::worker::{Command, Status, Update, run};
        let [shown, other, mine] = [4, 5, 6].map(|k| one_key(0x0007_0000 + k));
        // the same mouse, its macro changed on another PC; another G502 on the same port
        for (unit, why) in [
            ([1, 2, 3, 4], "something stored on the device had changed"),
            ([9; 4], "another device may be connected"),
        ] {
            let dir = tmp(&format!("replug-macro-{}", unit[0]));
            let mouse = fake();
            mouse.0.borrow_mut().sectors.insert(6, shown.1);
            let port = Port {
                session: None,
                kept: Kept::default(),
                mouse: mouse.clone(),
                dead: Default::default(),
                dir: dir.0.clone(),
                after: Some((other.1, unit)),
            };
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(Command::Set {
                device: port.id(),
                control: "macros".into(),
                value: mine.0.clone(),
                seen: 0,
            })
            .unwrap();
            drop(tx);
            let mut answers = std::cell::RefCell::new(Vec::new());
            run(vec![Box::new(port)], rx, |u| {
                if let Update::Device(d) = u
                    && d.seq == 1
                {
                    answers.borrow_mut().push(d.status);
                }
            });
            assert_eq!(mouse.0.borrow().sectors[&6], other.1, "unit {unit:?}");
            assert_eq!(answers.get_mut().len(), 1);
            let told = &answers.get_mut()[0];
            assert!(
                matches!(told, Status::Refused(e) if e.contains(why)),
                "{told:?}"
            );
        }
    }

    /// A Save and then Quit's Refresh, both sent before the page showed the replug: a Save that
    /// is refused (#454) leaves its edits, so quitting asks about them (#447).
    #[test]
    fn a_save_refused_after_a_replug_is_still_named_by_quit() {
        use crate::worker::{Command, Update, run};
        let [old, new] = [4, 5].map(|k| one_key(0x0007_0000 + k).1);
        // unchanged; its macro changed on another PC; another G502 on the same port
        for (macros, unit, saved) in [
            (old, [1, 2, 3, 4], true),
            (new, [1, 2, 3, 4], false),
            (old, [9; 4], false),
        ] {
            let dir = tmp(&format!("replug-quit-{}-{saved}", unit[0]));
            let mouse = fake();
            mouse.0.borrow_mut().sectors.insert(6, old);
            let mut port = Port {
                session: None,
                kept: Kept::default(),
                mouse: mouse.clone(),
                dead: Default::default(),
                dir: dir.0.clone(),
                after: None,
            };
            port.controls().unwrap();
            port.set("dpi1@1", &Value::Number(1200.0)).unwrap();
            port.after = Some((macros, unit));
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(Command::Set {
                device: port.id(),
                control: "save@1".into(),
                value: Value::Trigger,
                seen: 0,
            })
            .unwrap();
            tx.send(Command::Refresh).unwrap();
            drop(tx);
            let lost = std::cell::RefCell::new(Vec::new());
            run(vec![Box::new(port)], rx, |u| match u {
                Update::Device(d) if d.seq > 0 => lost.borrow_mut().push(d.unsaved.is_some()),
                Update::Devices(all) if all[0].seq > 0 => {
                    lost.borrow_mut().push(all[0].unsaved.is_some())
                }
                _ => (),
            });
            let what = format!("unit {unit:?}, saved {saved}");
            assert_eq!(lost.into_inner(), [!saved; 2], "{what}");
            let dpi = Profile(mouse.0.borrow().sectors[&1]).dpi(0);
            assert_eq!(dpi == 1200, saved, "{what}");
        }
    }

    /// What the page's read found, as the worker asks it.
    fn found(m: &mut Cabled) -> Option<Changed> {
        m.page();
        m.session.as_mut().unwrap().changed.take()
    }

    /// Profile 1 with another first DPI step, as another program would save it.
    fn other_profile() -> [u8; SECTOR_SIZE] {
        let mut p = Profile(P1.try_into().unwrap());
        p.set_dpi(0, 2500);
        p.sealed()
    }

    #[test]
    fn the_apps_own_writes_are_no_change() {
        let [a, b] = [4, 5].map(|k| one_key(0x0007_0000 + k));
        let mut m = Cabled::new("own-writes");
        assert_eq!(found(&mut m), None, "the first read");
        for v in [a.0, b.0] {
            m.press("macros", v).unwrap();
            assert_eq!(found(&mut m), None, "a macro");
        }
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        assert_eq!(found(&mut m), None, "an edit");
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(found(&mut m), None, "a Save");
        for profile in [1, 0] {
            m.press("profile", Value::Index(profile)).unwrap();
            assert_eq!(found(&mut m), None, "a switch to another profile");
        }
        m.drop_out(|_| ());
        assert_eq!(found(&mut m), None, "a replug");
        // a Save that got through although its answer was lost
        m.press("dpi1@1", Value::Number(1300.0)).unwrap();
        let new = m.session.as_ref().unwrap().staged.sealed();
        m.mouse.0.borrow_mut().cut_writes = true;
        m.press("save@1", Value::Trigger).unwrap_err();
        m.mouse.0.borrow_mut().cut_writes = false;
        m.drop_out(|f| {
            f.sectors.insert(1, new);
        });
        assert_eq!(found(&mut m), None, "a lost answer");
    }

    #[test]
    fn another_programs_writes_are_a_change_once() {
        let [a, b] = [4, 5].map(|k| one_key(0x0007_0000 + k).1);
        let writes = [(6, b), (1, other_profile())];
        for (sector, bytes) in writes {
            for replug in [true, false] {
                let mut m = Cabled::new(&format!("others-{sector}-{replug}"));
                m.mouse.0.borrow_mut().sectors.insert(6, a);
                assert_eq!(found(&mut m), None);
                let write = |f: &mut State| {
                    f.sectors.insert(sector, bytes);
                };
                if replug {
                    m.drop_out(write);
                } else {
                    write(&mut m.mouse.0.borrow_mut());
                    m.session.as_mut().unwrap().reload().unwrap();
                }
                let what = format!("sector {sector}, replug {replug}");
                assert_eq!(found(&mut m), Some(Changed::Contents), "{what}");
                assert_eq!(found(&mut m), None, "{what}: told once");
            }
        }
    }

    /// The page keeps its macro scan until something reloads it, so the change can be old.
    #[test]
    fn a_save_finds_the_macro_another_program_changed_long_before() {
        let [a, b] = [4, 5].map(|k| one_key(0x0007_0000 + k).1);
        let mut m = Cabled::new("old-scan");
        m.mouse.0.borrow_mut().sectors.insert(6, a);
        m.page();
        m.mouse.0.borrow_mut().sectors.insert(6, b);
        for _ in 0..3 {
            m.page();
        }
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.session.as_mut().unwrap().changed = None;
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(found(&mut m), Some(Changed::Contents));
    }

    #[test]
    fn another_mouse_on_the_port_is_told_and_nothing_is_compared_with_the_last() {
        // units of zeros can't be told apart, so each reopening counts
        for (first, then) in [([1, 2, 3, 4], [9; 4]), ([0; 4], [0; 4])] {
            let mut m = Cabled::new(&format!("other-unit-{}", first[0]));
            m.mouse.0.borrow_mut().unit = first;
            assert_eq!(found(&mut m), None, "the first one is no other");
            m.drop_out(|f| f.unit = then);
            // lost again before anyone asked
            let lost = || io::Error::from_raw_os_error(libc::ENODEV);
            m.with(|_| Err::<(), _>(lost())).unwrap_err();
            assert_eq!(found(&mut m), Some(Changed::OtherDevice));
            assert_eq!(found(&mut m), None, "told once");
        }
    }

    #[test]
    fn the_page_says_where_the_backup_is() {
        let mut m = Cabled::new("backup-line");
        let line = |m: &mut Cabled| m.page().into_iter().find(|c| c.id == "backup");
        assert!(line(&mut m).is_none(), "nothing was replaced yet");
        for k in [4, 5] {
            m.page();
            m.press("macros", one_key(0x0007_0000 + k).0).unwrap();
        }
        let dir = m.session.as_ref().unwrap().backup_dir.clone().unwrap();
        let Some(Kind::Readout(text)) = line(&mut m).map(|c| c.kind) else {
            panic!("no line");
        };
        assert!(text.contains(dir.to_str().unwrap()), "{text}");
        // still there after a replug (#735), but not for another mouse
        m.drop_out(|_| {});
        let again = line(&mut m).map(|c| c.kind);
        assert!(matches!(again, Some(Kind::Readout(t)) if t == text));
        m.drop_out(|f| f.unit = [9; 4]);
        assert!(line(&mut m).is_none(), "another mouse");
    }

    #[test]
    fn every_replaced_macro_is_in_a_backup() {
        let mut m = Cabled::new("macro-backups");
        let [a, b, c] = [4, 5, 6].map(|k| one_key(0x0007_0000 + k));
        for (v, _) in [&a, &b, &a, &b, &c] {
            m.page();
            m.press("macros", v.clone()).unwrap();
        }
        // each replaced one once, none over another
        let kept = macro_backups(&m);
        let names: Vec<_> = kept.iter().map(|k| k.0.as_str()).collect();
        assert_eq!(
            names,
            ["sector-0006-2.bin", "sector-0006-3.bin", "sector-0006.bin"]
        );
        assert_eq!((&kept[0].1[..], &kept[1].1[..]), (&a.1[..], &b.1[..]));
        // no backup, no write
        m.page();
        let dir = m.session.as_ref().unwrap().backup_dir.clone().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, "not a folder").unwrap();
        let from = sent(&m);
        let e = m.press("macros", a.0.clone()).unwrap_err().to_string();
        assert!(e.contains("nothing was written"), "{e}");
        assert_eq!(writes(&m, from), []);
    }

    #[test]
    fn every_replaced_profile_and_directory_is_in_a_backup() {
        let mut m = Cabled::new("profile-backups");
        let save = |m: &mut Cabled, dpi| {
            m.press("dpi1@1", Value::Number(dpi)).unwrap();
            m.press("save@1", Value::Trigger)
        };
        save(&mut m, 1200.0).unwrap(); // makes the backup
        // another program changes the profile and turns profile 3 on; the page shows it
        let (profile, dir) = {
            let mut f = m.mouse.0.borrow_mut();
            let mut p = Profile(f.sectors[&1]);
            p.set_dpi(1, 4450);
            f.sectors.insert(1, p.sealed());
            enable_in_directory(f.sectors.get_mut(&0).unwrap(), 3).unwrap();
            (f.sectors[&1], f.sectors[&0])
        };
        m.press("discard", Value::Trigger).unwrap();
        save(&mut m, 1300.0).unwrap();
        m.press("profile", Value::Index(1)).unwrap();
        for (sector, replaced) in [(1, profile), (0, dir)] {
            let kept = copies(&m, sector);
            assert!(kept.iter().any(|k| k.1 == replaced), "sector {sector}");
            assert_eq!(kept.len(), 2, "sector {sector}: the first one stays");
        }
        // no backup, no write
        m.press("profile", Value::Index(0)).unwrap();
        let folder = m.session.as_ref().unwrap().backup_dir.clone().unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        std::fs::write(&folder, "not a folder").unwrap();
        let from = sent(&m);
        for e in [
            save(&mut m, 1400.0),
            m.press("discard", Value::Trigger)
                .and_then(|()| m.press("profile", Value::Index(3))),
        ] {
            let e = e.unwrap_err().to_string();
            assert!(e.contains("nothing was written"), "{e}");
        }
        assert_eq!(writes(&m, from), []);
    }

    fn macro_page(m: &mut Cabled) -> (Vec<Option<usize>>, Option<String>) {
        let page = m.page();
        let Kind::Macros { macros, .. } = find(&page, "macros") else {
            panic!("no macros");
        };
        let note = page.iter().find(|c| c.id == "macro_note").map(|c| &c.kind);
        (
            (macros.iter().map(|x| x.steps.as_ref().map(Vec::len))).collect(),
            note.map(|k| match k {
                Kind::Readout(t) => t.clone(),
                k => panic!("{k:?}"),
            }),
        )
    }

    /// Macro 1 holds `a`; the connection goes while `b` is saved over it, `after` changes the
    /// mouse, and it's back.
    fn cut_off_macro(name: &str, after: impl FnOnce(&mut State)) -> (Cabled, [Value; 2]) {
        let mut m = Cabled::new(name);
        let [a, b] = [4, 5].map(|k| one_key(0x0007_0000 + k).0);
        m.press("macros", a.clone()).unwrap();
        m.page();
        m.mouse.0.borrow_mut().cut_writes = true;
        let e = m.press("macros", b.clone()).unwrap_err().to_string();
        assert!(e.contains("a backup is in"), "{e}");
        m.mouse.0.borrow_mut().cut_writes = false;
        m.drop_out(after);
        (m, [a, b])
    }

    /// Macro slot `n`'s sector as a write that was cut off may leave it.
    fn half_macro(f: &mut State, n: u16) {
        f.sectors.get_mut(&(6 + n)).unwrap()[..4].copy_from_slice(&[0x43, 0x00, 0x05, 0x44]);
        assert!(!crc_ok(&f.sectors[&(6 + n)]));
    }

    /// A macro that goes on in the second slot, with a wrong CRC.
    fn broken_jump() -> [u8; SECTOR_SIZE] {
        let (mut d, mut bytes) = ([0xFF; SECTOR_SIZE], vec![]);
        TYPE_A[0].encode(&mut bytes);
        let (sector, offset) = (7, 0);
        MacroOp::Jump { sector, offset }.encode(&mut bytes);
        d[..bytes.len()].copy_from_slice(&bytes);
        d
    }

    /// Macro 4 can't be read because Macro 3 goes on in it: that's told, not Macro 1's cut-off.
    #[test]
    fn a_half_written_macro_isnt_the_reason_for_another_slot() {
        let (mut m, [_, new]) = cut_off_macro("cut-macro-reason", |f| {
            half_macro(f, 0);
            let mut jump = broken_jump();
            jump[5] = 9; // the sector it goes on in
            seal(&mut jump);
            f.sectors.extend([(8, jump), (9, sealed_macro(&TYPE_A))]);
        });
        let (slots, _) = macro_page(&mut m);
        assert_eq!((slots[0], slots[3], slots[4]), (Some(0), None, Some(0)));
        let Value::Macro(_, new) = new else { panic!() };
        let from = sent(&m);
        let e = m.press("macros", Value::Macro(3, new)).unwrap_err();
        assert!(e.to_string().contains("can't read"), "{e}");
        assert_eq!(writes(&m, from), []);
    }

    /// #391
    #[test]
    fn a_half_written_macro_is_repaired_by_saving_again() {
        let mut normal = Cabled::new("cut-macro-normal");
        let [a, b] = [4, 5].map(|k| one_key(0x0007_0000 + k));
        normal.press("macros", a.0).unwrap();
        normal.page();
        let from = sent(&normal);
        normal.press("macros", b.0).unwrap();
        let normal = writes(&normal, from);
        assert_eq!(normal.len(), 18);

        let (mut m, [_, new]) = cut_off_macro("cut-macro-again", |f| half_macro(f, 0));
        // unsaved changes of the profile don't matter, and neither does another dropout
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.drop_out(|_| {});
        let (slots, note) = macro_page(&mut m);
        assert_eq!(slots, [Some(0); 10], "the other slots still work");
        let note = note.unwrap();
        let folder = m.dir.0.display().to_string();
        for part in ["Macro 1", "cut off", "again to repair", &folder] {
            assert!(note.contains(part), "no {part:?}: {note}");
        }
        let broken = m.mouse.0.borrow().sectors[&6];
        // no button can get it before that
        let kind = find(&m.page(), "buttons@1").clone();
        let run = |k: &Kind| match k {
            Kind::KeyMap { options, .. } => options.iter().position(|o| o == "Macro 1").unwrap(),
            k => panic!("{k:?}"),
        };
        let bind = Value::Action(5, Action::Named(run(&kind)));
        assert!(m.press("buttons@1", bind).is_err());
        let from = sent(&m);
        m.press("macros", new.clone()).unwrap();
        assert_eq!(writes(&m, from), normal, "the frames of a normal save");
        assert_eq!(m.mouse.0.borrow().sectors[&6], b.1);
        let kept = macro_backups(&m);
        assert!(kept.iter().any(|k| k.1 == broken), "backed up first");
        assert!(
            kept.iter().any(|k| k.1 == a.1),
            "and the one before is kept"
        );
        let (slots, note) = macro_page(&mut m);
        assert_eq!((slots[0], note), (Some(2), None));
        assert_eq!(says(&mut m), "Unsaved changes");
        // from here on it's a macro like any other: damaged by someone else, it's left alone
        m.mouse.0.borrow_mut().sectors.get_mut(&6).unwrap()[9] ^= 1;
        let from = sent(&m);
        m.press("macros", new).unwrap_err();
        assert_eq!(writes(&m, from), []);
    }

    #[test]
    fn a_damaged_macro_is_only_repaired_after_our_own_save_on_the_same_mouse() {
        type Change = fn(&mut State);
        let changes: [(&str, Change, &str); 5] = [
            (
                "one byte that isn't ours",
                |f| f.sectors.get_mut(&6).unwrap()[9] = 0x20,
                "Macro 1",
            ),
            // it goes on in Macro 2, which must not be writable either
            (
                "another tool's macro",
                |f| {
                    f.sectors
                        .extend([(6, broken_jump()), (7, sealed_macro(&TYPE_A))])
                },
                "Macro 1",
            ),
            ("another mouse", |f| f.unit = [9; 4], "Macro 1"),
            ("another slot too", |f| half_macro(f, 3), "Macro 4"),
            ("another tool's save", |f| f.fail_writes = false, "Macro 1"),
        ];
        for (what, change, named) in changes {
            let ours = what != "another tool's save";
            let (mut m, [_, new]) = cut_off_macro("cut-macro-other", |f| {
                if ours {
                    half_macro(f, 0);
                }
                change(f);
            });
            if !ours {
                // whole when the page read it; whatever broke it after that wasn't our save
                m.page();
                half_macro(&mut m.mouse.0.borrow_mut(), 0);
                m.press("macros", new.clone()).unwrap_err(); // reads the slots again
            }
            let (before, from) = (m.mouse.0.borrow().sectors.clone(), sent(&m));
            let (slots, note) = macro_page(&mut m);
            assert_eq!(slots, [None; 10], "{what}");
            let note = note.unwrap();
            for part in [named, "damaged", "another program"] {
                assert!(note.contains(part), "{what}, no {part:?}: {note}");
            }
            let e = m.press("macros", new).unwrap_err().to_string();
            assert_eq!(e, note, "{what}");
            assert_eq!(writes(&m, from), [], "{what}");
            assert!(m.mouse.0.borrow().sectors == before, "{what}");
        }
        // nor after a restart of the app
        let (mut m, [_, new]) = cut_off_macro("cut-macro-restart", |f| half_macro(f, 0));
        m.kept = Kept::default();
        let from = sent(&m);
        let e = m.press("macros", new).unwrap_err().to_string();
        assert!(e.contains("damaged") && e.contains("A backup is in"), "{e}");
        assert_eq!(writes(&m, from), []);
    }

    /// What our writes can have left counts as ours: erased bytes, those of a failed try, and
    /// whatever the mouse read back right after one.
    #[test]
    fn every_way_our_own_writes_can_leave_a_macro_is_repaired() {
        let (mut m, [_, b]) = cut_off_macro("cut-macro-erased", |f| {
            f.sectors.get_mut(&6).unwrap()[4..].fill(0xFF);
        });
        assert_eq!(macro_page(&mut m).0, [Some(0); 10], "the rest is erased");
        // another macro, cut off as well
        let (c, sector) = one_key(0x0007_0006);
        m.mouse.0.borrow_mut().cut_writes = true;
        m.press("macros", c).unwrap_err();
        m.mouse.0.borrow_mut().cut_writes = false;
        m.drop_out(|f| f.sectors.get_mut(&6).unwrap()[..4].copy_from_slice(&sector[..4]));
        assert_eq!(
            macro_page(&mut m).0,
            [Some(0); 10],
            "half of the second try"
        );
        m.press("macros", b.clone()).unwrap();
        // with the connection still up: the save reads back wrong, and the write-back is refused
        let (d, _) = one_key(0x0007_0007);
        m.page();
        // the third read of the slot is the read-back
        m.mouse.0.borrow_mut().trigger = Some((
            6,
            Box::new(|f: &mut State| {
                f.trigger = Some((
                    6,
                    Box::new(|f: &mut State| {
                        f.corrupt_next_write = true;
                        f.trigger = Some((6, Box::new(|f: &mut State| f.fail_writes = true)));
                    }),
                ));
            }),
        ));
        let e = m.press("macros", d).unwrap_err().to_string();
        assert!(e.contains("something else"), "{e}");
        m.mouse.0.borrow_mut().fail_writes = false;
        assert_eq!(m.mouse.0.borrow().sectors[&6][100], 0, "a byte nobody sent");
        assert_eq!(macro_page(&mut m).0, [Some(0); 10]);
        m.press("macros", b).unwrap();
        assert_eq!(macro_page(&mut m).1, None);
    }

    /// Its unit id doesn't tell the second mouse from the first, but its bytes do.
    #[test]
    fn another_mouse_without_a_unit_id_keeps_its_damaged_macro() {
        let mut m = Cabled::new("cut-macro-zero-id");
        m.mouse.0.borrow_mut().unit = [0; 4];
        let [a, b] = [4, 5].map(|k| one_key(0x0007_0000 + k).0);
        m.press("macros", a).unwrap();
        m.page();
        m.mouse.0.borrow_mut().cut_writes = true;
        m.press("macros", b.clone()).unwrap_err();
        m.mouse.0.borrow_mut().cut_writes = false;
        m.drop_out(|f| half_macro(f, 0));
        assert_eq!(macro_page(&mut m).0, [Some(0); 10], "the first one");
        m.drop_out(|_| {});
        m.mouse = fake();
        {
            let mut second = m.mouse.0.borrow_mut();
            second.unit = [0; 4];
            second.sectors.get_mut(&6).unwrap()[..4].copy_from_slice(&[0x43, 0x00, 0x09, 0x44]);
        }
        let (before, from) = (m.mouse.0.borrow().sectors.clone(), sent(&m));
        let (slots, note) = macro_page(&mut m);
        assert_eq!(slots, [None; 10]);
        assert!(note.unwrap().contains("Macro 1 on the mouse is damaged"));
        m.press("macros", b).unwrap_err();
        assert_eq!(writes(&m, from), []);
        assert!(m.mouse.0.borrow().sectors == before);
    }

    #[test]
    fn a_macro_repair_writes_once_each_time_and_only_over_what_it_backed_up() {
        let (mut m, [_, new]) = cut_off_macro("cut-macro-tries", |f| half_macro(f, 0));
        m.mouse.0.borrow_mut().onboard_mode = 2;
        let from = sent(&m);
        let e = m.press("macros", new.clone()).unwrap_err().to_string();
        assert!(e.contains("host mode"), "{e}");
        m.mouse.0.borrow_mut().onboard_mode = 1;
        // changes while the backup is made
        let change = |f: &mut State| f.sectors.get_mut(&6).unwrap()[5] = 5;
        m.mouse.0.borrow_mut().trigger = Some((0x0101, Box::new(change)));
        let e = m.press("macros", new.clone()).unwrap_err().to_string();
        assert!(e.contains("changed on the mouse"), "{e}");
        assert_eq!(writes(&m, from), []);
        // no backup, no write
        let root = m.session.as_ref().unwrap().backup_dir.clone().unwrap();
        let aside = root.with_extension("aside");
        std::fs::rename(&root, &aside).unwrap();
        std::fs::write(&root, "not a folder").unwrap();
        let e = m.press("macros", new.clone()).unwrap_err().to_string();
        assert!(e.contains("nothing was written"), "{e}");
        assert_eq!(writes(&m, from), []);
        std::fs::remove_file(&root).unwrap();
        std::fs::rename(&aside, &root).unwrap();
        // a failed one, and one cut off: the damaged bytes never go back
        for cut in [false, true] {
            let from = sent(&m);
            {
                let mut f = m.mouse.0.borrow_mut();
                (f.corrupt_next_write, f.cut_writes) = (!cut, cut);
            }
            let e = m.press("macros", new.clone()).unwrap_err().to_string();
            assert!(e.contains("save the macro again"), "{e}");
            let starts = writes(&m, from).iter().filter(|w| w.0 == 6).count();
            assert_eq!(starts, 1, "one try each time it's saved");
            m.mouse.0.borrow_mut().cut_writes = false;
            if cut {
                m.drop_out(|_| {});
            }
        }
        // an empty macro repairs it too
        let mut empty = new;
        if let Value::Macro(_, e) = &mut empty {
            e.steps = Some(vec![]);
        }
        m.press("macros", empty).unwrap();
        assert_eq!(m.mouse.0.borrow().sectors[&6], sealed_macro(&[]));
        assert_eq!(macro_page(&mut m), (vec![Some(0); 10], None));
    }

    // Save rescans the macros for a new binding: the broken profile mustn't stop that
    #[test]
    fn a_repair_can_bind_a_macro() {
        let mut m = Cabled::new("cut-macro");
        let press = |down| Step::Key {
            usage: 0x0007_0004,
            down,
        };
        let new = Macro {
            name: "Macro 1".into(),
            repeat: None,
            steps: Some(vec![press(true), press(false)]),
            bound: false,
        };
        m.press("macros", Value::Macro(0, new)).unwrap();
        let slot = m.with(|s| Ok(s.macro_slot_sectors().start)).unwrap();
        let bind = Binding::Macro {
            sector: slot as u8,
            address: 0,
        };
        m.with(|s| {
            s.staged.set_binding(5, bind);
            Ok(())
        })
        .unwrap();
        m.mouse.0.borrow_mut().cut_writes = true;
        let staged = m.session.as_ref().unwrap().staged.sealed();
        m.press("save@1", Value::Trigger).unwrap_err();
        m.mouse.0.borrow_mut().cut_writes = false;
        m.drop_out(|f| half(f, staged));
        assert!(says(&mut m).contains("Save to mouse again"));
        // the macro is gone: another action for the button is the way on
        let sector = m
            .mouse
            .0
            .borrow_mut()
            .sectors
            .insert(slot, [0xFF; SECTOR_SIZE]);
        let e = m.press("save@1", Value::Trigger).unwrap_err().to_string();
        assert!(e.contains("empty") && e.contains("another action"), "{e}");
        let page = m.page();
        let discard = page.iter().find(|c| c.id == "discard").unwrap();
        let asks = discard.confirm.as_deref().unwrap();
        assert!(discard.enabled && asks.contains("stays damaged"), "{asks}");
        let key = Action::Keys(vec![0x0007_0004]);
        m.press("buttons@1", Value::Action(5, key)).unwrap();
        let before = m.mouse.0.borrow().sectors[&1];
        m.press("save@1", Value::Trigger).unwrap();
        // and with the macro still there it's repaired as it was
        m.mouse.0.borrow_mut().sectors.insert(slot, sector.unwrap());
        m.with(|s| {
            s.staged.set_binding(5, bind);
            Ok(())
        })
        .unwrap();
        m.mouse.0.borrow_mut().cut_writes = true;
        let staged = m.session.as_ref().unwrap().staged.sealed();
        m.press("save@1", Value::Trigger).unwrap_err();
        m.mouse.0.borrow_mut().cut_writes = false;
        m.drop_out(|f| *f.sectors.get_mut(&1).unwrap() = before);
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(m.mouse.0.borrow().sectors[&1], staged);
    }

    #[test]
    fn a_failed_repair_keeps_the_copy_and_isnt_retried() {
        let mut m = cut_off_save("cut-again", half);
        let good = backups(&m).remove(0).0;
        for tries in 1..=3 {
            assert!(says(&mut m).contains(&good), "the intact one is named");
            let from = sent(&m);
            match tries {
                1 => m.mouse.0.borrow_mut().corrupt_next_write = true,
                2 => m.mouse.0.borrow_mut().cut_writes = true,
                _ => {}
            }
            let r = m.press("save@1", Value::Trigger);
            m.mouse.0.borrow_mut().cut_writes = false;
            if tries < 3 {
                let e = r.unwrap_err().to_string();
                assert!(e.contains("repairing profile 1 failed"), "{e}");
                assert!(e.contains("save again or discard"), "{e}");
                let starts = writes(&m, from).iter().filter(|w| w.0 == 6).count();
                assert_eq!(starts, 1, "one try each time it's pressed");
            }
            if tries == 2 {
                m.drop_out(|_| {});
            }
        }
        assert_eq!(m.dpi1(1), 1200);
        let made = backups(&m);
        assert_eq!(made.len(), 4, "one before each write");
        assert_eq!(made[0], (good, P1.to_vec()));
    }

    #[test]
    fn a_broken_profile_is_only_repaired_after_our_own_save_on_the_same_mouse() {
        type Change = fn(&mut State);
        let changes: [(&str, Change); 4] = [
            ("another mouse", |f| f.unit = [9, 9, 9, 9]),
            ("another directory", |f| {
                enable_in_directory(f.sectors.get_mut(&0).unwrap(), 3).unwrap()
            }),
            ("a broken directory", |f| {
                f.sectors.get_mut(&0).unwrap()[200] ^= 1
            }),
            ("another tool's profile", |f| {
                let mut p = Profile(f.sectors[&2]);
                p.set_dpi(1, 900);
                f.sectors.insert(1, p.sealed());
            }),
        ];
        for (what, change) in changes {
            let mut m = cut_off_save("cut-other", |f, new| {
                half(f, new);
                change(f);
            });
            let (before, from) = (m.mouse.0.borrow().sectors.clone(), sent(&m));
            m.press("save@1", Value::Trigger).unwrap_err();
            assert!(!says(&mut m).contains("Save to mouse again"), "{what}");
            m.press("save@1", Value::Trigger).unwrap_err();
            assert_eq!(writes(&m, from), [], "{what}");
            assert!(m.mouse.0.borrow().sectors == before, "{what}");
            // no dead end
            let id = match what {
                "another mouse" => "discard_other",
                _ => "discard",
            };
            m.press(id, Value::Trigger).unwrap();
        }
        // and one that changes while the repair makes its backup
        let mut m = cut_off_save("cut-late", half);
        m.mouse.0.borrow_mut().trigger = Some((
            0x0101,
            Box::new(|f: &mut State| f.sectors.get_mut(&0).unwrap()[9] ^= 1),
        ));
        let from = sent(&m);
        let e = m.press("save@1", Value::Trigger).unwrap_err().to_string();
        assert!(e.contains("nothing was written"), "{e}");
        assert_eq!(writes(&m, from), []);
        let told = m.session.as_mut().unwrap().changed.take();
        assert_eq!(told, Some(Changed::Contents));
    }

    #[test]
    fn a_stuck_repair_can_be_given_up() {
        let mut m = cut_off_save("cut-stuck", half);
        assert!(
            m.press("discard", Value::Trigger).is_err(),
            "not before a try"
        );
        m.mouse.0.borrow_mut().fail_writes = true;
        m.press("save@1", Value::Trigger).unwrap_err();
        // it stays open over another dropout
        m.drop_out(|_| {});
        let good = backups(&m).remove(0).0;
        let page = m.page();
        let discard = page.iter().find(|c| c.id == "discard").unwrap();
        assert!(discard.enabled && discard.confirm.as_deref().unwrap().contains(&good));
        let from = sent(&m);
        m.press("discard", Value::Trigger).unwrap();
        assert_eq!(writes(&m, from), []);
        let text = says(&mut m);
        assert!(text.contains("damaged") && text.contains(&good), "{text}");
    }

    #[test]
    fn a_repair_without_a_backup_writes_nothing_and_can_be_given_up() {
        let mut m = cut_off_save("cut-no-backup", half);
        m.page();
        let root = m.session.as_ref().unwrap().backup_root.clone();
        let aside = root.with_extension("aside");
        std::fs::rename(&root, &aside).unwrap();
        std::fs::write(&root, "not a folder").unwrap();
        let from = sent(&m);
        m.press("save@1", Value::Trigger).unwrap_err();
        assert_eq!(writes(&m, from), []);
        std::fs::remove_file(&root).unwrap();
        std::fs::rename(&aside, &root).unwrap();
        m.press("discard", Value::Trigger).unwrap();
        assert!(says(&mut m).contains("damaged"));
    }

    #[test]
    fn edits_kept_for_another_mouse_can_be_discarded() {
        let mut m = Cabled::new("two-mice-discard");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.drop_out(|f| f.unit = [9, 9, 9, 9]);
        assert!(says(&mut m).contains("connected before"));
        // this mouse's own edits go first
        m.press("dpi1@1", Value::Number(800.0)).unwrap();
        m.press("discard", Value::Trigger).unwrap();
        assert!(says(&mut m).contains("connected before"));
        let page = m.page();
        assert!(page.iter().any(|c| c.id == "discard" && c.enabled));
        m.press("discard", Value::Trigger).unwrap();
        assert_eq!(says(&mut m), "Saved");
    }

    #[test]
    fn unsaved_edits_never_go_to_another_mouse() {
        let mut m = Cabled::new("two-mice");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        let ours = m.mouse.0.borrow().unit;
        m.drop_out(|f| f.unit = [9, 9, 9, 9]); // its profiles are the same
        let from = sent(&m);
        let e = m.press("save@1", Value::Trigger).unwrap_err().to_string();
        assert!(e.contains("connected before"), "{e}");
        assert!(says(&mut m).contains("kept until it's back"));
        assert_eq!(writes(&m, from), []);
        // the other mouse works, and ours gets its edits when it's back
        m.press("dpi1@1", Value::Number(800.0)).unwrap();
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(m.dpi1(1), 800);
        m.drop_out(|f| {
            f.unit = ours;
            f.sectors.insert(1, P1.try_into().unwrap());
        });
        assert_eq!(says(&mut m), "Unsaved changes");
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(m.dpi1(1), 1200);
        assert_eq!(says(&mut m), "Saved");
    }

    #[test]
    fn a_repair_overwrites_only_what_it_backed_up() {
        let mut m = cut_off_save("cut-moving", half);
        // still broken, but different, once the backup has read it
        m.mouse.0.borrow_mut().trigger = Some((
            0x0101,
            Box::new(|f: &mut State| f.sectors.get_mut(&1).unwrap()[60] ^= 1),
        ));
        let from = sent(&m);
        let e = m.press("save@1", Value::Trigger).unwrap_err().to_string();
        assert!(e.contains("nothing was written"), "{e}");
        assert_eq!(writes(&m, from), []);
        let told = m.session.as_mut().unwrap().changed.take();
        assert_eq!(told, Some(Changed::Contents));
        let now = m.mouse.0.borrow().sectors[&1];
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(backups(&m).pop().unwrap().1, now);
        assert_eq!(m.dpi1(1), 1200);
    }

    #[test]
    fn host_mode_stops_a_repair() {
        let mut m = cut_off_save("cut-host", |f, new| {
            half(f, new);
            f.onboard_mode = 2;
        });
        assert!(says(&mut m).contains("host mode"));
        let from = sent(&m);
        let e = m.press("save@1", Value::Trigger).unwrap_err().to_string();
        assert!(e.contains("host mode"), "{e}");
        assert_eq!(writes(&m, from), []);
        m.mouse.0.borrow_mut().onboard_mode = 1;
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(m.dpi1(1), 1200);
    }

    /// Another tool turned a profile on after the app had read the list: a Save that breaks off is
    /// repaired all the same (#1137).
    #[test]
    fn a_cut_off_save_is_repaired_after_another_tool_changed_the_list() {
        let mut m = Cabled::new("cut-new-list");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        let before = list(&m);
        enable_in_directory(m.mouse.0.borrow_mut().sectors.get_mut(&0).unwrap(), 2).unwrap();
        assert_ne!(list(&m), before);
        m.mouse.0.borrow_mut().fail_writes = true;
        m.press("save@1", Value::Trigger).unwrap_err();
        m.mouse.0.borrow_mut().fail_writes = false;
        let new = m.session.as_ref().unwrap().staged.sealed();
        half(&mut m.mouse.0.borrow_mut(), new);
        assert!(says(&mut m).contains("cut off"));
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!((says(&mut m).as_str(), m.dpi1(1)), ("Saved", 1200));
    }

    /// The list only serves a repair: a damaged one stops no Save, one that can't be read does,
    /// before anything is written (#1137).
    #[test]
    fn a_save_with_a_damaged_or_unreadable_list() {
        let mut m = Cabled::new("save-bad-list");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.page();
        let unread: Trigger = Box::new(|f| f.fail_after_reads = Some((0, HW_ERROR)));
        m.mouse.0.borrow_mut().trigger = Some((0, unread));
        let from = sent(&m);
        m.press("save@1", Value::Trigger).unwrap_err();
        assert!(m.mouse.0.borrow().trigger.is_none(), "never fired");
        assert_eq!(writes(&m, from), []);
        m.mouse.0.borrow_mut().sectors.get_mut(&0).unwrap()[3] ^= 0xFF;
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(m.dpi1(1), 1200);
    }

    // both the Save and the write-back refused, with the connection still up
    #[test]
    fn a_failed_write_back_is_repaired_without_a_dropout() {
        let mut m = Cabled::new("cut-here");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.mouse.0.borrow_mut().fail_writes = true;
        m.press("save@1", Value::Trigger).unwrap_err();
        m.mouse.0.borrow_mut().fail_writes = false;
        assert_eq!(says(&mut m), "Unsaved changes", "the old profile is intact");
        m.mouse.0.borrow_mut().fail_writes = true;
        m.press("save@1", Value::Trigger).unwrap_err();
        m.mouse.0.borrow_mut().fail_writes = false;
        let new = m.session.as_ref().unwrap().staged.sealed();
        half(&mut m.mouse.0.borrow_mut(), new);
        assert!(says(&mut m).contains("cut off"));
        let broken = m.mouse.0.borrow().sectors[&1];
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(backups(&m).pop().unwrap().1, broken, "backed up first");
        assert_eq!(says(&mut m), "Saved");
        assert_eq!(m.dpi1(1), 1200);
    }

    // only while the old profile is whole on the mouse; the Status speaks for a broken one
    #[test]
    fn a_failed_save_says_that_the_changes_are_still_there() {
        let again = "Your changes are still on this page: press Save to mouse again.\nSaving";
        let mut m = Cabled::new("save-again");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.mouse.0.borrow_mut().corrupt_next_write = true;
        let e = m.press("save@1", Value::Trigger).unwrap_err().to_string();
        assert!(e.starts_with(again) && e.contains("written back"), "{e}");
        assert_eq!(says(&mut m), "Unsaved changes");
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!((says(&mut m).as_str(), m.dpi1(1)), ("Saved", 1200));
    }

    // Both writes refused: one more look at the mouse, and only the whole old profile gets the
    // sentence. A half-written one, or one that can't be read, keeps the text without it.
    #[test]
    fn a_failed_write_back_tells_only_of_a_whole_profile_that_the_changes_are_there() {
        fn at_read(n: usize, fault: Trigger) -> Option<(u16, Trigger)> {
            Some(match n {
                1 => (1, fault),
                _ => (1, Box::new(move |f| f.trigger = at_read(n - 1, fault))),
            })
        }
        // the save's error, and how often it read profile 1
        let save = |name: &str, fault: Option<(u16, Trigger)>| {
            let mut m = Cabled::new(name);
            m.press("dpi1@1", Value::Number(1200.0)).unwrap();
            m.mouse.0.borrow_mut().fail_writes = true;
            m.mouse.0.borrow_mut().trigger = fault;
            let from = sent(&m);
            let e = m.press("save@1", Value::Trigger).unwrap_err().to_string();
            assert!(m.mouse.0.borrow().trigger.is_none(), "{name}: never fired");
            assert!(
                e.contains("writing the old contents back failed too"),
                "{e}"
            );
            let starts = |l: &&(u16, u8, Vec<u8>)| {
                (l.0, l.1) == (F_ONBOARD_PROFILES, 5) && l.2[..4] == [0, 1, 0, 0]
            };
            let reads = m.mouse.0.borrow().log[from..].iter().filter(starts).count();
            assert!(
                m.session.as_ref().unwrap().dirty(),
                "{name}: lost the changes"
            );
            (e, reads)
        };
        let (whole, reads) = save("look-whole", None);
        let again = "Your changes are still on this page: press Save to mouse again.\nSaving";
        assert!(whole.starts_with(again), "{whole}");
        assert!(whole.contains("A backup is in"), "{whole}");
        // the last of these reads is the look
        let half: Trigger = Box::new(|f| f.sectors.get_mut(&1).unwrap()[3] ^= 0xFF);
        let (e, _) = save("look-half", at_read(reads, half));
        assert!(!e.contains("Your changes"), "{e}");
        let unread: Trigger = Box::new(|f| f.fail_after_reads = Some((0, HW_ERROR)));
        let (e, _) = save("look-unread", at_read(reads, unread));
        assert!(!e.contains("Your changes"), "{e}");
        assert!(
            e.contains("Saving the profile failed"),
            "the first error: {e}"
        );
    }

    // the copy is gone with the app
    #[test]
    fn after_a_restart_a_half_written_profile_says_what_to_do_and_where_the_backup_is() {
        let mut m = cut_off_save("cut-restart", half);
        m.kept = Kept::default();
        let good = backups(&m).remove(0).0;
        // a newer one of the damaged profile isn't named
        let newer = m.dir.0.join("g502-x-99999999999");
        std::fs::create_dir(&newer).unwrap();
        std::fs::write(newer.join("sector-0001.bin"), [0; SECTOR_SIZE]).unwrap();
        let text = says(&mut m);
        for part in ["profile 1", "damaged", "discard", &good] {
            assert!(text.contains(part), "no {part:?}: {text}");
        }
        let from = sent(&m);
        m.press("dpi1@1", Value::Number(1300.0)).unwrap();
        m.press("save@1", Value::Trigger).unwrap_err();
        assert_eq!(writes(&m, from), [], "left as it is");
        // what it says to do works
        m.press("discard", Value::Trigger).unwrap();
        m.mouse.0.borrow_mut().current = 2;
        assert_eq!(says(&mut m), "Saved");
        m.press("dpi1@2", Value::Number(1200.0)).unwrap();
        m.press("save@2", Value::Trigger).unwrap();
        assert_eq!(m.dpi1(2), 1200);
    }

    /// Turning profile 2 on is cut off, and the old list of profiles can't be written back.
    fn cut_off_pick(name: &str, after: impl FnOnce(&mut State, [u8; SECTOR_SIZE])) -> Cabled {
        let mut m = Cabled::new(name);
        m.page();
        let mut new = m.mouse.0.borrow().sectors[&0];
        enable_in_directory(&mut new, 2).unwrap();
        m.mouse.0.borrow_mut().cut_writes = true;
        let e = m.press("profile", Value::Index(1)).unwrap_err().to_string();
        assert!(e.contains("A backup is in"), "{e}");
        assert!(
            !e.contains("Nothing on the mouse was damaged"),
            "the list wasn't seen: {e}"
        );
        m.mouse.0.borrow_mut().cut_writes = false;
        m.drop_out(|f| after(f, new));
        m
    }

    /// The new list over an erased sector, up to the middle of an entry.
    fn half_list(f: &mut State, new: [u8; SECTOR_SIZE]) {
        let mut d = [0xFF; SECTOR_SIZE];
        d[..10].copy_from_slice(&new[..10]);
        f.sectors.insert(0, d);
    }

    fn list(m: &Cabled) -> Vec<(u16, bool)> {
        let d = m.mouse.0.borrow().sectors[&0];
        assert!(crc_ok(&d));
        parse_directory(&d)
    }

    #[test]
    fn the_next_pick_repairs_a_half_written_list_of_profiles() {
        // the same pick again, another one, and the one that was on
        for pick in [2, 3, 1] {
            let mut m = cut_off_pick("list-repair", half_list);
            let broken = m.mouse.0.borrow().sectors[&0];
            let text = says(&mut m);
            assert!(
                text.contains("cut off") && text.contains("Active profile"),
                "{text}"
            );
            let page = m.page();
            let Kind::Choice { options, .. } = find(&page, "profile") else {
                panic!()
            };
            assert_eq!(
                options[..2],
                ["Profile 1", "Profile 2 (off)"],
                "the list from before"
            );
            let from = sent(&m);
            m.press("profile", Value::Index(pick as usize - 1)).unwrap();
            assert_eq!(says(&mut m), "Saved");
            let want: Vec<_> = (1..=5).map(|s| (s, s == 1 || s == pick)).collect();
            assert_eq!(list(&m), want);
            assert_eq!(m.mouse.0.borrow().current, pick);
            // one whole sector 0, and what it replaced is in the backup
            let w = writes(&m, from);
            assert_eq!((w.len(), &w[0].1[..2]), (18, &[0, 0][..]));
            assert!(copies(&m, 0).iter().any(|c| c.1 == broken));
            // then everything works again
            m.press(&format!("dpi1@{pick}"), Value::Number(1200.0))
                .unwrap();
            m.press(&format!("save@{pick}"), Value::Trigger).unwrap();
            assert_eq!(m.dpi1(pick), 1200);
        }
    }

    #[test]
    fn a_list_of_profiles_that_isnt_ours_is_left_as_it_is() {
        type Case = (&'static str, fn(&mut Cabled));
        let cases: [Case; 4] = [
            ("list-other-bytes", |m| {
                m.mouse.0.borrow_mut().sectors.get_mut(&0).unwrap()[2] = 7
            }),
            ("list-other-mouse", |m| m.mouse.0.borrow_mut().unit = [9; 4]),
            ("list-restart", |m| m.kept = Kept::default()),
            // whole in between, so what's broken now is someone else's
            ("list-whole-since", |m| {
                let broken = m.mouse.0.borrow().sectors[&0];
                m.mouse
                    .0
                    .borrow_mut()
                    .sectors
                    .insert(0, DIR.try_into().unwrap());
                m.page();
                m.mouse.0.borrow_mut().sectors.insert(0, broken);
                m.drop_out(|_| {});
            }),
        ];
        for (name, change) in cases {
            let mut m = cut_off_pick(name, half_list);
            change(&mut m);
            let text = says(&mut m);
            assert!(text.contains("another program"), "{name}: {text}");
            assert_eq!(
                text.contains("A backup"),
                name != "list-other-mouse",
                "{name}: {text}"
            );
            let from = sent(&m);
            m.press("profile", Value::Index(1)).unwrap_err();
            assert_eq!(writes(&m, from), [], "{name}");
        }
    }

    #[test]
    fn a_repair_of_the_list_of_profiles_can_fail_and_be_tried_again() {
        let mut m = cut_off_pick("list-again", half_list);
        m.mouse.0.borrow_mut().onboard_mode = 2;
        let from = sent(&m);
        let e = m.press("profile", Value::Index(1)).unwrap_err().to_string();
        assert!(e.contains("host mode"), "{e}");
        assert_eq!(writes(&m, from), []);
        m.mouse.0.borrow_mut().onboard_mode = 1;
        for _ in 0..2 {
            m.page();
            m.mouse.0.borrow_mut().cut_writes = true;
            m.press("profile", Value::Index(2)).unwrap_err();
            m.mouse.0.borrow_mut().cut_writes = false;
            m.drop_out(half_list_of_3);
        }
        assert!(says(&mut m).contains("cut off"));
        m.press("profile", Value::Index(2)).unwrap();
        assert_eq!(list(&m)[..3], [(1, true), (2, false), (3, true)]);
    }

    fn half_list_of_3(f: &mut State) {
        let mut new: [u8; SECTOR_SIZE] = DIR.try_into().unwrap();
        enable_in_directory(&mut new, 3).unwrap();
        half_list(f, new);
        f.sectors.get_mut(&0).unwrap()[10] = 1;
    }

    // both writes refused with the connection still up: the page never says "Saved" over it
    #[test]
    fn damage_shows_at_once_when_the_connection_stays() {
        let mut m = Cabled::new("list-here");
        m.page();
        let before = list(&m);
        // the next step first while the list is whole: both writes refused, or written back
        let next = "Nothing on the mouse was damaged: pick the profile again.\nTurning the profile on \
                    failed: ";
        for refused in [true, false] {
            let mut f = m.mouse.0.borrow_mut();
            (f.fail_writes, f.corrupt_next_write) = (refused, !refused);
            drop(f);
            let e = m.press("profile", Value::Index(1)).unwrap_err().to_string();
            assert!(e.starts_with(next), "{e}");
            assert_eq!(e.contains("back failed too"), refused, "{e}");
            m.mouse.0.borrow_mut().fail_writes = false;
            assert_eq!(says(&mut m), "Saved", "the old list is intact");
            assert_eq!(list(&m), before);
        }
        // a broken one doesn't get it: the last of a pick's reads is the reload's
        fn at_read(n: usize) -> Option<(u16, Trigger)> {
            Some(match n {
                1 => (0, Box::new(|f| f.sectors.get_mut(&0).unwrap()[3] ^= 0xFF)),
                _ => (0, Box::new(move |f| f.trigger = at_read(n - 1))),
            })
        }
        let starts = |l: &&(u16, u8, Vec<u8>)| {
            (l.0, l.1) == (F_ONBOARD_PROFILES, 5) && l.2[..4] == [0, 0, 0, 0]
        };
        let old = m.mouse.0.borrow().sectors[&0];
        let mut reads = 0;
        for broken in [false, true] {
            let from = sent(&m);
            m.mouse.0.borrow_mut().fail_writes = true;
            m.mouse.0.borrow_mut().trigger = if broken { at_read(reads) } else { None };
            let e = m.press("profile", Value::Index(1)).unwrap_err().to_string();
            assert!(m.mouse.0.borrow().trigger.is_none(), "never fired");
            assert_eq!(e.starts_with(next), !broken, "{e}");
            assert!(e.contains("Turning the profile on failed: "), "{e}");
            let f = m.mouse.0.borrow();
            reads = f.log[from..].iter().filter(starts).count();
        }
        m.mouse.0.borrow_mut().sectors.insert(0, old);
        m.mouse.0.borrow_mut().fail_writes = false;
        m.page();
        m.press("profile", Value::Index(1)).unwrap(); // and it's true
        assert_eq!(m.mouse.0.borrow().current, 2);

        // a Save's damage, and another program changes the list of profiles after it
        let mut m = Cabled::new("cut-list-changed");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        let old = m.session.as_ref().unwrap().flash.dpi(0) as f32;
        m.mouse.0.borrow_mut().fail_writes = true;
        m.press("save@1", Value::Trigger).unwrap_err();
        {
            let mut f = m.mouse.0.borrow_mut();
            enable_in_directory(f.sectors.get_mut(&0).unwrap(), 5).unwrap();
            f.fail_writes = false;
        }
        let new = m.session.as_ref().unwrap().staged.sealed();
        half(&mut m.mouse.0.borrow_mut(), new);
        for _ in 0..2 {
            let text = says(&mut m);
            assert!(text.contains("profile 1 on the mouse is damaged"), "{text}");
            let _ = m.press("dpi1@1", Value::Number(old)); // nothing unsaved any more
        }
        let from = sent(&m);
        let _ = m.press("save@1", Value::Trigger);
        assert_eq!(writes(&m, from), []);
        m.press("discard", Value::Trigger).unwrap();
        m.press("profile", Value::Index(4)).unwrap();
        assert_eq!(says(&mut m), "Saved");
    }

    #[test]
    fn a_damaged_profile_is_left_by_picking_another() {
        // on or off, and whatever the mouse runs while its profile is damaged
        for (pick, on, current) in [
            (2, true, 1),
            (2, false, 1),
            (3, false, 0x0101),
            (2, false, 0),
        ] {
            let mut m = Cabled::new("damaged-pick");
            let bad = {
                let mut f = m.mouse.0.borrow_mut();
                f.sectors.get_mut(&1).unwrap()[100] ^= 1;
                f.current = current;
                if on {
                    enable_in_directory(f.sectors.get_mut(&0).unwrap(), pick).unwrap();
                }
                f.sectors[&1]
            };
            let text = says(&mut m);
            assert!(
                text.contains("Active profile") && !text.contains("mouse itself"),
                "{text}"
            );
            // not over unsaved changes, which can't be saved here (#906)
            m.press("dpi1@1", Value::Number(1300.0)).unwrap();
            let e = m.press("profile", Value::Index(1)).unwrap_err().to_string();
            assert_eq!(e, "discard the changes first");
            m.press("discard", Value::Trigger).unwrap();
            let from = sent(&m);
            m.press("profile", Value::Index(pick as usize - 1)).unwrap();
            assert_eq!(writes(&m, from).len(), if on { 0 } else { 18 });
            assert_eq!(says(&mut m), "Saved");
            assert_eq!(m.mouse.0.borrow().current, pick);
            assert_eq!(m.mouse.0.borrow().sectors[&1], bad, "left as it is");
        }
        // not in host mode, nor with a list of profiles that is damaged too
        for host in [true, false] {
            let mut m = Cabled::new("damaged-pick-no");
            {
                let mut f = m.mouse.0.borrow_mut();
                f.sectors.get_mut(&1).unwrap()[100] ^= 1;
                match host {
                    true => f.onboard_mode = 2,
                    false => f.sectors.get_mut(&0).unwrap()[100] ^= 1,
                }
            }
            m.page();
            let from = sent(&m);
            m.press("profile", Value::Index(1)).unwrap_err();
            let st = m.mouse.0.borrow();
            let picks =
                |(f, n, _): &(u16, u8, Vec<u8>)| *f == F_ONBOARD_PROFILES && [3, 6].contains(n);
            assert!(!st.log[from..].iter().any(picks));
        }
    }

    /// #425: whatever left the mouse without an active profile, a pick is the way out.
    #[test]
    fn a_pick_leaves_no_active_profile() {
        for (damaged, current) in [(1, 0x0101), (3, 0x0101), (3, 0)] {
            let mut m = Cabled::new("no-profile-pick");
            {
                let mut f = m.mouse.0.borrow_mut();
                f.sectors.get_mut(&damaged).unwrap()[100] ^= 1;
                f.current = current;
            }
            // Save stays refused
            m.press("dpi1@1", Value::Number(1300.0)).unwrap();
            let from = sent(&m);
            m.press("save@1", Value::Trigger).unwrap_err();
            m.press("profile", Value::Index(1)).unwrap_err();
            assert_eq!(writes(&m, from), []);
            m.press("discard", Value::Trigger).unwrap();
            m.press("profile", Value::Index(1)).unwrap();
            assert_eq!(says(&mut m), "Saved");
            assert_eq!(m.mouse.0.borrow().current, 2);
        }
        // not in host mode
        let mut m = Cabled::new("no-profile-host");
        (
            m.mouse.0.borrow_mut().current,
            m.mouse.0.borrow_mut().onboard_mode,
        ) = (0, 2);
        let from = sent(&m);
        let e = m.press("profile", Value::Index(1)).unwrap_err().to_string();
        assert!(e.contains("host mode"), "{e}");
        assert_eq!(writes(&m, from), []);
        assert_eq!(m.mouse.0.borrow().current, 0);
    }

    /// #425: the app can't turn a profile off again.
    #[test]
    fn a_damaged_or_erased_profile_isnt_picked() {
        for on in [false, true] {
            for erased in [false, true] {
                let mut m = Cabled::new("bad-target");
                {
                    let mut f = m.mouse.0.borrow_mut();
                    match erased {
                        true => f.sectors.insert(2, [0xFF; SECTOR_SIZE]).map(|_| ()),
                        false => f.sectors.get_mut(&2).map(|d| d[100] ^= 1),
                    };
                    if on {
                        enable_in_directory(f.sectors.get_mut(&0).unwrap(), 2).unwrap();
                    }
                }
                m.page();
                let before = list(&m);
                let e = m.press("profile", Value::Index(1)).unwrap_err().to_string();
                assert!(e.contains("profile 2") && e.contains("pick another"), "{e}");
                assert_eq!(list(&m), before);
                assert_eq!(m.mouse.0.borrow().current, 1);
                assert!(!m.dir.0.exists(), "refused before any backup");
                assert_eq!(says(&mut m), "Saved");
            }
        }
    }

    /// #425: another program's list from after the backup isn't overwritten.
    #[test]
    fn a_pick_reads_the_list_again_right_before_it_writes() {
        let mut m = Cabled::new("list-race");
        m.page();
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.press("save@1", Value::Trigger).unwrap(); // the full backup is made
        let mut theirs = m.mouse.0.borrow().sectors[&0];
        enable_in_directory(&mut theirs, 5).unwrap();
        // it changes right before the first, second or third read of the list
        fn at_read(n: u8, theirs: [u8; SECTOR_SIZE]) -> Option<(u16, Trigger)> {
            let run = move |f: &mut State| match n {
                1 => drop(f.sectors.insert(0, theirs)),
                _ => f.trigger = at_read(n - 1, theirs),
            };
            Some((0, Box::new(run)))
        }
        let old = m.mouse.0.borrow().sectors[&0];
        for n in 1..=3 {
            m.mouse.0.borrow_mut().trigger = at_read(n, theirs);
            let r = m.press("profile", Value::Index(1));
            assert_eq!(r.is_ok(), n < 3, "{n}: {r:?}");
            assert!(m.mouse.0.borrow().trigger.is_none());
            assert!(list(&m).contains(&(5, true)), "{n}");
            assert_eq!(list(&m).contains(&(2, true)), n < 3, "{n}");
            m.mouse.0.borrow_mut().sectors.insert(0, old);
            m.mouse.0.borrow_mut().current = 1;
            m.press("discard", Value::Trigger).unwrap();
        }
    }

    /// #425: the page shows the list that was written although the mouse refused the switch.
    #[test]
    fn a_refused_switch_shows_the_new_list() {
        for repair in [false, true] {
            let mut m = match repair {
                true => cut_off_pick("switch-repair", half_list),
                false => Cabled::new("switch-refused"),
            };
            m.page();
            m.mouse.0.borrow_mut().fail_next = Some((F_ONBOARD_PROFILES, 3, 5));
            m.press("profile", Value::Index(1)).unwrap_err();
            assert!(list(&m).contains(&(2, true)));
            let page = m.page();
            assert!(
                matches!(find(&page, "profile"), Kind::Choice { index: Some(0), options } if options[1] == "Profile 2")
            );
            assert_eq!(says(&mut m), "Saved");
            // a Save that is cut off now can still be repaired
            m.press("dpi1@1", Value::Number(1200.0)).unwrap();
            let new = m.session.as_ref().unwrap().staged.sealed();
            m.mouse.0.borrow_mut().cut_writes = true;
            m.press("save@1", Value::Trigger).unwrap_err();
            m.mouse.0.borrow_mut().cut_writes = false;
            m.drop_out(|f| half(f, new));
            m.press("save@1", Value::Trigger).unwrap();
            assert_eq!((m.dpi1(1), says(&mut m)), (1200, "Saved".into()));
        }
    }

    /// #425: Save would give the damaged contents a valid checksum.
    #[test]
    fn edits_on_a_damaged_profile_never_become_savable() {
        for back_on in [1, 2] {
            let mut m = Cabled::new("damaged-edits");
            m.mouse.0.borrow_mut().sectors.get_mut(&1).unwrap()[100] ^= 1;
            m.press("dpi1@1", Value::Number(1200.0)).unwrap();
            m.drop_out(|f| f.current = back_on);
            let text = says(&mut m);
            assert!(text.contains("profile 1 on the mouse is damaged"), "{text}");
            let from = sent(&m);
            m.press("save@1", Value::Trigger).unwrap_err();
            assert_eq!(writes(&m, from), []);
            m.press("discard", Value::Trigger).unwrap();
            if back_on == 2 {
                assert_eq!(says(&mut m), "Saved");
            }
        }
    }

    /// #579: a value another program stored, and the app doesn't offer, is shown as unknown and
    /// blocks no Save of something else.
    #[test]
    fn values_from_another_program_block_no_save() {
        type Change = fn(&mut Profile);
        let cases: [(&str, Change); 5] = [
            ("swapped", |p| {
                p.set_binding(0, Binding::Mouse(0x02));
                p.set_binding(1, Binding::Mouse(0x01));
            }),
            ("rate", |p| p.set_report_interval_ms(3)),
            ("dpi-step", |p| p.set_dpi(1, 825)),
            ("dpi-max", |p| p.set_dpi(1, 30_000)),
            ("level", |p| {
                p.set_default_dpi_index(5);
                p.set_shift_dpi_index(0xFF);
            }),
        ];
        for (name, change) in cases {
            let (mut s, st, _tmp) = session_with(name, |f| {
                let mut p = Profile(f.sectors[&1]);
                change(&mut p);
                f.sectors.insert(1, p.sealed());
            });
            let c = s.controls().unwrap();
            let unknown = |id| matches!(find(&c, id), Kind::Choice { index: None, .. });
            assert_eq!(unknown("rate"), name == "rate", "{name}");
            for id in ["dpi_default", "dpi_shift"] {
                assert_eq!(unknown(id), name == "level", "{name}: {id}");
            }
            let level2 = c.iter().find(|c| c.id == "dpi2").unwrap();
            let Kind::Slider { value, .. } = level2.kind else {
                panic!()
            };
            let foreign = ["dpi-step", "dpi-max"].contains(&name);
            assert_eq!(value.is_nan(), foreign, "{name}: {value}");
            match name {
                "dpi-step" => assert_eq!(level2.label, "DPI level 2 (825 DPI)"),
                "dpi-max" => assert_eq!(level2.label, "DPI level 2 (30000 DPI)"),
                _ => {}
            }

            s.set("dpi1", &Value::Number(500.0)).unwrap();
            s.save().unwrap_or_else(|e| panic!("{name}: {e}"));
            let mut want = Profile(P1.try_into().unwrap());
            change(&mut want);
            want.set_dpi(0, 500);
            assert_eq!(st.borrow().sectors[&1], want.sealed(), "{name}");
        }
        // with the buttons swapped, the one that holds the left click has to keep it
        let (mut s, st, _tmp) = session_with("swapped-kept", |f| {
            let mut p = Profile(f.sectors[&1]);
            cases[0].1(&mut p);
            f.sectors.insert(1, p.sealed());
        });
        s.staged.set_binding(1, Binding::Mouse(0x04));
        let e = s.save().unwrap_err().to_string();
        assert!(e.contains("left click"), "{e}");
        assert!(no_writes(&st));
    }

    /// #579
    #[test]
    fn an_unknown_effect_can_be_picked_again() {
        let (mut s, _st, _tmp) = session_with("effect-again", |f| {
            f.sectors.get_mut(&1).unwrap()[P_LEDS] = 0x0B;
            let p = Profile(f.sectors[&1]).sealed();
            f.sectors.insert(1, p);
        });
        let c = s.controls().unwrap();
        assert!(matches!(
            find(&c, "led0_effect"),
            Kind::Choice { index: Some(4), .. }
        ));
        s.set("led0_effect", &Value::Index(4)).unwrap();
        assert!(!s.dirty());
    }

    /// #579: the page keeps profile 1 with its edits, so profile 2's level isn't on it.
    #[test]
    fn unsaved_edits_say_when_the_mouse_is_on_another_profile() {
        let (mut s, st, _tmp) = session("other-profile");
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        st.borrow_mut().current = 2;
        let c = s.controls().unwrap();
        assert!(matches!(
            find(&c, "dpi_active"),
            Kind::Choice { index: None, .. }
        ));
        assert_eq!(
            find(&c, "status"),
            &Kind::Readout("Unsaved changes; the mouse is on profile 2".into())
        );
    }

    /// #580: each macro has a sector of its own, so none takes room from another.
    #[test]
    fn a_macro_of_another_program_takes_no_room_from_the_others() {
        type Sectors = std::collections::HashMap<u16, [u8; SECTOR_SIZE]>;
        let long = |f: &mut Sectors| {
            for sector in 6..=11u16 {
                let mut m = vec![];
                (0..82).for_each(|_| TYPE_A[0].encode(&mut m));
                if sector < 11 {
                    let next = MacroOp::Jump {
                        sector: sector as u8 + 1,
                        offset: 0,
                    };
                    next.encode(&mut m);
                }
                let mut d = [0xFF; SECTOR_SIZE];
                d[..m.len()].copy_from_slice(&m);
                seal(&mut d);
                f.insert(sector, d);
            }
        };
        let unknown_key = |f: &mut Sectors| {
            let mut d = [0xFF; SECTOR_SIZE];
            d[..3].copy_from_slice(&[0x43, 0x00, 0xE8]);
            seal(&mut d);
            f.insert(6, d);
        };
        type Change = fn(&mut Sectors);
        let cases: [(&str, Change); 2] = [("long", long), ("unknown-key", unknown_key)];
        for (name, change) in cases {
            let (mut s, _st, _tmp) = session_with(name, |f| change(&mut f.sectors));
            s.page().unwrap();
            let kind = s.macros_kind().unwrap();
            let Kind::Macros { macros, .. } = &kind else {
                panic!()
            };
            assert_eq!(macros[0].steps.is_some(), name == "long", "{name}");
            let m = Macro {
                name: "Macro 7".into(),
                repeat: None,
                steps: ops_to_steps(&TYPE_A),
                bound: false,
            };
            Control::new("macros", "Macros", kind)
                .apply(&Value::Macro(6, m.clone()))
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            s.set_macro(6, &m).unwrap();
        }
    }

    /// #580: Macro 3 is whole; what stops it is said instead.
    #[test]
    fn a_button_isnt_told_that_a_whole_macro_is_unreadable() {
        let mut broken = sealed_macro(&TYPE_A);
        broken[0] ^= 1;
        let mut odd = [0xFF; SECTOR_SIZE];
        odd[..4].copy_from_slice(&[0x43, 0x00, 0x04, 0x70]);
        seal(&mut odd);
        for (name, bytes, says) in [
            ("bind-broken", broken, "Macro 1 on the mouse is damaged"),
            ("bind-odd", odd, "at least one macro"),
        ] {
            let (mut s, _st, _tmp) = session_with(name, |f| {
                f.sectors.insert(6, bytes);
                f.sectors.insert(8, sealed_macro(&TYPE_A));
            });
            let macro3 = Action::Named(actions_names().len() + 2);
            let e = s.set_action(false, 8, &macro3).unwrap_err().to_string();
            assert!(e.contains(says) && !e.contains("Macro 3"), "{name}: {e}");
        }
    }

    const UNSAVED_LIGHTS: &str = "Unsaved changes; the lights may not show them until you save";

    /// #581: the page of another mouse says what its Discard would lose.
    #[test]
    fn discard_on_another_mouse_asks_before_it_drops_a_repair() {
        let ours = std::cell::Cell::new(([0; 4], [0; SECTOR_SIZE]));
        let mut m = cut_off_save("cut-two-mice", |f, new| {
            half(f, new);
            ours.set((f.unit, f.sectors[&1]));
            f.sectors.insert(1, P1.try_into().unwrap());
            f.unit = [9; 4];
        });
        let asks = |m: &mut Cabled| {
            let page = m.page();
            let c = page.into_iter().find(|c| c.id.starts_with("discard"));
            let c = c.unwrap();
            assert!(c.enabled);
            assert_eq!(c.id == "discard_other", c.confirm.is_some());
            c.confirm
        };
        let text = asks(&mut m).expect("asks first");
        assert!(text.contains("Profile 1"), "{text}");
        assert!(text.contains("A backup from before is in"), "{text}");
        // this mouse's own edits go first, and lose nothing of the other one's
        m.press("dpi1@1", Value::Number(800.0)).unwrap();
        assert_eq!(asks(&mut m), None);
        m.press("discard", Value::Trigger).unwrap();
        // a second press before the page asked
        let e = m.press("discard", Value::Trigger).unwrap_err().to_string();
        assert!(e.contains("still kept"), "{e}");
        assert!(asks(&mut m).is_some());

        // this mouse's own edits, lighting too, survive its own dropout beside the other one's
        m.press("led0_effect@1", Value::Index(0)).unwrap();
        m.press("dpi1@1", Value::Number(800.0)).unwrap();
        m.drop_out(|_| {});
        assert_eq!(says(&mut m), UNSAVED_LIGHTS);
        let (unit, broken) = ours.get();
        let mut whole = [0; SECTOR_SIZE];
        m.drop_out(|f| {
            f.unit = unit;
            whole = f.sectors.insert(1, broken).unwrap();
        });
        // the first mouse again: it can still be repaired
        assert!(says(&mut m).contains("Save to mouse again to repair it"));
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(m.dpi1(1), 1200);
        // and the second one has its edits
        m.drop_out(|f| {
            f.unit = [9; 4];
            f.sectors.insert(1, whole);
        });
        assert_eq!(says(&mut m), UNSAVED_LIGHTS);
        m.press("save@1", Value::Trigger).unwrap();
        assert_eq!(m.dpi1(1), 800);
        assert_eq!(says(&mut m), "Saved");
    }

    /// #581: once it's answered, the kept changes are gone.
    #[test]
    fn a_confirmed_discard_drops_another_mouses_repair() {
        let mut m = cut_off_save("cut-two-mice-yes", |f, new| {
            half(f, new);
            f.sectors.insert(1, P1.try_into().unwrap());
            f.unit = [9; 4];
        });
        m.press("discard_other", Value::Trigger).unwrap();
        assert_eq!(says(&mut m), "Saved");
    }

    /// #581
    #[test]
    fn a_profile_repaired_elsewhere_isnt_called_damaged() {
        let mut m = Cabled::new("repaired-elsewhere");
        m.mouse.0.borrow_mut().sectors.get_mut(&1).unwrap()[100] ^= 1;
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        m.drop_out(|f| {
            f.sectors.insert(1, P1.try_into().unwrap());
        });
        let text = says(&mut m);
        assert!(!text.contains("is damaged"), "{text}");
        assert!(text.contains("changed on the mouse"), "{text}");
        let from = sent(&m);
        m.press("save@1", Value::Trigger).unwrap_err();
        assert_eq!(writes(&m, from), []);
        m.press("discard", Value::Trigger).unwrap();
        assert_eq!(says(&mut m), "Saved");
    }

    /// #425
    #[test]
    fn texts_about_a_damaged_list_are_true() {
        // a repair that fails names the folder with the intact list
        let mut m = cut_off_pick("list-named", half_list);
        m.mouse.0.borrow_mut().cut_writes = true;
        let e = m.press("profile", Value::Index(1)).unwrap_err().to_string();
        let dir = e.split("A backup is in ").nth(1).unwrap();
        let kept = std::fs::read(format!("{dir}/sector-0000.bin")).unwrap();
        assert!(crc_ok(kept[..].try_into().unwrap()), "{e}");
        // nobody knows which profiles are off
        let mut m = Cabled::new("list-labels");
        m.mouse.0.borrow_mut().sectors.get_mut(&0).unwrap()[100] ^= 1;
        assert!(
            matches!(find(&m.page(), "profile"), Kind::Choice { options, .. } if !options.iter().any(|o| o.contains("off")))
        );
        // another program repaired it: a pick works without Discard
        m.mouse.0.borrow_mut().sectors.get_mut(&0).unwrap()[100] ^= 1;
        m.press("profile", Value::Index(1)).unwrap();
        assert_eq!(says(&mut m), "Saved");
    }

    /// #425: whichever read fails during a repair, a whole profile isn't called damaged.
    #[test]
    fn a_repair_whose_check_failed_isnt_called_damaged() {
        let mut whole = 0;
        // the whole repair takes 512 reads
        for n in 0..520 {
            let mut m = cut_off_save("repair-check", half);
            m.page();
            m.mouse.0.borrow_mut().fail_after_reads = Some((n, HW_ERROR));
            let _ = m.press("save@1", Value::Trigger);
            m.mouse.0.borrow_mut().fail_after_reads = None;
            if m.dpi1(1) == 1200 && crc_ok(&m.mouse.0.borrow().sectors[&1]) {
                whole += 1;
                let text = says(&mut m);
                assert!(!text.contains("damaged"), "{n}: {text}");
            }
        }
        assert!(whole > 0);
    }

    /// #402
    #[test]
    fn a_backup_is_only_named_as_this_mouses_own_if_it_is() {
        let maybe = "may be from another G502";
        // the damaged profile's text and the damaged macro's
        let texts = |m: &mut Cabled| [says(m), macro_page(m).1.unwrap()];
        let mut m = cut_off_save("backup-whose", half);
        half_macro(&mut m.mouse.0.borrow_mut(), 0);
        m.kept = Kept::default();
        let good = PathBuf::from(backups(&m).remove(0).0);
        // the first macro slot is erased on the simulated mouse, which is no copy of a macro
        std::fs::write(good.join("sector-0006.bin"), sealed_macro(&TYPE_A)).unwrap();
        let copy = |name: &str, unit: Option<&[u8]>| {
            let dir = good.with_file_name(name);
            std::fs::create_dir(&dir).unwrap();
            for f in ["sector-0001.bin", "sector-0006.bin"] {
                std::fs::copy(good.join(f), dir.join(f)).unwrap();
            }
            if let Some(unit) = unit {
                std::fs::write(dir.join(UNIT_FILE), unit).unwrap();
            }
            dir.display().to_string()
        };
        // newer ones: another mouse's, one of an older app, one whose record is cut short
        let other = copy("g502-x-99999999999", Some(&[9; 4]));
        let old = copy("g502-x-99999999997", None);
        copy("g502-x-99999999996", Some(&[]));
        let own = format!(" A backup is in {}", good.display());
        for t in texts(&mut m) {
            assert!(t.ends_with(&own) && !t.contains(maybe), "{t}");
        }
        // without an own one, the newest that may be; never the one that's surely another's
        std::fs::remove_dir_all(&good).unwrap();
        m.drop_out(|_| {});
        for t in texts(&mut m) {
            assert!(t.ends_with(&old) && t.contains(maybe), "{t}");
        }
        // an id of zeros matches itself, but tells nothing
        m.drop_out(|f| f.unit = [0; 4]);
        std::fs::write(PathBuf::from(&other).join(UNIT_FILE), [0; 4]).unwrap();
        for t in texts(&mut m) {
            assert!(t.ends_with(&other) && t.contains(maybe), "{t}");
        }
        // only another mouse's: nothing is said
        m.drop_out(|f| f.unit = [7; 4]);
        for dir in backups(&m) {
            std::fs::write(PathBuf::from(&dir.0).join(UNIT_FILE), [9; 4]).unwrap();
        }
        for t in texts(&mut m) {
            assert!(!t.contains("ackup"), "{t}");
        }
    }

    #[test]
    fn a_backup_that_cant_record_its_mouse_stops_the_save() {
        let mut m = Cabled::new("backup-no-record");
        m.press("dpi1@1", Value::Number(1200.0)).unwrap();
        // once the backup has its name, and before it's on disk: the record can't be a file there
        let root = m.dir.0.clone();
        let block = move |_: &mut State| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            for secs in now - 9..=now {
                let dir = root.join(format!("g502-MPM-17.00-B0008-{secs}"));
                std::fs::create_dir_all(dir.join(UNIT_FILE)).unwrap();
            }
        };
        m.mouse.0.borrow_mut().trigger = Some((0x0101, Box::new(block)));
        let from = sent(&m);
        let e = m.press("save@1", Value::Trigger).unwrap_err().to_string();
        assert!(
            e.contains("backing up") && e.contains("nothing was written"),
            "{e}"
        );
        assert_eq!(writes(&m, from), []);
    }

    #[test]
    fn a_save_whose_answer_was_lost_counts_as_saved() {
        for current in [1, 2] {
            let mut m = cut_off_save("lost-answer", |f, new| {
                f.sectors.insert(1, new);
                f.current = current;
            });
            assert_eq!(says(&mut m), "Saved");
        }
    }

    #[test]
    fn only_device_errors_drop_the_session() {
        assert!(device_gone(&io::Error::new(io::ErrorKind::TimedOut, "x")));
        assert!(device_gone(&io::Error::from_raw_os_error(libc::ENODEV)));
        assert!(device_gone(&hid(hidpp::Error::Timeout)));
        assert!(!device_gone(&io::Error::other("backing up failed")));
        assert!(!device_gone(&hid(hidpp::Error::Hidpp20(2))));
        assert!(!device_gone(&refuse("no")));
    }

    #[test]
    fn backup_failure_writes_nothing_and_keeps_edits() {
        let blocker = tmp("blocker");
        std::fs::write(&blocker.0, b"a file, not a directory").unwrap();
        let f = fake();
        let st = f.0.clone();
        let mut s = Session::open(f, blocker.0.join("backup")).unwrap();
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        let e = s.save().unwrap_err();
        assert!(e.to_string().contains("nothing was written"), "{e}");
        assert!(!device_gone(&e));
        assert!(s.dirty());
        assert!(no_writes(&st));
        let _ = std::fs::remove_file(&blocker.0);
    }

    const HW_ERROR: u8 = 0x04;

    /// #604: Solaar 1.1.14 to 1.1.19 can use the ID we wait for.
    #[test]
    fn another_programs_answer_damages_no_profile_or_macro() {
        for sector in [0, 1, 6] {
            let (mut s, st, _tmp) = session(&format!("foreign-{sector}"));
            let real = st.borrow().sectors[&sector];
            st.borrow_mut().foreign = 1;
            let before = memory_reads(&st);
            assert_eq!(s.read_sector(sector).unwrap(), real, "{sector}");
            assert_eq!(memory_reads(&st) - before, 32, "{sector}");
        }
        // while the app starts: the page doesn't call anything damaged
        let (mut s, _st, _tmp) = session_with("foreign-start", |f| f.foreign = 20);
        s.controls().unwrap();
        assert_eq!(s.read_only, None);
        // really damaged: one reading more, and the same text as before
        let (mut s, st, _tmp) = session("foreign-damaged");
        st.borrow_mut().sectors.get_mut(&2).unwrap()[100] ^= 1;
        let before = memory_reads(&st);
        assert!(!crc_ok(&s.read_sector(2).unwrap()));
        assert_eq!(memory_reads(&st) - before, 32);
    }

    #[test]
    fn failed_reload_keeps_a_corrupt_profile_read_only() {
        let (mut s, st, _tmp) = session_with("brk1", |f| f.sectors.get_mut(&1).unwrap()[100] ^= 1);
        assert!(s.read_only.is_some());
        st.borrow_mut().fail_next = Some((F_ONBOARD_PROFILES, 5, HW_ERROR));
        assert!(s.set("discard", &Value::Trigger).is_err());
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        assert!(s.save().is_err());
        assert!(no_writes(&st), "a corrupt profile must never be resealed");
        s.set("discard", &Value::Trigger).unwrap();
        assert!(s.read_only.as_deref().unwrap().contains("CRC"));
    }

    #[test]
    fn failed_reload_keeps_host_mode_read_only() {
        let (mut s, st, _tmp) = session_with("brk2", |f| f.onboard_mode = 2);
        st.borrow_mut().fail_next = Some((F_ONBOARD_PROFILES, 5, HW_ERROR));
        assert!(s.set("discard", &Value::Trigger).is_err());
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        assert!(s.save().is_err());
        assert!(no_writes(&st), "no flash frames in host mode");
    }

    #[test]
    fn out_of_range_current_profile_is_refused_not_panicking() {
        let (mut s, st, _tmp) = session("brk3");
        st.borrow_mut().current = 0;
        assert!(s.controls().is_ok(), "shown read-only, not an error");
        assert_eq!(s.read_only.as_deref(), Some(NO_PROFILE));
        s.set("discard", &Value::Trigger).unwrap(); // reloads the last profile, read-only
        assert_eq!(s.active, 1, "active stays valid");
        assert_eq!(s.read_only.as_deref(), Some(NO_PROFILE));
        st.borrow_mut().current = 1;
        s.controls().unwrap();
        assert!(s.read_only.is_none(), "recovers on the next poll");
    }

    #[test]
    fn host_mode_entered_mid_session_blocks_save() {
        let (mut s, st, _tmp) = session("brk6");
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        st.borrow_mut().onboard_mode = 2;
        let e = s.save().unwrap_err();
        assert!(e.to_string().contains("host mode"), "{e}");
        assert!(s.set("profile", &Value::Index(1)).is_err());
        assert!(no_writes(&st));
        assert!(s.dirty(), "edits kept");
    }

    fn flash_frames(st: &Rc<RefCell<State>>) -> usize {
        let st = st.borrow();
        st.log
            .iter()
            .filter(|(f, n, _)| *f == F_ONBOARD_PROFILES && (6..=8).contains(n))
            .count()
    }

    #[test]
    fn profile_changed_during_the_backup_is_refused() {
        let (mut s, st, tmp) = session("during-backup");
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        // Another tool writes profile 1 while the backup reads the last ROM sector.
        st.borrow_mut().trigger = Some((
            0x0101,
            Box::new(|f: &mut State| {
                let mut p = Profile(f.sectors[&1]);
                p.set_dpi(4, 6450);
                f.sectors.insert(1, p.sealed());
            }),
        ));
        let e = s.save().unwrap_err();
        assert!(e.to_string().contains("changed on the mouse"), "{e}");
        assert_eq!(flash_frames(&st), 0);
        assert!(tmp.0.exists(), "the backup ran first");
        assert_eq!(
            Profile(st.borrow().sectors[&1]).dpi(4),
            6450,
            "the other tool's change kept"
        );
    }

    #[test]
    fn host_mode_entered_during_the_backup_is_refused() {
        let (mut s, st, _tmp) = session("host-backup");
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        st.borrow_mut().trigger = Some((0x0101, Box::new(|f: &mut State| f.onboard_mode = 2)));
        assert!(s.save().unwrap_err().to_string().contains("host mode"));
        assert_eq!(flash_frames(&st), 0);
    }

    #[test]
    fn directory_corrupted_mid_session_is_refused() {
        let (mut s, st, _tmp) = session("dir-mid");
        st.borrow_mut().sectors.get_mut(&0).unwrap()[40] ^= 1;
        assert!(s.select_profile(2).unwrap_err().to_string().contains("CRC"));
        assert!(no_writes(&st));
    }

    #[test]
    fn failed_read_after_a_profile_switch_keeps_the_old_profile() {
        for n in 16..32 {
            let (mut s, st, _tmp) = session(&format!("switch-{n}"));
            st.borrow_mut().current = 2; // the profile button switched profiles
            st.borrow_mut().fail_after_reads = Some((n, HW_ERROR));
            assert!(s.controls().is_err(), "n={n}");
            assert_eq!((s.active, &s.flash.0[..]), (1, P1), "n={n}");
            assert!(s.read_only.is_some());
            // The next poll reloads and recovers.
            let c = s.controls().unwrap();
            assert_eq!((s.active, s.read_only.as_deref()), (2, None));
            assert!(matches!(
                find(&c, "profile"),
                Kind::Choice { index: Some(1), .. }
            ));
        }
    }

    #[test]
    fn a_failed_reload_can_be_retried() {
        let (mut s, st, _tmp) = session("retry");
        st.borrow_mut().fail_next = Some((F_ONBOARD_PROFILES, 5, HW_ERROR));
        assert!(s.set("discard", &Value::Trigger).is_err());
        assert_eq!(s.read_only.as_deref(), Some(READ_FAILED));
        // No staged edits: the next poll retries, and Discard is offered meanwhile.
        let c = s.controls().unwrap();
        assert!(s.read_only.is_none());
        assert!(c.iter().any(|c| c.id == "discard"));
    }

    #[test]
    fn discard_is_offered_while_read_only() {
        let (mut s, st, _tmp) = session_with("ro-discard", |f| f.onboard_mode = 2);
        let c = s.controls().unwrap();
        assert!(c.iter().find(|c| c.id == "discard").unwrap().enabled);
        assert!(!c.iter().find(|c| c.id == "save").unwrap().enabled);
        assert!(no_writes(&st));
    }

    #[test]
    fn host_mode_clears_when_onboard_mode_returns() {
        let (mut s, st, _tmp) = session("host-back");
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        st.borrow_mut().onboard_mode = 2;
        assert!(s.save().is_err());
        st.borrow_mut().onboard_mode = 1;
        s.save().unwrap();
        assert_eq!(
            Profile(st.borrow().sectors[&1]).dpi(0),
            500,
            "edits kept and saved"
        );
    }

    #[test]
    fn host_mode_without_a_current_profile_opens_read_only() {
        let (mut s, st, _tmp) = session_with("host-zero", |f| {
            f.onboard_mode = 2;
            f.current = 0;
        });
        assert_eq!(s.read_only.as_deref(), Some(HOST_MODE));
        assert_eq!(s.active, 1);
        assert!(s.controls().is_ok());
        assert!(no_writes(&st));
    }

    #[test]
    fn discard_and_save_show_the_saved_lighting() {
        let (mut s, st, _tmp) = session("show-saved");
        s.set("led1_effect", &Value::Index(1)).unwrap(); // preview fixed
        s.set("discard", &Value::Trigger).unwrap();
        let sent = |st: &Rc<RefCell<State>>| -> Vec<Vec<u8>> {
            let st = st.borrow();
            st.log
                .iter()
                .filter(|(f, n, _)| *f == F_COLOR_LED_EFFECTS && *n == 3)
                .map(|(_, _, p)| p[..13].to_vec())
                .collect()
        };
        // Both zones back to the profile's colour cycle (index 2, 8000 ms, 100 %), RAM only.
        let cycle = |z| vec![z, 2, 0, 0, 0, 0, 0, 0x1F, 0x40, 0, 0, 0, 0];
        assert_eq!(sent(&st)[1..], [cycle(0), cycle(1)]);
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        s.set("save", &Value::Trigger).unwrap();
        assert_eq!(sent(&st)[3..], [cycle(0), cycle(1)]);
    }

    /// A scene is staged, so the app's own Save writes it into the profile and shows it again
    /// after the firmware's reload; the stored cycle never comes back (#203).
    #[test]
    fn a_scene_survives_the_apps_own_save() {
        let (mut s, st, _tmp) = session("scene-save");
        for (c, v) in &scene_plan(&Scene::Static([255, 255, 255]), None, false).changes {
            s.set(c, v).unwrap();
        }
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        s.set("save", &Value::Trigger).unwrap();
        let white = |z| vec![z, 1, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0];
        let st = st.borrow();
        let leds: Vec<Vec<u8>> = st
            .log
            .iter()
            .filter(|(f, n, _)| *f == F_COLOR_LED_EFFECTS && *n == 3)
            .map(|(_, _, p)| p[..13].to_vec())
            .collect();
        assert_eq!(
            leds[leds.len() - 2..],
            [white(0), white(1)],
            "re-sent after the save"
        );
        let saved = Profile(st.sectors[&1]);
        assert_eq!(
            saved.led_bytes(0)[..4],
            [1, 255, 255, 255],
            "saved with the profile"
        );
        assert_eq!(saved.led_bytes(1)[..4], [1, 255, 255, 255]);
    }

    /// The macro scan's reads after a reload: profiles 1-5 and macro sectors 6-15, 16 each.
    const SCAN_READS: usize = 15 * 16;

    fn memory_reads(st: &Rc<RefCell<State>>) -> usize {
        let st = st.borrow();
        st.log
            .iter()
            .filter(|(f, n, _)| *f == F_ONBOARD_PROFILES && *n == 5)
            .count()
    }

    fn led_frames(st: &Rc<RefCell<State>>) -> usize {
        let st = st.borrow();
        st.log
            .iter()
            .filter(|(f, n, _)| *f == F_COLOR_LED_EFFECTS && *n == 3)
            .count()
    }

    #[test]
    fn a_bad_crc_outlasts_host_mode() {
        let (mut s, st, _tmp) = session_with("crc-host", |f| {
            f.sectors.get_mut(&1).unwrap()[100] ^= 1;
            f.onboard_mode = 2;
        });
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        st.borrow_mut().onboard_mode = 1;
        assert!(s.save().unwrap_err().to_string().contains("CRC"));
        s.controls().unwrap();
        assert!(s.save().unwrap_err().to_string().contains("CRC"));
        assert_eq!(flash_frames(&st), 0, "a corrupt profile is never resealed");
    }

    #[test]
    fn select_keeps_a_directory_change_made_during_the_backup() {
        let (mut s, st, _tmp) = session("select-backup");
        // Another tool enables profile 3 while our backup reads the last ROM sector.
        st.borrow_mut().trigger = Some((
            0x0101,
            Box::new(|f: &mut State| {
                let mut d = f.sectors[&0];
                enable_in_directory(&mut d, 3).unwrap();
                f.sectors.insert(0, d);
            }),
        ));
        s.select_profile(2).unwrap();
        let dir = parse_directory(&st.borrow().sectors[&0]);
        assert_eq!(dir[..3], [(1, true), (2, true), (3, true)]);
    }

    #[test]
    fn select_refuses_host_mode_entered_during_the_backup() {
        let (mut s, st, _tmp) = session("select-host");
        st.borrow_mut().trigger = Some((0x0101, Box::new(|f: &mut State| f.onboard_mode = 2)));
        assert!(
            s.select_profile(2)
                .unwrap_err()
                .to_string()
                .contains("host mode")
        );
        assert_eq!(flash_frames(&st), 0);
        assert_eq!(st.borrow().current, 1);
    }

    #[test]
    fn save_is_offered_again_when_onboard_mode_returns() {
        let (mut s, st, _tmp) = session_with("host-poll", |f| f.onboard_mode = 2);
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        let save_enabled = |s: &mut Session<Fake>| {
            s.controls()
                .unwrap()
                .iter()
                .find(|c| c.id == "save")
                .unwrap()
                .enabled
        };
        assert!(!save_enabled(&mut s));
        st.borrow_mut().onboard_mode = 1;
        assert!(save_enabled(&mut s));
        st.borrow_mut().onboard_mode = 2;
        assert!(!save_enabled(&mut s), "and disabled again when it leaves");
    }

    #[test]
    fn read_only_sessions_leave_the_lighting_alone() {
        for (name, tweak) in [
            (
                "ro-host",
                Box::new(|f: &mut State| f.onboard_mode = 2) as Box<dyn FnOnce(&mut State)>,
            ),
            (
                "ro-crc",
                Box::new(|f: &mut State| f.sectors.get_mut(&1).unwrap()[100] ^= 1),
            ),
        ] {
            let (mut s, st, _tmp) = session_with(name, tweak);
            s.set("discard", &Value::Trigger).unwrap();
            s.set("led1_effect", &Value::Index(1)).unwrap(); // staged, not previewed
            assert_eq!(s.staged.led(1), Led::Fixed([0xFF; 3]), "{name}");
            assert_eq!(led_frames(&st), 0, "{name}");
        }
    }

    #[test]
    fn host_mode_without_a_profile_doesnt_reload_every_poll() {
        let (mut s, st, _tmp) = session_with("host-poll-zero", |f| {
            f.onboard_mode = 2;
            f.current = 0;
        });
        let warm = memory_reads(&st);
        s.controls().unwrap(); // the macro scan, once per reload
        assert_eq!(
            memory_reads(&st) - warm,
            SCAN_READS,
            "the warm-up is only the scan"
        );
        let before = memory_reads(&st);
        s.controls().unwrap();
        s.controls().unwrap();
        assert_eq!(memory_reads(&st), before);
    }

    #[test]
    fn host_mode_entered_by_another_tool_stops_the_lighting_at_once() {
        let (mut s, st, _tmp) = session("host-leds");
        st.borrow_mut().onboard_mode = 2; // after open, behind our back
        s.set("led1_effect", &Value::Index(1)).unwrap();
        assert_eq!(led_frames(&st), 0, "no preview");
        s.staged = s.flash.clone();
        s.set("save", &Value::Trigger).unwrap(); // nothing staged: Ok, but no re-send
        assert_eq!(led_frames(&st), 0, "no re-send after Save");
        assert!(no_writes(&st));
    }

    #[test]
    fn a_bad_directory_crc_outlasts_host_mode() {
        let (mut s, st, _tmp) = session_with("dircrc-host", |f| {
            f.sectors.get_mut(&0).unwrap()[40] ^= 1;
            f.onboard_mode = 2;
        });
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        st.borrow_mut().onboard_mode = 1;
        s.controls().unwrap();
        assert!(s.save().unwrap_err().to_string().contains("CRC"));
        s.staged = s.flash.clone();
        assert!(s.select_profile(2).unwrap_err().to_string().contains("CRC"));
        assert_eq!(flash_frames(&st), 0);
    }

    #[test]
    fn a_profile_changed_on_the_mouse_is_refused_before_the_backup() {
        let (mut s, st, tmp) = session("changed-early");
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        st.borrow_mut().sectors.get_mut(&1).unwrap()[3] = 0x20;
        assert!(s.save().is_err());
        assert!(
            !tmp.0.exists(),
            "refused by the first check, before any backup"
        );
        assert_eq!(flash_frames(&st), 0);
    }

    #[test]
    fn select_decides_from_the_directory_on_the_mouse() {
        let (mut s, st, tmp) = session("select-fresh");
        // Another tool enabled profile 2 after we read the directory.
        let mut d = st.borrow().sectors[&0];
        enable_in_directory(&mut d, 2).unwrap();
        st.borrow_mut().sectors.insert(0, d);
        s.select_profile(2).unwrap();
        assert_eq!(
            flash_frames(&st),
            0,
            "already enabled on the mouse: no directory write"
        );
        assert!(!tmp.0.exists(), "and no backup");
        assert_eq!(st.borrow().current, 2);
    }

    #[test]
    fn no_reload_every_poll_in_host_mode_even_behind_a_crc_reason() {
        let (mut s, st, _tmp) = session_with("host-zero-crc", |f| {
            f.onboard_mode = 2;
            f.current = 0;
            f.sectors.get_mut(&1).unwrap()[100] ^= 1;
        });
        assert!(s.read_only.as_deref().unwrap().contains("CRC"));
        let warm = memory_reads(&st);
        s.controls().unwrap(); // the macro scan, once per reload
        assert_eq!(
            memory_reads(&st) - warm,
            SCAN_READS + 16,
            "the warm-up is only the scan, with the damaged sector read twice"
        );
        let before = memory_reads(&st);
        s.controls().unwrap();
        s.controls().unwrap();
        assert_eq!(memory_reads(&st), before);
    }

    #[test]
    fn save_with_nothing_staged_in_fresh_host_mode_leaves_the_lighting_alone() {
        let (mut s, st, _tmp) = session("host-save-first");
        st.borrow_mut().onboard_mode = 2; // nothing else happened since open
        s.set("save", &Value::Trigger).unwrap();
        assert_eq!(led_frames(&st), 0);
        assert!(no_writes(&st));
    }

    #[test]
    fn select_checks_the_crc_of_the_fresh_directory() {
        let (mut s, st, _tmp) = session("select-fresh-crc");
        st.borrow_mut().sectors.get_mut(&0).unwrap()[40] ^= 1; // after open
        assert!(s.select_profile(1).unwrap_err().to_string().contains("CRC"));
        assert!(no_writes(&st), "no fn3 and no flash frames");
    }

    #[test]
    fn select_skips_the_write_when_the_directory_is_already_right() {
        let (mut s, st, _tmp) = session("select-noop");
        // Another tool enables profile 2 while our backup runs.
        st.borrow_mut().trigger = Some((
            0x0101,
            Box::new(|f: &mut State| {
                let mut d = f.sectors[&0];
                enable_in_directory(&mut d, 2).unwrap();
                f.sectors.insert(0, d);
            }),
        ));
        s.select_profile(2).unwrap();
        assert_eq!(flash_frames(&st), 0, "nothing to write");
        assert_eq!(st.borrow().current, 2);
    }

    #[test]
    fn no_reload_every_poll_without_a_current_profile_in_onboard_mode() {
        let (mut s, st, _tmp) = session("onboard-zero");
        st.borrow_mut().current = 0;
        s.controls().unwrap(); // reads the macro scan once
        let before = memory_reads(&st);
        s.controls().unwrap();
        s.controls().unwrap();
        assert_eq!(memory_reads(&st), before);
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        assert!(
            s.save()
                .unwrap_err()
                .to_string()
                .contains("no active user profile")
        );
        assert!(no_writes(&st));
    }

    #[test]
    fn no_profile_clears_by_itself_when_a_profile_is_back() {
        let (mut s, st, _tmp) = session("noprof-back");
        st.borrow_mut().current = 0x0101; // a ROM profile
        s.controls().unwrap();
        assert_eq!(s.read_only.as_deref(), Some(NO_PROFILE));
        st.borrow_mut().current = 1;
        let before = memory_reads(&st);
        s.controls().unwrap(); // no Discard
        assert!(s.read_only.is_none());
        assert_eq!(
            memory_reads(&st) - before,
            32 + SCAN_READS,
            "exactly one reload (sectors 0 and 1)"
        );
        let after = memory_reads(&st);
        s.controls().unwrap();
        s.controls().unwrap();
        assert_eq!(memory_reads(&st), after, "none on later polls");
    }

    #[test]
    fn no_profile_clears_without_dropping_staged_edits() {
        let save_enabled = |s: &mut Session<Fake>| {
            s.controls()
                .unwrap()
                .iter()
                .find(|c| c.id == "save")
                .unwrap()
                .enabled
        };
        let (mut s, st, _tmp) = session("noprof-dirty");
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        st.borrow_mut().current = 0x0101;
        assert!(!save_enabled(&mut s));
        st.borrow_mut().current = 1;
        let before = memory_reads(&st);
        assert!(
            save_enabled(&mut s),
            "\"Unsaved changes\" with Save enabled again"
        );
        assert_eq!(memory_reads(&st), before, "no reload: the edits stay");
        assert!(s.dirty());
        s.save().unwrap();
        assert_eq!(Profile(st.borrow().sectors[&1]).dpi(0), 500);

        // The same in host mode: the reason becomes host mode, not None.
        let (mut s, st, _tmp) = session("noprof-dirty-host");
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        st.borrow_mut().current = 0x0101;
        s.controls().unwrap();
        st.borrow_mut().current = 1;
        st.borrow_mut().onboard_mode = 2;
        s.controls().unwrap();
        assert_eq!(s.read_only.as_deref(), Some(HOST_MODE));
    }

    #[test]
    fn a_failed_read_in_host_mode_without_a_profile_is_retried() {
        let (mut s, st, _tmp) = session_with("host-zero-retry", |f| {
            f.onboard_mode = 2;
            f.current = 0;
        });
        st.borrow_mut().fail_next = Some((F_ONBOARD_PROFILES, 5, HW_ERROR));
        assert!(s.set("discard", &Value::Trigger).is_err());
        assert_eq!(s.read_only.as_deref(), Some(READ_FAILED));
        s.controls().unwrap();
        assert_eq!(
            s.read_only.as_deref(),
            Some(HOST_MODE),
            "retried, back to host mode"
        );
    }

    #[test]
    fn a_rom_profile_in_onboard_mode_opens_read_only() {
        let (mut s, st, _tmp) = session_with("rom-open", |f| f.current = 0x0101);
        assert_eq!(s.read_only.as_deref(), Some(NO_PROFILE));
        assert_eq!(s.active, 1);
        let warm = memory_reads(&st);
        s.controls().unwrap(); // the macro scan, once per reload
        assert_eq!(
            memory_reads(&st) - warm,
            SCAN_READS,
            "the warm-up is only the scan"
        );
        let before = memory_reads(&st);
        s.controls().unwrap();
        s.controls().unwrap();
        assert_eq!(memory_reads(&st), before, "no reload on every poll");
        assert!(no_writes(&st));
    }

    #[test]
    fn no_write_when_host_mode_ends_without_a_current_profile() {
        let (mut s, st, _tmp) = session_with("host-end-zero", |f| {
            f.onboard_mode = 2;
            f.current = 0;
        });
        assert_eq!(s.read_only.as_deref(), Some(HOST_MODE));
        st.borrow_mut().onboard_mode = 1; // still no user profile, and no poll yet
        s.set("led1_effect", &Value::Index(1)).unwrap(); // staged, not previewed
        assert_eq!(led_frames(&st), 0);
        let e = s.save().unwrap_err();
        assert!(e.to_string().contains("no active user profile"), "{e}");
        assert!(no_writes(&st), "no flash frames and no fn3");
    }

    #[test]
    fn keeping_staged_edits_leaves_a_failed_read_alone() {
        let (mut s, st, _tmp) = session("dirty-read-failed");
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        st.borrow_mut().fail_next = Some((F_ONBOARD_PROFILES, 5, HW_ERROR));
        assert!(s.set("discard", &Value::Trigger).is_err()); // the reload fails, edits stay
        assert!(s.dirty());
        assert_eq!(s.read_only.as_deref(), Some(READ_FAILED));
        s.controls().unwrap(); // profile 1, in range: only NO_PROFILE would clear here
        assert_eq!(s.read_only.as_deref(), Some(READ_FAILED));
    }

    #[test]
    fn no_profile_turns_into_host_mode_when_the_mouse_enters_it() {
        let (mut s, st, _tmp) = session("noprof-to-host");
        st.borrow_mut().current = 0;
        s.controls().unwrap();
        assert_eq!(s.read_only.as_deref(), Some(NO_PROFILE));
        st.borrow_mut().onboard_mode = 2;
        s.controls().unwrap();
        assert_eq!(s.read_only.as_deref(), Some(HOST_MODE));
    }

    /// A fresh session opened in host mode with no profile, then onboard mode with still no
    /// user profile, and no poll yet: the state before every write action below.
    fn host_ended_without_profile(name: &str) -> (Session<Fake>, Rc<RefCell<State>>, TmpDir) {
        let (s, st, tmp) = session_with(name, |f| {
            f.onboard_mode = 2;
            f.current = 0;
        });
        st.borrow_mut().onboard_mode = 1;
        (s, st, tmp)
    }

    #[test]
    fn save_select_and_level_each_recheck_the_current_profile() {
        let (mut s, st, _tmp) = host_ended_without_profile("recheck-save");
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        assert!(
            s.save()
                .unwrap_err()
                .to_string()
                .contains("no active user profile")
        );
        assert!(no_writes(&st));
        // a pick is the way out (#425)
        let (mut s, st, _tmp) = host_ended_without_profile("recheck-select");
        s.select_profile(2).unwrap();
        assert_eq!(st.borrow().current, 2);
        let (mut s, st, _tmp) = host_ended_without_profile("recheck-level");
        let e = s.set("dpi_active", &Value::Index(0)).unwrap_err();
        assert!(e.to_string().contains("no active user profile"), "{e}");
        assert!(no_writes(&st), "no 0xC either");
    }

    #[test]
    fn a_reload_stays_pending_across_host_mode() {
        let (mut s, st, _tmp) = session("pending-host");
        st.borrow_mut().current = 0;
        s.controls().unwrap();
        assert_eq!(s.read_only.as_deref(), Some(NO_PROFILE));
        st.borrow_mut().onboard_mode = 2;
        s.controls().unwrap();
        assert_eq!(s.read_only.as_deref(), Some(HOST_MODE));
        // Another tool wrote profile 1 in host mode; then the mouse leaves host mode on it.
        let mut p = Profile(st.borrow().sectors[&1]);
        p.set_dpi(4, 6450);
        st.borrow_mut().sectors.insert(1, p.sealed());
        {
            let mut f = st.borrow_mut();
            f.onboard_mode = 1;
            f.current = 1;
        }
        let before = memory_reads(&st);
        s.controls().unwrap();
        assert_eq!(memory_reads(&st) - before, 32 + SCAN_READS, "one reload");
        assert_eq!((s.read_only.as_deref(), s.flash.dpi(4)), (None, 6450));
        let after = memory_reads(&st);
        s.controls().unwrap();
        assert_eq!(memory_reads(&st), after, "and only one");
    }

    #[test]
    fn a_failed_mode_read_blocks_every_write() {
        for (function, what) in [(2u8, "fn2"), (4, "fn4")] {
            let (mut s, st, _tmp) = session(&format!("modefail-save-{function}"));
            s.set("dpi1", &Value::Number(500.0)).unwrap();
            st.borrow_mut().fail_next = Some((F_ONBOARD_PROFILES, function, HW_ERROR));
            assert!(s.save().is_err(), "Save, {what}");
            let (mut s, st2, _tmp2) = session(&format!("modefail-select-{function}"));
            st2.borrow_mut().fail_next = Some((F_ONBOARD_PROFILES, function, HW_ERROR));
            assert!(s.select_profile(2).is_err(), "select, {what}");
            let (mut s, st3, _tmp3) = session(&format!("modefail-level-{function}"));
            st3.borrow_mut().fail_next = Some((F_ONBOARD_PROFILES, function, HW_ERROR));
            assert!(
                s.set("dpi_active", &Value::Index(0)).is_err(),
                "level, {what}"
            );
            let (mut s, st4, _tmp4) = session(&format!("modefail-led-{function}"));
            st4.borrow_mut().fail_next = Some((F_ONBOARD_PROFILES, function, HW_ERROR));
            s.set("led1_effect", &Value::Index(1)).unwrap(); // staged; preview skipped
            assert_eq!(led_frames(&st4), 0, "preview, {what}");
            for st in [&st, &st2, &st3, &st4] {
                assert!(no_writes(st), "{what}");
            }
        }
    }

    #[test]
    fn host_mode_starting_mid_session_leaves_a_reload_pending() {
        let (mut s, st, _tmp) = session("host-mid");
        assert!(s.read_only.is_none() && !s.reload_pending);
        st.borrow_mut().onboard_mode = 2;
        s.controls().unwrap();
        assert_eq!(s.read_only.as_deref(), Some(HOST_MODE));
        st.borrow_mut().onboard_mode = 1; // back on the same profile
        let before = memory_reads(&st);
        s.controls().unwrap();
        assert_eq!(
            memory_reads(&st) - before,
            32 + SCAN_READS,
            "one reload after host mode"
        );
        assert!(s.read_only.is_none() && !s.reload_pending);
    }

    #[test]
    fn opening_in_host_mode_leaves_a_reload_pending_without_polling_reloads() {
        let (mut s, st, _tmp) = session_with("host-open", |f| f.onboard_mode = 2);
        assert!(s.reload_pending, "set by reload() for host mode");
        let warm = memory_reads(&st);
        s.controls().unwrap(); // the macro scan, once per reload
        assert_eq!(
            memory_reads(&st) - warm,
            SCAN_READS,
            "the warm-up is only the scan"
        );
        let before = memory_reads(&st);
        s.controls().unwrap();
        s.controls().unwrap();
        assert_eq!(
            memory_reads(&st),
            before,
            "no reloads while still in host mode"
        );
        st.borrow_mut().onboard_mode = 1;
        s.controls().unwrap();
        assert_eq!(
            memory_reads(&st) - before,
            32 + SCAN_READS,
            "one reload once it's over"
        );
    }

    #[test]
    fn a_corrupt_profile_is_never_resealed_after_host_mode() {
        let (mut s, st, _tmp) = session_with("crc-host-trip", |f| {
            f.sectors.get_mut(&1).unwrap()[100] ^= 1;
        });
        assert!(s.read_only.as_deref().unwrap().contains("CRC"));
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        st.borrow_mut().onboard_mode = 2;
        s.controls().unwrap();
        st.borrow_mut().onboard_mode = 1;
        s.controls().unwrap();
        assert!(
            s.read_only.as_deref().unwrap().contains("CRC"),
            "{:?}",
            s.read_only
        );
        assert!(s.save().unwrap_err().to_string().contains("CRC"));
        assert_eq!(flash_frames(&st), 0);
    }

    #[test]
    fn macro_and_gshift_bindings() {
        // libratbag's and Solaar's readings of a macro binding.
        assert_eq!(
            Binding::decode(&[0x00, 0x06, 0x00, 0x10]),
            Binding::Macro {
                sector: 6,
                address: 0x10
            }
        );
        let m = Binding::Macro {
            sector: 0x0A,
            address: 0x0123,
        };
        assert_eq!(m.encode(), [0x00, 0x0A, 0x01, 0x23]);
        assert_eq!(Binding::decode(&m.encode()), m);
        // Solaar's "stop macro" (behaviour 1) stays raw.
        assert_eq!(
            Binding::decode(&[0x10, 0x06, 0, 0]),
            Binding::Raw([0x10, 0x06, 0, 0])
        );
        // The user's profiles: no macros in either bank; the G-Shift bank is unused.
        for sector in [P1, P2] {
            let p = Profile::from_sector(sector).unwrap();
            for i in 0..16 {
                assert!(!matches!(p.binding(i), Binding::Macro { .. }));
                assert_eq!(p.gshift_binding(i), Binding::Disabled, "slot {i}");
            }
        }
        let mut p = Profile::from_sector(P1).unwrap();
        p.set_gshift_binding(3, Binding::Special(0x03));
        assert_eq!(&p.0[96 + 12..96 + 16], &[0x90, 0x03, 0x00, 0x00]);
        assert_eq!(
            p.binding(3),
            Binding::Mouse(0x08),
            "the normal bank is untouched"
        );
    }

    #[test]
    fn macro_ops_round_trip_byte_exact() {
        let cases: [(MacroOp, &[u8]); 14] = [
            (MacroOp::Noop, &[0x00]),
            (MacroOp::Flow(0x02), &[0x02]),
            (
                MacroOp::Wheel {
                    horizontal: false,
                    delta: -3,
                },
                &[0x20, 0xFD],
            ),
            (
                MacroOp::Wheel {
                    horizontal: true,
                    delta: 2,
                },
                &[0x21, 0x02],
            ),
            (MacroOp::Delay(0x01F4), &[0x40, 0x01, 0xF4]),
            (
                MacroOp::Buttons {
                    down: true,
                    mask: 0x0001,
                },
                &[0x41, 0x00, 0x01],
            ),
            (
                MacroOp::Buttons {
                    down: false,
                    mask: 0x0001,
                },
                &[0x42, 0x00, 0x01],
            ),
            (
                MacroOp::Key {
                    down: true,
                    modifiers: 0x02,
                    key: 0x04,
                },
                &[0x43, 0x02, 0x04],
            ),
            (
                MacroOp::Key {
                    down: false,
                    modifiers: 0x02,
                    key: 0x04,
                },
                &[0x44, 0x02, 0x04],
            ),
            (
                MacroOp::Consumer {
                    down: true,
                    usage: 0x00E9,
                },
                &[0x45, 0x00, 0xE9],
            ),
            (
                MacroOp::Consumer {
                    down: false,
                    usage: 0x00E9,
                },
                &[0x46, 0x00, 0xE9],
            ),
            (
                MacroOp::Jump {
                    sector: 7,
                    offset: 0x0120,
                },
                &[0x60, 0x00, 0x07, 0x01, 0x20],
            ),
            (
                MacroOp::Move { dx: -10, dy: 300 },
                &[0x61, 0xFF, 0xF6, 0x01, 0x2C],
            ),
            (MacroOp::End, &[0xFF]),
        ];
        for (op, bytes) in cases {
            let mut out = vec![];
            op.encode(&mut out);
            assert_eq!(out, bytes, "{op:?}");
            assert_eq!(MacroOp::decode(bytes), Some((op, bytes.len())));
        }
        assert_eq!(MacroOp::decode(&[0x47, 0, 0]), None, "unknown opcode");
        assert_eq!(
            MacroOp::decode(&[0x60, 0x01, 0x06, 0, 0]),
            None,
            "a jump into ROM"
        );
        assert_eq!(MacroOp::decode(&[0x40, 0x01]), None, "truncated");
    }

    #[test]
    fn macros_decode_across_jumps_and_refuse_garbage() {
        // "Shift+A, 500 ms, volume up" split across sectors 6 and 7.
        let ops = [
            MacroOp::Key {
                down: true,
                modifiers: 0x02,
                key: 0x04,
            },
            MacroOp::Key {
                down: false,
                modifiers: 0x02,
                key: 0x04,
            },
            MacroOp::Delay(500),
            MacroOp::Consumer {
                down: true,
                usage: 0x00E9,
            },
            MacroOp::Consumer {
                down: false,
                usage: 0x00E9,
            },
        ];
        let mut s6 = [0xFFu8; SECTOR_SIZE];
        let mut s7 = [0xFFu8; SECTOR_SIZE];
        let mut first = vec![];
        for op in &ops[..3] {
            op.encode(&mut first);
        }
        MacroOp::Jump {
            sector: 7,
            offset: 0x10,
        }
        .encode(&mut first);
        s6[0x20..0x20 + first.len()].copy_from_slice(&first);
        let rest = encode_macro(&ops[3..]);
        s7[0x10..0x10 + rest.len()].copy_from_slice(&rest);
        let sectors = |s| match s {
            6 => Some(s6),
            7 => Some(s7),
            _ => None,
        };
        assert_eq!(decode_macro(sectors, 6, 0x20).unwrap(), ops);
        assert_eq!(encode_macro(&ops[..1]), [0x43, 0x02, 0x04, 0xFF]);

        // The mouse today: every macro sector erased, so any macro there is empty.
        let erased = |_| Some([0xFF; SECTOR_SIZE]);
        assert_eq!(decode_macro(erased, 6, 0), Ok(vec![]));
        // Garbage, a run into the CRC, a jump outside the macro area, a jump loop.
        let mut junk = [0xFFu8; SECTOR_SIZE];
        junk[0] = 0x47;
        assert_eq!(
            decode_macro(|_| Some(junk), 6, 0),
            Err(MacroError::UnknownOpcode {
                sector: 6,
                offset: 0,
                opcode: 0x47
            })
        );
        let mut tail = [0xFFu8; SECTOR_SIZE];
        tail[251..253].copy_from_slice(&[0x40, 0x01]);
        assert_eq!(
            decode_macro(|_| Some(tail), 6, 251),
            Err(MacroError::Truncated {
                sector: 6,
                offset: 251
            })
        );
        let mut out = [0xFFu8; SECTOR_SIZE];
        out[..5].copy_from_slice(&[0x60, 0x00, 0x01, 0x00, 0x00]); // jump to sector 1, a profile
        let macro_area = |s: u16| (6..16).contains(&s).then_some(out);
        assert_eq!(
            decode_macro(macro_area, 6, 0),
            Err(MacroError::BadSector(1))
        );
        let mut lp = [0xFFu8; SECTOR_SIZE];
        lp[..5].copy_from_slice(&[0x60, 0x00, 0x06, 0x00, 0x00]); // jumps to itself
        assert_eq!(decode_macro(|_| Some(lp), 6, 0), Err(MacroError::TooLong));
    }

    const TYPE_A: [MacroOp; 2] = [
        MacroOp::Key {
            down: true,
            modifiers: 0,
            key: 0x04,
        },
        MacroOp::Key {
            down: false,
            modifiers: 0,
            key: 0x04,
        },
    ];

    #[test]
    fn macro_sector_write_backs_up_seals_and_reads_back() {
        let (mut s, st, tmp) = session("macro-write");
        let data = sealed_macro(&TYPE_A);
        s.write_macro_sector(6, &data, &[0xFF; SECTOR_SIZE])
            .unwrap();
        assert_eq!(st.borrow().sectors[&6], data);
        assert!(tmp.0.exists(), "backed up first");
        let f = st.borrow();
        let first = f
            .log
            .iter()
            .find(|(ff, n, _)| *ff == F_ONBOARD_PROFILES && *n == 6)
            .unwrap();
        assert_eq!(first.2[..6], [0x00, 0x06, 0x00, 0x00, 0x00, 0xFF]);
        assert_eq!(&data[..7], &[0x43, 0x00, 0x04, 0x44, 0x00, 0x04, 0xFF]);
    }

    #[test]
    fn macro_sector_writes_are_guarded() {
        let (mut s, st, _tmp) = session("macro-guards");
        let data = sealed_macro(&TYPE_A);
        let erased = [0xFF; SECTOR_SIZE];
        // Each with its real bytes as `original`, so only the sector guard can refuse.
        for sector in [0, 1, 5, 16, 0x0100, 0x0101] {
            let real = st.borrow().sectors.get(&sector).copied().unwrap_or(erased);
            let e = s.write_macro_sector(sector, &data, &real).unwrap_err();
            assert!(
                e.to_string().contains("not a macro sector"),
                "{sector:#x}: {e}"
            );
        }
        assert!(
            s.write_macro_sector(6, &erased, &erased).is_err(),
            "unsealed"
        );
        let mut other = erased;
        other[0] = 0x00;
        assert!(
            s.write_macro_sector(6, &data, &other)
                .unwrap_err()
                .to_string()
                .contains("CRC is wrong"),
            "an original that is neither sealed nor erased"
        );
        assert!(
            s.write_macro_sector(6, &data, &sealed_macro(&[]))
                .unwrap_err()
                .to_string()
                .contains("changed")
        );
        st.borrow_mut().onboard_mode = 2;
        assert!(
            s.write_macro_sector(6, &data, &erased)
                .unwrap_err()
                .to_string()
                .contains("host")
        );
        assert_eq!(flash_frames(&st), 0);
    }

    #[test]
    fn a_failed_macro_write_leaves_a_sealed_sector() {
        // An erased sector goes back as the sealed empty macro, never as raw FF (caution 5).
        // The next step comes first each time (#1136).
        let again = |n| {
            format!(
                "Your changes are still on this page: press Save macro again.\nWriting Macro {n} \
                 failed: "
            )
        };
        let (mut s, st, _tmp) = session("macro-restore");
        st.borrow_mut().corrupt_next_write = true;
        let e = s.write_macro_sector(6, &sealed_macro(&TYPE_A), &[0xFF; SECTOR_SIZE]);
        let e = e.unwrap_err().to_string();
        assert!(e.starts_with(&again(1)), "{e}");
        assert!(e.ends_with("it holds an empty macro again"), "{e}");
        assert_eq!(st.borrow().sectors[&6], sealed_macro(&[]));
        // A sealed sector goes back byte for byte.
        let old = sealed_macro(&TYPE_A[..1]);
        st.borrow_mut().sectors.insert(7, old);
        st.borrow_mut().corrupt_next_write = true;
        let e = s.write_macro_sector(7, &sealed_macro(&TYPE_A), &old);
        let e = e.unwrap_err().to_string();
        assert!(e.starts_with(&again(2)), "{e}");
        assert!(e.ends_with("the old contents were written back"), "{e}");
        assert_eq!(st.borrow().sectors[&7], old);
        // Both writes failing: the error says what the sector holds now.
        st.borrow_mut().fail_writes = true;
        let e = s.write_macro_sector(7, &sealed_macro(&TYPE_A), &old);
        let e = e.unwrap_err().to_string();
        assert!(e.starts_with(&again(2)), "{e}");
        assert!(e.ends_with("; it holds its old contents"), "{e}");
        assert!(!e.contains("back failed"), "{e}");
        let e = s.write_macro_sector(8, &sealed_macro(&TYPE_A), &[0xFF; SECTOR_SIZE]);
        let e = e.unwrap_err().to_string();
        assert!(e.ends_with("; it holds its old contents"), "{e}");
    }

    /// The fake mouse, like the real one (#202's sitting), stores a sector without a CRC but
    /// refuses it at memoryWriteEnd.
    #[test]
    fn the_fake_refuses_a_crc_less_sector_at_write_end() {
        let (mut s, st, _tmp) = session("crc-less");
        assert!(s.write_raw(6, &[0xFF; SECTOR_SIZE]).is_err());
        assert_eq!(
            st.borrow().sectors[&6],
            [0xFF; SECTOR_SIZE],
            "stored anyway"
        );
        s.write_raw(6, &sealed_macro(&[])).unwrap();
    }

    #[test]
    fn macro_bindings_must_point_into_the_macro_sectors() {
        let (mut s, _st, _tmp) = session("macro-validate");
        for (sector, ok) in [
            (5u16, false),
            (6, true),
            (15, true),
            (16, false),
            (0x0101, false),
        ] {
            assert_eq!(s.is_macro_sector(sector), ok, "sector {sector:#x}");
        }
        // Whatever another tool left in a slot is kept, wherever it points.
        for sector in [0u8, 3, 6, 16] {
            let m = Binding::Macro { sector, address: 0 };
            s.flash.set_gshift_binding(4, m);
            s.flash.set_binding(8, m);
            assert!(
                s.validate(&s.flash.clone()).is_ok(),
                "kept, sector {sector}"
            );
        }
        // A new macro binding must point into a macro sector.
        let (mut s, _st, _tmp) = session("macro-validate-new");
        for (sector, ok) in [(6, true), (15, true), (0, false), (3, false), (16, false)] {
            let mut p = s.flash.clone();
            p.set_binding(8, Binding::Macro { sector, address: 0 });
            assert_eq!(s.validate(&p).is_ok(), ok, "sector {sector}");
        }
        let mut p = s.flash.clone();
        p.set_binding(
            8,
            Binding::Macro {
                sector: 3,
                address: 0,
            },
        );
        s.staged = p;
        assert!(s.save().is_err());
    }

    #[test]
    fn foreign_bindings_only_stay_where_they_were_read() {
        let (mut s, _st, _tmp) = session("foreign");
        let stop = Binding::Raw([0x10, 0x06, 0x00, 0x00]);
        s.flash.set_binding(5, stop);
        let mut p = s.flash.clone();
        assert!(s.validate(&p).is_ok(), "kept in place");
        p.set_binding(6, stop);
        assert!(s.validate(&p).is_err(), "copied to another button");
    }

    #[test]
    fn specials_go_in_the_factory_form_unless_the_slot_already_holds_them() {
        let mut p = Profile::from_sector(P1).unwrap(); // libratbag's form: 90 0C FF 00 on G9
        p.set_binding(8, Binding::Special(0x0C)); // the same special: kept as read
        assert_eq!(p.0[64..68], [0x90, 0x0C, 0xFF, 0x00]);
        p.set_binding(8, Binding::Special(0x0B)); // another special: the factory form
        assert_eq!(p.0[64..68], [0x90, 0x0B, 0x00, 0x00]);
        p.set_binding(8, Binding::Mouse(0x01));
        p.set_binding(8, Binding::Special(0x0B));
        assert_eq!(p.0[64..68], [0x90, 0x0B, 0x00, 0x00]);
    }

    #[test]
    fn bindings_convert_to_and_from_usages() {
        const LCTRL: u32 = 0x0007_00E0;
        const LSHIFT: u32 = 0x0007_00E1;
        let ctrl_c = Binding::Key {
            modifiers: 0x01,
            key: 0x06,
        };
        assert_eq!(binding_usages(ctrl_c), Some(vec![LCTRL, 0x0007_0006]));
        assert_eq!(usages_binding(&[LCTRL, 0x0007_0006]), Some(ctrl_c));
        assert_eq!(
            usages_binding(&[0x0007_0006, LCTRL]),
            Some(ctrl_c),
            "order doesn't matter"
        );
        let shift_only = Binding::Key {
            modifiers: 0x02,
            key: 0,
        };
        assert_eq!(binding_usages(shift_only), Some(vec![LSHIFT]));
        assert_eq!(usages_binding(&[LSHIFT]), Some(shift_only));
        assert_eq!(
            usages_binding(&[0x000C_00E9]),
            Some(Binding::Consumer(0x00E9))
        );
        assert_eq!(
            binding_usages(Binding::Consumer(0x00E9)),
            Some(vec![0x000C_00E9])
        );
        for bad in [
            &[][..],
            &[0x0007_0004, 0x0007_0005], // two keys
            &[0x000C_00E9, 0x000C_00EA], // two consumer keys
            &[LCTRL, 0x000C_00E9],       // a chord across pages
            &[0x0007_0001],              // not a key (model::valid_usage)
            &[0x0001_0001],              // another page
        ] {
            assert_eq!(usages_binding(bad), None, "{bad:x?}");
        }
        assert_eq!(binding_usages(Binding::Mouse(1)), None);
    }

    #[test]
    fn macro_steps_convert_to_ops_byte_exact() {
        let steps = [
            Step::Key {
                usage: 0x0007_00E1,
                down: true,
            }, // Shift
            Step::Key {
                usage: 0x0007_0004,
                down: true,
            }, // A
            Step::Key {
                usage: 0x0007_0004,
                down: false,
            },
            Step::Key {
                usage: 0x0007_00E1,
                down: false,
            },
            Step::Key {
                usage: 0x000C_00E9,
                down: true,
            }, // volume up
            Step::Key {
                usage: 0x000C_00E9,
                down: false,
            },
            Step::Button {
                button: 5,
                down: true,
            }, // forward
            Step::Button {
                button: 5,
                down: false,
            },
            Step::Delay(70_000), // two ops: 65535 + 4465
            Step::Move { dx: -10, dy: 300 },
            Step::Scroll { dx: 0, dy: 2 },
            Step::Scroll { dx: -1, dy: 0 },
        ];
        let ops = steps_to_ops(&steps).unwrap();
        assert_eq!(
            encode_macro(&ops),
            [
                0x43, 0x02, 0x00, 0x43, 0x00, 0x04, 0x44, 0x00, 0x04, 0x44, 0x02, 0x00, //
                0x45, 0x00, 0xE9, 0x46, 0x00, 0xE9, 0x41, 0x00, 0x10, 0x42, 0x00, 0x10, //
                0x40, 0xFF, 0xFF, 0x40, 0x11, 0x71, 0x61, 0xFF, 0xF6, 0x01, 0x2C, //
                0x20, 0x02, 0x21, 0xFF, 0xFF,
            ]
        );
        assert_eq!(macro_size(&steps), 40);
        // Back to steps: the long delay comes back as two, everything else as it was.
        let back = ops_to_steps(&ops).unwrap();
        assert_eq!(back[..8], steps[..8]);
        assert_eq!(back[8..10], [Step::Delay(65535), Step::Delay(4465)]);
        assert_eq!(back[10..], steps[9..]);
        assert_eq!(
            steps_to_ops(&[Step::Button {
                button: 0,
                down: true
            }]),
            None
        );
        assert_eq!(
            steps_to_ops(&[Step::Key {
                usage: 0x0007_0002,
                down: true
            }]),
            None
        );
        assert_eq!(
            macro_size(&[Step::Button {
                button: 17,
                down: true
            }]),
            usize::MAX
        );
        assert_eq!(macro_size(&[]), 1, "just the End");
    }

    #[test]
    fn device_ops_unfold_into_steps() {
        // A combined Ctrl+Shift+A press and release, as other tools may store it.
        let ops = [
            MacroOp::Key {
                down: true,
                modifiers: 0x03,
                key: 0x04,
            },
            MacroOp::Key {
                down: false,
                modifiers: 0x03,
                key: 0x04,
            },
            MacroOp::Buttons {
                down: true,
                mask: 0x0003,
            },
        ];
        assert_eq!(
            ops_to_steps(&ops).unwrap(),
            [
                Step::Key {
                    usage: 0x0007_00E0,
                    down: true
                },
                Step::Key {
                    usage: 0x0007_00E1,
                    down: true
                },
                Step::Key {
                    usage: 0x0007_0004,
                    down: true
                },
                Step::Key {
                    usage: 0x0007_0004,
                    down: false
                },
                Step::Key {
                    usage: 0x0007_00E0,
                    down: false
                },
                Step::Key {
                    usage: 0x0007_00E1,
                    down: false
                },
                Step::Button {
                    button: 1,
                    down: true
                },
                Step::Button {
                    button: 2,
                    down: true
                },
            ]
        );
        assert_eq!(
            ops_to_steps(&[MacroOp::Flow(0x02)]),
            None,
            "loops aren't shown"
        );
        assert_eq!(ops_to_steps(&[MacroOp::Noop]), None);
    }

    #[test]
    fn gshift_bank_edits_stage_through_the_profile() {
        let (mut s, st, _tmp) = session("gshift");
        let c = s.controls().unwrap();
        let Kind::KeyMap {
            actions, options, ..
        } = find(&c, "gshift_buttons")
        else {
            panic!()
        };
        assert_eq!(actions.len(), BUTTONS);
        let disabled = options.iter().position(|n| n == "Disabled").unwrap();
        assert!(
            actions.iter().all(|a| *a == Some(Action::Named(disabled))),
            "unused bank"
        );
        let dpi_up = options.iter().position(|n| n == "DPI up").unwrap();
        s.set("gshift_buttons", &Value::Action(0, Action::Named(dpi_up)))
            .unwrap(); // no left-click rule here
        assert!(s.dirty());
        s.save().unwrap();
        let saved = Profile(st.borrow().sectors[&1]);
        assert_eq!(saved.gshift_binding(0), Binding::Special(0x03));
        assert_eq!(&saved.0[96..100], &[0x90, 0x03, 0x00, 0x00]);
        assert_eq!(
            saved.binding(0),
            Binding::Mouse(0x01),
            "the normal bank is untouched"
        );
        assert!(
            s.set(
                "gshift_buttons",
                &Value::Action(BUTTONS, Action::Named(dpi_up))
            )
            .is_err()
        );
    }

    #[test]
    fn key_maps_show_both_banks() {
        let (mut s, _st, _tmp) = session("keymap");
        let Kind::KeyMap {
            keys,
            actions,
            options,
            max_keys,
        } = s.key_map(false)
        else {
            panic!()
        };
        assert_eq!(
            (keys.len(), max_keys, keys[10].label.as_str()),
            (BUTTONS, 9, "Wheel tilt left")
        );
        assert_eq!((keys[3].x, keys[3].y, keys[3].w), (0.0, 3.0, 4.0));
        let name = |a: &Option<Action>| match a {
            Some(Action::Named(n)) => options[*n].clone(),
            other => format!("{other:?}"),
        };
        assert_eq!(name(&actions[0]), "Left click");
        assert_eq!(name(&actions[8]), "Battery indicator");
        let named = actions_names().len();
        assert_eq!(options[named], "Macro 1");
        assert_eq!(options[named + 9], "Macro 10");
        assert_eq!(
            options.len(),
            named + 10,
            "no customs on the user's profile"
        );
        let Kind::KeyMap {
            actions, options, ..
        } = s.key_map(true)
        else {
            panic!()
        };
        assert!(
            actions
                .iter()
                .all(|a| matches!(a, Some(Action::Named(n)) if options[*n] == "Disabled"))
        );
    }

    #[test]
    fn key_map_actions_stage_bindings() {
        let (mut s, _st, _tmp) = session("keymap-set");
        let ctrl_c = vec![0x0007_00E0, 0x0007_0006];
        s.set_action(false, 8, &Action::Keys(ctrl_c.clone()))
            .unwrap();
        assert_eq!(
            s.staged.binding(8),
            Binding::Key {
                modifiers: 0x01,
                key: 0x06
            }
        );
        // Ctrl+C is also a named action ("Copy (Ctrl+C)"), which wins when shown.
        let Kind::KeyMap {
            actions, options, ..
        } = s.key_map(false)
        else {
            panic!()
        };
        assert!(matches!(&actions[8], Some(Action::Named(n)) if options[*n] == "Copy (Ctrl+C)"));
        s.set_action(true, 2, &Action::Keys(vec![0x0007_0004]))
            .unwrap(); // G-Shift: "a"
        assert_eq!(
            s.staged.gshift_binding(2),
            Binding::Key {
                modifiers: 0,
                key: 0x04
            }
        );
        let vol = actions_names()
            .iter()
            .position(|n| n == "Volume up")
            .unwrap();
        s.set_action(true, 0, &Action::Named(vol)).unwrap(); // no left-click rule in G-Shift
        // An erased macro slot can't be bound (#222 review): Macro 1 needs its macro first.
        let named = actions_names().len();
        let e = s.set_action(false, 8, &Action::Named(named)).unwrap_err();
        assert!(e.to_string().contains("write the macro first"), "{e}");
        // Written, it binds; the same again is a no-op.
        let key = |down| Step::Key {
            usage: 0x0007_0004,
            down,
        };
        let m = Macro {
            name: "Macro 1".into(),
            repeat: None,
            steps: Some(vec![key(true), key(false)]),
            bound: false,
        };
        s.set_macro(0, &m).unwrap();
        s.set_action(false, 8, &Action::Named(named)).unwrap();
        let bound = Binding::Macro {
            sector: 6,
            address: 0,
        };
        assert_eq!(s.staged.binding(8), bound);
        s.set_action(false, 8, &Action::Named(named)).unwrap();
        assert_eq!(s.staged.binding(8), bound);
        // Refused: left click, two keys, a bad option, a bad button.
        assert!(s.set_action(false, 0, &Action::Named(vol)).is_err());
        assert!(
            s.set_action(false, 8, &Action::Keys(vec![0x0007_0004, 0x0007_0005]))
                .is_err()
        );
        assert!(s.set_action(false, 8, &Action::Named(999)).is_err());
        assert!(s.set_action(false, BUTTONS, &Action::Keys(ctrl_c)).is_err());
    }

    #[test]
    fn unnamed_bindings_become_append_only_customs() {
        let (mut s, _st, _tmp) = session("keymap-custom");
        s.staged
            .set_binding(5, Binding::Raw([0x10, 0x06, 0x00, 0x00])); // a "stop macro"
        s.staged.set_binding(
            6,
            Binding::Macro {
                sector: 6,
                address: 0x20,
            },
        ); // not a slot start
        let Kind::KeyMap {
            actions, options, ..
        } = s.key_map(false)
        else {
            panic!()
        };
        let named = actions_names().len() + 10;
        assert_eq!(
            options[named..],
            ["Custom 10 06 00 00", "Custom 00 06 00 20"]
        );
        assert_eq!(actions[5], Some(Action::Named(named)));
        // Kept where it is; refused anywhere else.
        s.set_action(false, 5, &Action::Named(named)).unwrap();
        assert!(s.set_action(false, 7, &Action::Named(named)).is_err());
        // The list only grows: the customs stay after the bindings change.
        s.staged.set_binding(5, Binding::Disabled);
        let Kind::KeyMap { options: later, .. } = s.key_map(false) else {
            panic!()
        };
        assert_eq!(later[..options.len()], options[..]);
    }

    /// #761: a slot the driver won't replace refuses the steps on the page already.
    #[test]
    fn a_slot_that_stays_takes_no_steps() {
        let (mut s, st, _tmp) = session("macros-stay");
        let looping = sealed_macro(&[MacroOp::Flow(0x02)]);
        st.borrow_mut().sectors.insert(6, looping);
        let mut page = Control::new("macros", "Macros", s.macros_kind().unwrap());
        let typed = |slot| match one_key(0x0007_0004).0 {
            Value::Macro(_, m) => Value::Macro(slot, m),
            _ => unreachable!(),
        };
        let e = page.apply(&typed(0)).unwrap_err().to_string();
        assert!(e.contains("so it stays"), "{e}");
        s.set("macros", &typed(0)).unwrap_err();
        page.apply(&typed(1)).unwrap();
        s.set("macros", &typed(1)).unwrap();
        assert_eq!(st.borrow().sectors[&6], looping);
    }

    /// #761: another program's period isn't shown as the nearest one the slider has.
    #[test]
    fn a_period_out_of_range_is_told_as_it_is() {
        let (mut s, _st, _tmp) = session_with("period", |f| {
            let mut p = Profile(f.sectors[&1]);
            let led = [0x0A, 0xFF, 0, 0, 0x01, 0xF4, 0, 0x64, 0, 0, 0];
            p.0[P_LEDS..P_LEDS + 11].copy_from_slice(&led);
            f.sectors.insert(1, p.sealed());
        });
        let shown = |s: &mut Session<Fake>| {
            let page = s.controls().unwrap();
            let c = page.into_iter().find(|c| c.id == "led0_period").unwrap();
            let Kind::Slider { value, .. } = c.kind else {
                panic!()
            };
            (value, c.label.contains("(500 ms)"))
        };
        let (value, told) = shown(&mut s);
        assert!(value.is_nan() && told);
        s.set("led0_effect", &Value::Index(2)).unwrap();
        let (value, told) = shown(&mut s);
        assert!(value.is_nan() && told, "the other effect has it too");
        s.set("led0_period", &Value::Number(1000.0)).unwrap();
        assert_eq!(shown(&mut s), (1000.0, false));
        // nor one between two steps (#821)
        let between = Led::Cycle {
            period_ms: 3260,
            brightness: 100,
        };
        s.staged.set_led(0, between);
        assert!(shown(&mut s).0.is_nan());
    }

    /// #821: a zone's old look comes back after a replug too.
    #[test]
    fn an_effect_picked_again_after_a_replug_looks_as_before() {
        let mut m = Cabled::new("led-replug");
        m.page();
        let look = Led::Breathing {
            color: [0, 0x78, 0xFF],
            period_ms: 3000,
            brightness: 80,
        };
        m.with(|s| {
            s.staged.set_led(1, look);
            Ok(())
        })
        .unwrap();
        m.press("led1_effect@1", Value::Index(0)).unwrap();
        m.drop_out(|_| {});
        m.press("led1_effect@1", Value::Index(3)).unwrap();
        assert_eq!(m.with(|s| Ok(s.staged.led(1))).unwrap(), look);
    }

    /// #821: what a button has on the mouse can be picked again, byte for byte.
    #[test]
    fn a_buttons_saved_action_can_come_back() {
        // no name for it, a special with a parameter, and a macro the app can't show
        let words = [
            (5, [0x80, 0x01, 0x00, 0x20]),
            (6, [0x90, 0x0D, 0x00, 0x03]),
            (7, [0x00, 0x06, 0x00, 0x00]),
        ];
        let (mut s, st, _tmp) = session_with("saved-action", |f| {
            let mut p = Profile(f.sectors[&1]);
            for (i, word) in words {
                p.set_binding(i, Binding::Raw(word));
                p.0[P_BUTTONS + 4 * i..][..4].copy_from_slice(&word);
            }
            f.sectors.insert(1, p.sealed());
            f.sectors.insert(6, sealed_macro(&[MacroOp::Flow(0x02)]));
        });
        let Kind::KeyMap { actions, .. } = s.key_map(false) else {
            panic!()
        };
        let other = Action::Keys(vec![0x0007_0004]);
        let before = st.borrow().sectors.clone();
        for (i, word) in words {
            let old = actions[i].clone().unwrap();
            s.set_action(false, i, &other).unwrap();
            assert!(s.dirty());
            s.set_action(false, i, &old).unwrap();
            assert_eq!(s.staged.binding_word(i, false), word);
            assert!(!s.dirty(), "{word:02x?}");
        }
        assert!(no_writes(&st) && st.borrow().sectors == before);
        // on another button it's still refused
        let e = s.set_action(false, 8, actions[5].as_ref().unwrap());
        assert!(e.unwrap_err().to_string().contains("its own button"));
        // and a save of something else keeps them
        s.set_action(false, 7, &other).unwrap();
        s.set_action(false, 7, actions[7].as_ref().unwrap())
            .unwrap();
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        s.save().unwrap();
        let mut want = Profile(before[&1]);
        want.set_dpi(0, 500);
        assert_eq!(st.borrow().sectors[&1], want.sealed());
    }

    #[test]
    fn macros_show_slots_read_only() {
        let (mut s, st, _tmp) = session("macros-kind");
        // Slot 2 (sector 7) holds "a", bound to G9's G-Shift slot; slot 3 holds a loop.
        st.borrow_mut().sectors.insert(7, sealed_macro(&TYPE_A));
        st.borrow_mut()
            .sectors
            .insert(8, sealed_macro(&[MacroOp::Flow(0x02)]));
        s.staged.set_gshift_binding(
            8,
            Binding::Macro {
                sector: 7,
                address: 0,
            },
        );
        let Kind::Macros {
            macros,
            buttons,
            max_bytes,
            max_total,
            size,
            steps,
            ..
        } = s.macros_kind().unwrap()
        else {
            panic!()
        };
        assert_eq!((macros.len(), buttons, max_bytes), (10, 5, 253));
        assert_eq!(max_total, usize::MAX, "no limit for all together (#580)");
        assert_eq!(steps, MACRO_STEPS, "the kinds run live (#24)");
        assert_eq!(macros[0].steps, Some(vec![]), "erased = empty");
        assert!(!macros[0].bound);
        assert_eq!(
            macros[1].steps,
            Some(vec![
                Step::Key {
                    usage: 0x0007_0004,
                    down: true
                },
                Step::Key {
                    usage: 0x0007_0004,
                    down: false
                },
            ])
        );
        assert!(macros[1].bound);
        assert_eq!(macros[2].steps, None, "loops can't be shown");
        assert_eq!((size.0)(&[Step::Delay(1)]), 4);
        // An unchanged macro writes nothing (#24 caution 4); an unreadable slot is refused.
        s.set_macro(0, &macros[0].clone()).unwrap();
        let mut loop_slot = macros[2].clone();
        loop_slot.steps = Some(vec![]);
        assert!(s.set_macro(2, &loop_slot).is_err());
        assert!(no_writes(&st));
    }

    /// The sector the live G-Shift step writes, from the given profile 1.
    /// `own_slot` also fills G9's own G-Shift slot with left click, as G HUB never leaves it
    /// empty (libratbag#1089); the second try if the first doesn't engage (#97).
    fn gshift_test_sector(p1: &[u8; SECTOR_SIZE], own_slot: bool) -> [u8; SECTOR_SIZE] {
        let mut p = Profile(*p1);
        p.set_binding(8, Binding::Special(0x0B)); // G9: battery check -> G-Shift
        p.set_gshift_binding(
            7,
            Binding::Key {
                modifiers: 0,
                key: 0x04,
            },
        ); // G-Shift + G8: "a"
        if own_slot {
            p.set_gshift_binding(8, Binding::Mouse(0x01)); // G-Shift + G9: left click
        }
        p.sealed()
    }

    #[test]
    fn the_g_shift_test_writes_exactly_the_checked_bytes() {
        let original: [u8; SECTOR_SIZE] = P1.try_into().unwrap();
        let new = gshift_test_sector(&original, false);
        let diff: Vec<usize> = (0..SECTOR_SIZE)
            .filter(|&i| new[i] != original[i])
            .collect();
        assert_eq!(diff, [65, 66, 124, 125, 126, 127, 253, 254]);
        // G HUB's own G-Shift binding on this mouse (libratbag#1089), and the ROM's form.
        assert_eq!(new[64..68], [0x90, 0x0B, 0x00, 0x00]);
        assert_eq!(new[124..128], [0x80, 0x02, 0x00, 0x04]);
        assert_eq!(new[253..255], [0x72, 0x0C]);
        assert!(crc_ok(&new));
        let second = gshift_test_sector(&original, true);
        let diff: Vec<usize> = (0..SECTOR_SIZE).filter(|&i| second[i] != new[i]).collect();
        assert_eq!(diff, [128, 129, 130, 131, 253, 254]);
        assert_eq!(second[128..132], [0x80, 0x01, 0x00, 0x01]);
        assert_eq!(second[253..255], [0x42, 0xB0]);
        assert!(crc_ok(&second));
    }

    #[test]
    fn another_tools_words_in_hidden_slots_never_block_saving() {
        let (mut s, st, _tmp) = session_with("hidden-slots", |f| {
            let mut p = Profile(f.sectors[&1]);
            p.0[32 + 4 * 12..32 + 4 * 13].copy_from_slice(&[0, 0, 0, 0]); // slot 13: all zero
            p.0[96 + 4 * 14..96 + 4 * 15].copy_from_slice(&[0x00, 0x02, 0x00, 0x10]); // into a profile
            f.sectors.insert(1, p.sealed());
        });
        s.set("dpi1", &Value::Number(500.0)).unwrap();
        s.save().unwrap();
        let saved = Profile(st.borrow().sectors[&1]);
        assert_eq!(saved.dpi(0), 500);
        assert_eq!(saved.binding_word(12, false), [0, 0, 0, 0], "kept");
    }

    #[test]
    fn macro_slots_hold_only_their_own_macro() {
        let erased = [0xFF; SECTOR_SIZE];
        let (mut s, st, _tmp) = session_with("macro-shared", |f| {
            // Sector 6: a macro that jumps to sector 7 at offset 0x10.
            let mut d = erased;
            let mut m = vec![];
            TYPE_A[0].encode(&mut m);
            MacroOp::Jump {
                sector: 7,
                offset: 0x10,
            }
            .encode(&mut m);
            d[..m.len()].copy_from_slice(&m);
            seal(&mut d);
            f.sectors.insert(6, d);
            let mut d = erased;
            let rest = encode_macro(&TYPE_A[1..]);
            d[0x10..0x10 + rest.len()].copy_from_slice(&rest);
            seal(&mut d);
            f.sectors.insert(7, d);
            // Sector 8: bound from profile 3 (not the active one), at offset 0.
            f.sectors.insert(8, sealed_macro(&TYPE_A));
            let mut p3 = Profile(f.sectors[&3]);
            p3.set_binding(
                9,
                Binding::Macro {
                    sector: 8,
                    address: 0,
                },
            );
            f.sectors.insert(3, p3.sealed());
            // Sector 9: a profile points into it past offset 0.
            f.sectors.insert(9, sealed_macro(&TYPE_A));
            let mut p4 = Profile(f.sectors[&4]);
            p4.set_binding(
                9,
                Binding::Macro {
                    sector: 9,
                    address: 3,
                },
            );
            f.sectors.insert(4, p4.sealed());
        });
        let Kind::Macros { macros, .. } = s.macros_kind().unwrap() else {
            panic!()
        };
        assert_eq!(
            macros[0].steps.as_ref().map(|s| s.len()),
            Some(2),
            "6 follows its jump"
        );
        assert_eq!(macros[1].steps, None, "7 holds 6's continuation");
        assert_eq!(
            (macros[2].steps.is_some(), macros[2].bound),
            (true, true),
            "8, bound from profile 3"
        );
        assert_eq!(macros[3].steps, None, "9 is pointed into past offset 0");
        assert_eq!(macros[4].steps, Some(vec![]), "10 is erased");
        // Cached until a write or a reload.
        let before = st.borrow().log.len();
        s.macros_kind().unwrap();
        assert_eq!(st.borrow().log.len(), before, "no reads the second time");
        s.set("discard", &Value::Trigger).unwrap();
        let after_reload = st.borrow().log.len();
        s.macros_kind().unwrap();
        assert!(
            st.borrow().log.len() > after_reload,
            "read again after a reload"
        );
    }

    /// #24 caution 3: a walk that stops at an unknown op or a bad CRC can't say where its
    /// macro goes on, so no slot is readable (or writable) then, not even an erased one.
    #[test]
    fn a_walk_that_stops_early_makes_every_slot_unreadable() {
        let erased = [0xFF; SECTOR_SIZE];
        for (name, bytes) in [
            // Sector 6: an op the decoder doesn't know (0x70), then what could be a jump.
            ("unknown-op", {
                let mut d = erased;
                d[..3].copy_from_slice(&[0x43, 0x00, 0x04]);
                d[3] = 0x70;
                seal(&mut d);
                d
            }),
            ("bad-crc", {
                let mut d = sealed_macro(&TYPE_A);
                d[0] ^= 1;
                d
            }),
            // A jump back to its own start: a loop, even though it stays in its sector.
            ("self-jump", {
                let mut d = erased;
                let mut m = vec![];
                TYPE_A[0].encode(&mut m);
                MacroOp::Jump {
                    sector: 6,
                    offset: 0,
                }
                .encode(&mut m);
                d[..m.len()].copy_from_slice(&m);
                seal(&mut d);
                d
            }),
        ] {
            let (mut s, st, _tmp) = session_with(name, |f| {
                f.sectors.insert(6, bytes);
            });
            let kind = s.macros_kind().unwrap();
            let Kind::Macros { macros, .. } = &kind else {
                panic!()
            };
            assert!(macros.iter().all(|m| m.steps.is_none()), "{name}");
            let m = Macro {
                name: "Macro 2".into(),
                repeat: None,
                steps: Some(vec![]),
                bound: false,
            };
            // what the editor says before anything is sent (#500)
            let page = Control::new("macros", "Macros", kind).apply(&Value::Macro(1, m.clone()));
            let e = page.unwrap_err().to_string();
            assert!(e.contains("can't read any macro"), "{name}: {e}");
            let e = s.set_macro(1, &m).unwrap_err().to_string();
            let why = match name {
                "bad-crc" => "Macro 1 on the mouse is damaged",
                _ => "can't read",
            };
            assert!(e.contains(why), "{name}: {e}");
            assert!(no_writes(&st), "{name}");
        }
    }

    /// Caution 3's one exemption is the scan's own walk of a slot another macro continues
    /// into. A button bound to that slot's offset 0 runs those bytes, so its failure counts.
    #[test]
    fn a_bound_start_inside_another_macro_makes_every_slot_unreadable() {
        let erased = [0xFF; SECTOR_SIZE];
        let (mut s, _st, _tmp) = session_with("bound-continuation", |f| {
            // Sector 6 jumps to sector 7 at 0x10; sector 7's offset 0 holds an unknown op.
            let mut d = erased;
            let mut m = vec![];
            TYPE_A[0].encode(&mut m);
            MacroOp::Jump {
                sector: 7,
                offset: 0x10,
            }
            .encode(&mut m);
            d[..m.len()].copy_from_slice(&m);
            seal(&mut d);
            f.sectors.insert(6, d);
            let mut d = erased;
            d[0] = 0x70;
            let rest = encode_macro(&TYPE_A[1..]);
            d[0x10..0x10 + rest.len()].copy_from_slice(&rest);
            seal(&mut d);
            f.sectors.insert(7, d);
            let mut p1 = Profile(f.sectors[&1]);
            p1.set_binding(
                8,
                Binding::Macro {
                    sector: 7,
                    address: 0,
                },
            );
            f.sectors.insert(1, p1.sealed());
        });
        let Kind::Macros { macros, .. } = s.macros_kind().unwrap() else {
            panic!()
        };
        assert!(macros.iter().all(|m| m.steps.is_none()));
    }

    /// A loop across two slots (6 jumps to 7, 7 back to 6) fails both walks; a failed walk
    /// can't vouch for another, so every slot is unreadable (#222 fix check).
    #[test]
    fn a_loop_across_two_slots_makes_every_slot_unreadable() {
        let jump_to = |sector| {
            let mut d = [0xFF; SECTOR_SIZE];
            let mut m = vec![];
            TYPE_A[0].encode(&mut m);
            MacroOp::Jump { sector, offset: 0 }.encode(&mut m);
            d[..m.len()].copy_from_slice(&m);
            seal(&mut d);
            d
        };
        let (mut s, _st, _tmp) = session_with("two-slot-loop", |f| {
            f.sectors.insert(6, jump_to(7));
            f.sectors.insert(7, jump_to(6));
        });
        let Kind::Macros { macros, .. } = s.macros_kind().unwrap() else {
            panic!()
        };
        assert!(macros.iter().all(|m| m.steps.is_none()));
    }

    /// Macro words that point outside the slots (sector 0, a profile sector) aren't walked,
    /// and a failing walk from a slot past the mouse's buttons isn't counted, so neither
    /// locks the slots (#222 review).
    #[test]
    fn foreign_macro_words_leave_the_slots_readable() {
        let (mut s, _st, _tmp) = session_with("foreign-macro-words", |f| {
            let mut p2 = Profile(f.sectors[&2]);
            p2.set_binding(9, Binding::Raw([0x00, 0x00, 0x00, 0x00]));
            p2.set_binding(10, Binding::Raw([0x00, 0x03, 0x00, 0x00]));
            f.sectors.insert(2, p2.sealed());
            // Slot 14 (past the 11 buttons) points into sector 8 at offset 1, where its bytes
            // read as an unknown op; from offset 0 they're a delay of 0x7000 ms, then End.
            let mut d = [0xFF; SECTOR_SIZE];
            d[..3].copy_from_slice(&[0x40, 0x70, 0x00]);
            seal(&mut d);
            f.sectors.insert(8, d);
            let mut p3 = Profile(f.sectors[&3]);
            p3.set_binding(
                14,
                Binding::Macro {
                    sector: 8,
                    address: 1,
                },
            );
            f.sectors.insert(3, p3.sealed());
        });
        let Kind::Macros { macros, .. } = s.macros_kind().unwrap() else {
            panic!()
        };
        assert_eq!(
            macros[0].steps,
            Some(vec![]),
            "sector 6 is erased and readable"
        );
        assert_eq!(macros[1].steps, Some(vec![]), "sector 7 too");
        assert_eq!(
            macros[2].steps,
            Some(vec![Step::Delay(0x7000)]),
            "sector 8 reads from offset 0; the failed walk from 8:1 doesn't mark it shared"
        );
    }

    #[test]
    fn macro_writes_back_up_first_and_need_format_1() {
        let (mut s, st, _tmp) = session("macro-order");
        s.write_macro_sector(6, &sealed_macro(&TYPE_A), &[0xFF; SECTOR_SIZE])
            .unwrap();
        let f = st.borrow();
        let first_write = f
            .log
            .iter()
            .position(|(ff, n, _)| *ff == F_ONBOARD_PROFILES && *n == 6)
            .unwrap();
        let rom_read = f
            .log
            .iter()
            .position(|(ff, n, p)| *ff == F_ONBOARD_PROFILES && *n == 5 && p[..2] == [1, 1]);
        assert!(
            rom_read.unwrap() < first_write,
            "the full backup comes first"
        );
        drop(f);
        s.macro_format = 2;
        let e = s
            .write_macro_sector(7, &sealed_macro(&TYPE_A), &[0xFF; SECTOR_SIZE])
            .unwrap_err();
        assert!(e.to_string().contains("format 2"), "{e}");
        let Kind::Macros { macros, .. } = s.macros_kind().unwrap() else {
            panic!()
        };
        assert!(
            macros.iter().all(|m| m.steps.is_none()),
            "nothing decoded in another format"
        );
    }

    #[test]
    fn custom_words_stay_byte_for_byte() {
        let (mut s, _st, _tmp) = session("custom-raw");
        let word = [0x90, 0x0D, 0x00, 0x03]; // a special with a parameter byte the app can't name
        s.staged.0[32 + 4 * 6..32 + 4 * 7].copy_from_slice(&word);
        let Kind::KeyMap { actions, .. } = s.key_map(false) else {
            panic!()
        };
        let Some(action) = actions[6].clone() else {
            panic!()
        };
        s.set_action(false, 6, &action).unwrap();
        assert_eq!(
            s.staged.binding_word(6, false),
            word,
            "re-applied in place, unchanged"
        );
        // Keys the model refuses become customs, not Keys actions.
        assert_eq!(
            binding_usages(Binding::Key {
                modifiers: 0,
                key: 0
            }),
            None
        );
        assert_eq!(
            binding_usages(Binding::Key {
                modifiers: 0,
                key: 0x01
            }),
            None
        );
        assert_eq!(
            binding_usages(Binding::Key {
                modifiers: 0,
                key: 0xF0
            }),
            None
        );
    }

    #[test]
    fn new_foreign_words_are_refused_in_the_g_shift_bank_too() {
        let (s, _st, _tmp) = session("gshift-foreign");
        for word in [
            Binding::Raw([0x10, 0x06, 0x00, 0x00]),
            Binding::Macro {
                sector: 3, // a profile, not a macro sector
                address: 0,
            },
        ] {
            let mut p = s.flash.clone();
            p.set_gshift_binding(3, word);
            assert!(s.validate(&p).is_err(), "{word:?}");
        }
    }

    #[test]
    fn a_mouse_without_a_g_shift_bank_hides_and_refuses_it() {
        let (mut s, st, _tmp) = session("no-gshift");
        s.gshift = false; // as on a descriptor whose mechanical layout has no G-Shift bank
        let c = s.controls().unwrap();
        assert!(!c.iter().any(|c| c.id == "gshift_buttons"));
        assert!(
            s.set("gshift_buttons", &Value::Action(0, Action::Named(0)))
                .is_err()
        );
        assert!(
            s.set_action(true, 0, &Action::Keys(vec![0x0007_0004]))
                .is_err()
        );
        let mut p = s.flash.clone();
        p.set_gshift_binding(0, Binding::Special(0x03));
        assert!(s.validate(&p).is_err());
        assert!(no_writes(&st));
    }

    #[test]
    fn a_jump_into_a_bad_crc_sector_makes_the_slot_unknown() {
        let (mut s, _st, _tmp) = session_with("jump-bad-crc", |f| {
            let mut d = [0xFFu8; SECTOR_SIZE];
            let mut m = vec![];
            MacroOp::Jump {
                sector: 7,
                offset: 0,
            }
            .encode(&mut m);
            d[..m.len()].copy_from_slice(&m);
            seal(&mut d);
            f.sectors.insert(6, d);
            let mut bad = sealed_macro(&TYPE_A);
            bad[0] ^= 1;
            f.sectors.insert(7, bad);
        });
        let Kind::Macros { macros, .. } = s.macros_kind().unwrap() else {
            panic!()
        };
        assert_eq!(macros[0].steps, None, "6 jumps into a bad-CRC sector");
        assert_eq!(macros[1].steps, None);
    }

    #[test]
    fn a_macro_write_clears_the_scan_cache() {
        let (mut s, st, _tmp) = session("cache-write");
        let Kind::Macros { macros, .. } = s.macros_kind().unwrap() else {
            panic!()
        };
        assert_eq!(macros[0].steps, Some(vec![]));
        s.write_macro_sector(6, &sealed_macro(&TYPE_A), &[0xFF; SECTOR_SIZE])
            .unwrap();
        let before = st.borrow().log.len();
        let Kind::Macros { macros, .. } = s.macros_kind().unwrap() else {
            panic!()
        };
        assert!(st.borrow().log.len() > before, "read again after the write");
        assert_eq!(
            macros[0].steps.as_ref().map(|s| s.len()),
            Some(2),
            "the new macro shows"
        );
    }

    #[test]
    fn more_actions_encode_byte_exact_and_round_trip() {
        let acts = actions();
        let word = |name: &str| {
            let (_, b) = acts
                .iter()
                .find(|(n, _)| n == name)
                .unwrap_or_else(|| panic!("{name}"));
            b.encode()
        };
        // Consumer bindings: 80 03 <usage BE>.
        assert_eq!(word("Browser back"), [0x80, 0x03, 0x02, 0x24]);
        assert_eq!(word("Browser forward"), [0x80, 0x03, 0x02, 0x25]);
        assert_eq!(word("Lock screen"), [0x80, 0x03, 0x01, 0x9E]);
        assert_eq!(word("Brightness down"), [0x80, 0x03, 0x00, 0x70]);
        // Key bindings: 80 02 <modifier bits> <key>, bits 0-3 = Ctrl, Shift, Alt, Win.
        assert_eq!(word("Alt+Tab"), [0x80, 0x02, 0x04, 0x2B]);
        assert_eq!(word("Show desktop (Win+D)"), [0x80, 0x02, 0x08, 0x07]);
        assert_eq!(
            word("Previous tab (Ctrl+Shift+Tab)"),
            [0x80, 0x02, 0x03, 0x2B]
        );
        assert_eq!(word("Print Screen"), [0x80, 0x02, 0x00, 0x46]);
        // Every action decodes back to itself, names and bindings are unique, and every
        // key or consumer action maps to model usages and back.
        let mut names = std::collections::HashSet::new();
        let mut words = std::collections::HashSet::new();
        for (name, b) in &acts {
            assert_eq!(Binding::decode(&b.encode()), *b, "{name}");
            assert!(names.insert(name.clone()), "duplicate name {name}");
            assert!(words.insert(b.encode()), "duplicate binding for {name}");
            if let Some(u) = binding_usages(*b) {
                assert_eq!(usages_binding(&u), Some(*b), "{name}");
            }
        }
        assert_eq!(acts.last().unwrap().0, "Disabled");
    }

    #[test]
    fn more_actions_save_through_the_normal_rules() {
        let (mut s, st, _tmp) = session("more-actions");
        let acts = actions();
        let back = acts.iter().position(|(n, _)| n == "Browser back").unwrap();
        s.set("buttons", &Value::Action(8, Action::Named(back)))
            .unwrap(); // G9
        let tab = acts.iter().position(|(n, _)| n == "Alt+Tab").unwrap();
        s.set("gshift_buttons", &Value::Action(7, Action::Named(tab)))
            .unwrap(); // G-Shift + G8
        assert!(
            s.set("buttons", &Value::Action(0, Action::Named(back)))
                .is_err(),
            "left click stays"
        );
        s.save().unwrap();
        let saved = Profile(st.borrow().sectors[&1]);
        assert_eq!(saved.binding_word(8, false), [0x80, 0x03, 0x02, 0x24]);
        assert_eq!(saved.binding_word(7, true), [0x80, 0x02, 0x04, 0x2B]);
        // And they show by name afterwards.
        let c = s.controls().unwrap();
        let Kind::KeyMap {
            actions, options, ..
        } = find(&c, "buttons")
        else {
            panic!()
        };
        let back = options.iter().position(|n| n == "Browser back").unwrap();
        assert_eq!(actions[8], Some(Action::Named(back)));
    }

    /// The sector the live "Browser back" step writes, from the given profile 1.
    fn browser_back_test_sector(p1: &[u8; SECTOR_SIZE]) -> [u8; SECTOR_SIZE] {
        let mut p = Profile(*p1);
        p.set_binding(8, Binding::Consumer(0x0224)); // G9: battery check -> Browser back
        p.sealed()
    }

    /// The live macro test's sectors (#24): macro sector 6 holding "a" (key down, then up,
    /// with a 50 ms delay between them when `delay`, the fallback), and profile 1 with the
    /// battery-check button (G9) bound to it.
    fn macro_test_sectors(
        p1: &[u8; SECTOR_SIZE],
        delay: bool,
    ) -> ([u8; SECTOR_SIZE], [u8; SECTOR_SIZE]) {
        let a = |down| MacroOp::Key {
            down,
            modifiers: 0,
            key: 0x04,
        };
        let mut ops = vec![a(true)];
        if delay {
            ops.push(MacroOp::Delay(50));
        }
        ops.push(a(false));
        let mut p = Profile(*p1);
        p.set_binding(
            8,
            Binding::Macro {
                sector: 6,
                address: 0,
            },
        );
        (sealed_macro(&ops), p.sealed())
    }

    /// The second macro sitting's sectors (#24): in sector 7, "a", 2 s, "b", the consumer
    /// part (`volume`: up, 2 s, down; `mute`: mute, 2 s, mute again; `none`), scroll down 3,
    /// move 400 px right; and profile 1 with G9 bound to it. Encoded by the editor's own
    /// `steps_to_ops`, so the sitting checks what the app writes.
    fn mixed_test_sectors(
        p1: &[u8; SECTOR_SIZE],
        consumer: &str,
    ) -> ([u8; SECTOR_SIZE], [u8; SECTOR_SIZE]) {
        let press = |usage: u32| {
            [
                Step::Key { usage, down: true },
                Step::Key { usage, down: false },
            ]
        };
        let mut steps = press(0x0007_0004).to_vec();
        steps.push(Step::Delay(2000));
        steps.extend(press(0x0007_0005));
        let pair = match consumer {
            "volume" => Some((0x000C_00E9, 0x000C_00EA)),
            "mute" => Some((0x000C_00E2, 0x000C_00E2)),
            _ => None,
        };
        if let Some((first, second)) = pair {
            steps.extend(press(first));
            steps.push(Step::Delay(2000));
            steps.extend(press(second));
        }
        steps.push(Step::Scroll { dx: 0, dy: -3 });
        steps.push(Step::Move { dx: 400, dy: 0 });
        let mut p = Profile(*p1);
        p.set_binding(
            8,
            Binding::Macro {
                sector: 7,
                address: 0,
            },
        );
        (sealed_macro(&steps_to_ops(&steps).unwrap()), p.sealed())
    }

    /// The sign check's sectors (#24): in sector 7, scroll up 3, 2 s, move 400 px left, 2 s,
    /// move 300 px up; G9 on profile 1 points at it. Both move fields negative; it passed on
    /// 2026-12-23 (#24).
    fn signs_test_sectors(p1: &[u8; SECTOR_SIZE]) -> ([u8; SECTOR_SIZE], [u8; SECTOR_SIZE]) {
        let steps = [
            Step::Scroll { dx: 0, dy: 3 },
            Step::Delay(2000),
            Step::Move { dx: -400, dy: 0 },
            Step::Delay(2000),
            Step::Move { dx: 0, dy: -300 },
        ];
        let (_, bound) = mixed_test_sectors(p1, "none"); // the same binding, 7:0
        (sealed_macro(&steps_to_ops(&steps).unwrap()), bound)
    }

    /// #24's last two step kinds, one macro each in sector 7, bound like the others: a left
    /// click, and a sideways scroll right, then back left 2 s later. Both passed on 2026-12-30.
    fn last_kinds_test_sectors(
        p1: &[u8; SECTOR_SIZE],
        variant: &str,
    ) -> ([u8; SECTOR_SIZE], [u8; SECTOR_SIZE]) {
        let left = |down| Step::Button { button: 1, down };
        let steps = match variant {
            "left-click" => [left(true), Step::Delay(50), left(false)],
            "side-scroll" => [
                Step::Scroll { dx: 5, dy: 0 },
                Step::Delay(2000),
                Step::Scroll { dx: -5, dy: 0 },
            ],
            _ => panic!("no variant {variant}"),
        };
        assert_eq!(held_button(&steps), None);
        let (_, bound) = mixed_test_sectors(p1, "none"); // the same binding, 7:0
        (sealed_macro(&steps_to_ops(&steps).unwrap()), bound)
    }

    #[test]
    fn the_last_kinds_tests_write_exactly_the_checked_bytes() {
        let original: [u8; SECTOR_SIZE] = P1.try_into().unwrap();
        for (variant, ops, crc) in [
            (
                "left-click",
                &[0x41, 0x00, 0x01, 0x40, 0x00, 0x32, 0x42, 0x00, 0x01, 0xFF][..],
                [0x39, 0xD8],
            ),
            (
                "side-scroll",
                &[0x21, 0x05, 0x40, 0x07, 0xD0, 0x21, 0xFB, 0xFF],
                [0x05, 0xF3],
            ),
        ] {
            let (s7, bound) = last_kinds_test_sectors(&original, variant);
            assert_eq!(s7[..ops.len()], *ops, "{variant}");
            assert!(s7[ops.len()..253].iter().all(|&b| b == 0xFF), "{variant}");
            assert_eq!(s7[253..255], crc, "{variant}");
            assert!(crc_ok(&s7));
            assert_eq!(bound[64..68], [0x00, 0x07, 0x00, 0x00]);
            assert_eq!(bound[253..255], [0x45, 0xA0]);
        }
    }

    #[test]
    fn a_macro_never_leaves_a_mouse_button_held() {
        let b = |button, down| Step::Button { button, down };
        let click = [b(1, true), Step::Delay(50), b(1, false)];
        assert_eq!(held_button(&click), None);
        assert_eq!(held_button(&[b(1, false)]), None, "only a release");
        assert_eq!(
            held_button(&[b(1, true), b(2, true), b(2, false), b(1, false)]),
            None
        );
        assert_eq!(held_button(&[b(1, true)]), Some(1));
        assert_eq!(
            held_button(&[b(1, true), b(2, false)]),
            Some(1),
            "another's"
        );
        assert_eq!(
            held_button(&[b(3, false), b(3, true)]),
            Some(3),
            "released before"
        );
        assert_eq!(
            held_button(&[&click[..], &[b(1, true)]].concat()),
            Some(1),
            "pressed again"
        );
        // refused by name before anything is read or written
        let (mut s, st, _tmp) = session("macro-held");
        let m = Macro {
            name: "Macro 1".into(),
            repeat: None,
            steps: Some(vec![b(2, true)]),
            bound: false,
        };
        let e = s.set_macro(0, &m).unwrap_err().to_string();
        assert!(e.contains("button 2") && e.contains("release"), "{e}");
        assert!(no_writes(&st));
    }

    #[test]
    fn the_sign_check_writes_exactly_the_checked_bytes() {
        let original: [u8; SECTOR_SIZE] = P1.try_into().unwrap();
        let (s7, bound) = signs_test_sectors(&original);
        let ops = [
            0x20, 0x03, 0x40, 0x07, 0xD0, 0x61, 0xFE, 0x70, 0x00, 0x00, 0x40, 0x07, 0xD0, 0x61,
            0x00, 0x00, 0xFE, 0xD4, 0xFF,
        ];
        assert_eq!(s7[..ops.len()], ops);
        assert!(s7[ops.len()..253].iter().all(|&b| b == 0xFF));
        assert_eq!(s7[253..255], [0x2A, 0x40]);
        assert!(crc_ok(&s7));
        assert_eq!(bound[64..68], [0x00, 0x07, 0x00, 0x00]);
        assert_eq!(bound[253..255], [0x45, 0xA0]);
    }

    #[test]
    fn the_mixed_macro_test_writes_exactly_the_checked_bytes() {
        let original: [u8; SECTOR_SIZE] = P1.try_into().unwrap();
        let head = [
            0x43, 0x00, 0x04, 0x44, 0x00, 0x04, 0x40, 0x07, 0xD0, 0x43, 0x00, 0x05, 0x44, 0x00,
            0x05,
        ];
        let tail = [0x20, 0xFD, 0x61, 0x01, 0x90, 0x00, 0x00, 0xFF];
        let volume = [
            0x45, 0x00, 0xE9, 0x46, 0x00, 0xE9, 0x40, 0x07, 0xD0, 0x45, 0x00, 0xEA, 0x46, 0x00,
            0xEA,
        ];
        let mute = [
            0x45, 0x00, 0xE2, 0x46, 0x00, 0xE2, 0x40, 0x07, 0xD0, 0x45, 0x00, 0xE2, 0x46, 0x00,
            0xE2,
        ];
        for (consumer, middle, crc) in [
            ("volume", &volume[..], [0x12, 0xAF]),
            ("mute", &mute[..], [0x0D, 0x98]),
            ("none", &[][..], [0x5A, 0xD9]),
        ] {
            let (s7, bound) = mixed_test_sectors(&original, consumer);
            let ops = [&head[..], middle, &tail[..]].concat();
            assert_eq!(s7[..ops.len()], ops[..], "{consumer}");
            assert!(s7[ops.len()..253].iter().all(|&b| b == 0xFF), "{consumer}");
            assert_eq!(s7[253..255], crc, "{consumer}");
            assert!(crc_ok(&s7));
            let changed: Vec<usize> = (0..SECTOR_SIZE)
                .filter(|&i| bound[i] != original[i])
                .collect();
            assert_eq!(changed, [64, 65, 66, 253, 254]);
            assert_eq!(bound[64..68], [0x00, 0x07, 0x00, 0x00]);
            assert_eq!(bound[253..255], [0x45, 0xA0]);
        }
    }

    /// The editor's path writes the same bytes the live test ran (#202): Macro 1 = key a down
    /// and up in sector 6 (CRC D9 1D), and G9 bound to it, saved (CRC 3B 25).
    #[test]
    fn macro_editing_writes_the_bytes_run_live() {
        let (mut s, st, _tmp) = session("macro-live-bytes");
        let original: [u8; SECTOR_SIZE] = P1.try_into().unwrap();
        let (live_s6, live_p1) = macro_test_sectors(&original, false);
        let key = |down| Step::Key {
            usage: 0x0007_0004,
            down,
        };
        let m = |steps| Macro {
            name: "Macro 1".into(),
            repeat: None,
            steps: Some(steps),
            bound: false,
        };
        s.set("macros", &Value::Macro(0, m(vec![key(true), key(false)])))
            .unwrap();
        assert_eq!(st.borrow().sectors[&6], live_s6);
        let writes = flash_frames(&st);
        s.set("macros", &Value::Macro(0, m(vec![key(true), key(false)])))
            .unwrap();
        assert_eq!(flash_frames(&st), writes, "unchanged: nothing written");
        let macro_1 = actions_names().len();
        s.set("buttons", &Value::Action(8, Action::Named(macro_1)))
            .unwrap();
        s.set("save", &Value::Trigger).unwrap();
        assert_eq!(st.borrow().sectors[&1], live_p1);
        // A macro over one sector is refused before any write.
        let writes = flash_frames(&st);
        let long = vec![key(true); 90]; // 270 bytes
        assert!(s.set("macros", &Value::Macro(1, m(long))).is_err());
        assert_eq!(flash_frames(&st), writes);
        // The left click and the sideways scroll write the sectors that ran live on 2026-12-30.
        let left = |down| Step::Button { button: 1, down };
        let click = vec![left(true), Step::Delay(50), left(false)];
        let sideways = vec![
            Step::Scroll { dx: 5, dy: 0 },
            Step::Delay(2000),
            Step::Scroll { dx: -5, dy: 0 },
        ];
        for (slot, steps, variant) in [(3, click, "left-click"), (4, sideways, "side-scroll")] {
            s.set("macros", &Value::Macro(slot, m(steps))).unwrap();
            assert_eq!(
                st.borrow().sectors[&(6 + slot as u16)],
                last_kinds_test_sectors(&original, variant).0
            );
        }
        // The sign check's steps (scroll up, move left and up) are offered and write its sector.
        let signs = vec![
            Step::Scroll { dx: 0, dy: 3 },
            Step::Delay(2000),
            Step::Move { dx: -400, dy: 0 },
            Step::Delay(2000),
            Step::Move { dx: 0, dy: -300 },
        ];
        s.set("macros", &Value::Macro(2, m(signs))).unwrap();
        assert_eq!(st.borrow().sectors[&8], signs_test_sectors(&original).0);
        // The mixed-macro sitting's steps, as the editor sends them, write its exact sector.
        let press = |usage, down| Step::Key { usage, down };
        let mixed = vec![
            press(0x0007_0004, true),
            press(0x0007_0004, false),
            Step::Delay(2000),
            press(0x0007_0005, true),
            press(0x0007_0005, false),
            press(0x000C_00E9, true),
            press(0x000C_00E9, false),
            Step::Delay(2000),
            press(0x000C_00EA, true),
            press(0x000C_00EA, false),
            Step::Scroll { dx: 0, dy: -3 },
            Step::Move { dx: 400, dy: 0 },
        ];
        s.set("macros", &Value::Macro(1, m(mixed))).unwrap();
        assert_eq!(
            st.borrow().sectors[&7],
            mixed_test_sectors(&original, "volume").0
        );
        s.controls().unwrap(); // the page shows it
        // A bound macro can't be emptied; unbound, emptying writes the sealed empty macro
        // (CRC B9 2A), never raw FF.
        let e = s.set("macros", &Value::Macro(0, m(vec![]))).unwrap_err();
        assert!(e.to_string().contains("another action"), "{e}");
        let battery = actions_names()
            .iter()
            .position(|n| n == "Battery indicator")
            .unwrap();
        s.set("buttons", &Value::Action(8, Action::Named(battery)))
            .unwrap();
        s.set("save", &Value::Trigger).unwrap();
        let saved = Profile(st.borrow().sectors[&1]);
        assert_eq!(
            saved.binding_word(8, false),
            [0x90, 0x0C, 0x00, 0x00],
            "factory form"
        );
        s.set("macros", &Value::Macro(0, m(vec![]))).unwrap();
        assert_eq!(st.borrow().sectors[&6], sealed_macro(&[]));
    }

    /// A macro that encodes to End only (a zero scroll writes no op) empties the slot just as
    /// no steps do, so a bound slot refuses it too; after an unsaved unbind, the refusal says
    /// to save it first (#222 fix check). One that only another profile runs names that profile
    /// and the button (#736).
    #[test]
    fn a_bound_macro_refuses_anything_that_encodes_empty() {
        let (mut s, st, _tmp) = session("bound-empty");
        let key = |down| Step::Key {
            usage: 0x0007_0004,
            down,
        };
        let m = |steps| Macro {
            name: "Macro 1".into(),
            repeat: None,
            steps: Some(steps),
            bound: false,
        };
        s.set_macro(0, &m(vec![key(true), key(false)])).unwrap();
        let macro_1 = actions_names().len();
        s.set("buttons", &Value::Action(8, Action::Named(macro_1)))
            .unwrap();
        s.set("save", &Value::Trigger).unwrap();
        let written = st.borrow().sectors[&6];
        let bound = st.borrow().sectors[&1];
        st.borrow_mut().sectors.insert(2, bound); // profile 2 runs it too
        s.controls().unwrap(); // the page shows it
        for steps in [vec![], vec![Step::Scroll { dx: 0, dy: 0 }]] {
            let e = s.set_macro(0, &m(steps.clone())).unwrap_err().to_string();
            assert!(
                e.contains("G9 runs Macro 1; give that button another action"),
                "{steps:?}: {e}"
            );
        }
        let battery = actions_names()
            .iter()
            .position(|n| n == "Battery indicator")
            .unwrap();
        s.set("buttons", &Value::Action(8, Action::Named(battery)))
            .unwrap();
        let e = s.set_macro(0, &m(vec![])).unwrap_err().to_string();
        assert!(
            e.contains("G9 still runs Macro 1 on the mouse; press Save to mouse first"),
            "{e}"
        );
        s.set("save", &Value::Trigger).unwrap();
        s.controls().unwrap();
        let e = s.set_macro(0, &m(vec![])).unwrap_err().to_string();
        assert!(
            e.contains("profile 2 still runs Macro 1 with G9; give that button"),
            "{e}"
        );
        // the same button of profile 3, but only while G-Shift is held
        let mut held = Profile(P1.try_into().unwrap());
        held.set_gshift_binding(8, Profile(bound).binding(8));
        st.borrow_mut().sectors.insert(2, P1.try_into().unwrap());
        st.borrow_mut().sectors.insert(3, held.sealed());
        s.reload().unwrap();
        s.controls().unwrap();
        let e = s.set_macro(0, &m(vec![])).unwrap_err().to_string();
        assert!(
            e.contains("profile 3 still runs Macro 1 with G-Shift + G9;"),
            "{e}"
        );
        // every button of the shown profile that runs it is named, in both banks
        for (map, i) in [("buttons", 6), ("buttons", 8), ("gshift_buttons", 0)] {
            s.set(map, &Value::Action(i, Action::Named(macro_1)))
                .unwrap();
        }
        let e = s.set_macro(0, &m(vec![])).unwrap_err().to_string();
        assert!(
            e.contains("G7, G9 and G-Shift + Left click run Macro 1; give those buttons"),
            "{e}"
        );
        assert_eq!(st.borrow().sectors[&6], written, "nothing written");
    }

    /// Save rescans: a macro binding staged while its slot held a macro is refused once the
    /// slot is empty or unreadable on the mouse (#222 review).
    #[test]
    fn save_refuses_a_macro_binding_whose_slot_was_emptied() {
        let (mut s, st, _tmp) = session("macro-save-rescan");
        let key = |down| Step::Key {
            usage: 0x0007_0004,
            down,
        };
        let m = Macro {
            name: "Macro 1".into(),
            repeat: None,
            steps: Some(vec![key(true), key(false)]),
            bound: false,
        };
        s.set_macro(0, &m).unwrap();
        let macro_1 = actions_names().len();
        s.set("buttons", &Value::Action(8, Action::Named(macro_1)))
            .unwrap();
        // Another tool erases sector 6 before Save.
        st.borrow_mut().sectors.insert(6, [0xFF; SECTOR_SIZE]);
        let e = s.save().unwrap_err();
        assert!(e.to_string().contains("write the macro first"), "{e}");
        assert_eq!(
            st.borrow().sectors[&1],
            <[u8; SECTOR_SIZE]>::try_from(P1).unwrap(),
            "nothing saved"
        );
    }

    #[test]
    fn the_macro_test_writes_exactly_the_checked_bytes() {
        let original: [u8; SECTOR_SIZE] = P1.try_into().unwrap();
        let changed = |a: &[u8; SECTOR_SIZE], b: &[u8; SECTOR_SIZE]| -> Vec<usize> {
            (0..SECTOR_SIZE).filter(|&i| a[i] != b[i]).collect()
        };
        let erased = [0xFF; SECTOR_SIZE];
        let (s6, bound) = macro_test_sectors(&original, false);
        assert_eq!(s6[..7], [0x43, 0x00, 0x04, 0x44, 0x00, 0x04, 0xFF]);
        assert_eq!(changed(&erased, &s6), [0, 1, 2, 3, 4, 5, 253, 254]);
        assert_eq!(s6[253..255], [0xD9, 0x1D]);
        assert!(crc_ok(&s6));
        assert_eq!(changed(&original, &bound), [64, 65, 66, 253, 254]);
        assert_eq!(bound[64..68], [0x00, 0x06, 0x00, 0x00]);
        assert_eq!(bound[253..255], [0x3B, 0x25]);
        assert!(crc_ok(&bound));
        let (s6d, bound_d) = macro_test_sectors(&original, true);
        assert_eq!(
            s6d[..10],
            [0x43, 0x00, 0x04, 0x40, 0x00, 0x32, 0x44, 0x00, 0x04, 0xFF]
        );
        assert_eq!(
            changed(&erased, &s6d),
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 253, 254]
        );
        assert_eq!(s6d[253..255], [0xA1, 0xBE]);
        assert!(crc_ok(&s6d));
        assert_eq!(bound_d, bound, "the binding is the same either way");
        // What restore leaves in sector 6: an empty macro (End), sealed.
        let empty = sealed_macro(&[]);
        assert_eq!(changed(&erased, &empty), [253, 254]);
        assert_eq!(empty[253..255], [0xB9, 0x2A]);
        // What the driver's macro scan reads back from them.
        assert_eq!(
            Binding::decode(&bound[64..68]),
            Binding::Macro {
                sector: 6,
                address: 0
            }
        );
        let a = |down| MacroOp::Key {
            down,
            modifiers: 0,
            key: 0x04,
        };
        assert_eq!(
            decode_macro(|n| (n == 6).then_some(s6), 6, 0),
            Ok(vec![a(true), a(false)])
        );
        assert_eq!(
            decode_macro(|n| (n == 6).then_some(s6d), 6, 0),
            Ok(vec![a(true), MacroOp::Delay(50), a(false)])
        );
    }

    #[test]
    fn the_browser_back_test_writes_exactly_the_checked_bytes() {
        let original: [u8; SECTOR_SIZE] = P1.try_into().unwrap();
        let new = browser_back_test_sector(&original);
        let diff: Vec<usize> = (0..SECTOR_SIZE)
            .filter(|&i| new[i] != original[i])
            .collect();
        assert_eq!(diff, [64, 65, 66, 67, 253, 254]);
        assert_eq!(new[64..68], [0x80, 0x03, 0x02, 0x24]);
        assert_eq!(new[253..255], [0xFE, 0x08]);
        assert!(crc_ok(&new));
    }

    /// Read-only: the real detection and open path, then every control. Sends getters only.
    /// `cargo test devices::g502::tests::live_controls -- --ignored --nocapture`
    #[test]
    #[ignore = "needs the G502 on its cable"]
    fn live_controls() {
        assert!(
            !wired_nodes(Path::new("/sys")).is_empty(),
            "the G502 on its cable"
        );
        let mut devices = probe().unwrap();
        assert_eq!(devices.len(), 1, "one HID++ node for 046d:c08d");
        for c in devices[0].controls().unwrap() {
            println!(
                "{:<12} {:<26} {:?}",
                c.group.unwrap_or_default(),
                c.id,
                c.kind
            );
        }
    }

    /// Live tests that write run only when `RGBGUI_LIVE_WRITE` names the test, so a plain
    /// `cargo test -- --ignored` reports them skipped. Run one at a time, nothing else on the node:
    /// `RGBGUI_LIVE_WRITE=<full test path> cargo test <full test path> -- --ignored --exact --test-threads=1 --nocapture`
    /// A profile write makes the firmware reload the profile, which puts back its stored
    /// lighting: live lighting an app sent earlier (a scene, a preview) is gone after one (#203).
    fn live_session(test: &str) -> Option<Session<File>> {
        if !crate::devices::live_write_opt_in(test) {
            return None;
        }
        let node = hidraw::find(VID, PID)
            .into_iter()
            .find(|n| {
                n.report_descriptor()
                    .is_ok_and(|d| d.starts_with(&[0x06, 0x00, 0xFF]))
            })
            .expect("G502 HID++ node");
        let file = hidpp::open_hidraw(&node.dev).unwrap();
        hidraw::verify(&file, &node).unwrap();
        Some(Session::open(file, backup_root()).unwrap())
    }

    /// Writes disabled profile 2 (DPI level 5: 6400 -> 6450), reads it back, writes the
    /// original back and checks sectors 0-5, the active profile and the DPI level are as before.
    #[test]
    #[ignore = "writes G502 flash; needs RGBGUI_LIVE_WRITE=<this test>"]
    fn live_write_disabled_profile() {
        let Some(mut s) = live_session("devices::g502::tests::live_write_disabled_profile") else {
            return;
        };
        assert_eq!(
            s.call(F_ONBOARD_PROFILES, 2, &[]).unwrap()[0],
            1,
            "onboard mode"
        );
        assert_eq!(s.active, 1, "profile 1 active");
        let dpi_index = s.call(F_ONBOARD_PROFILES, 0xB, &[]).unwrap()[0];
        let before: Vec<[u8; SECTOR_SIZE]> = (0..=5).map(|x| s.read_sector(x).unwrap()).collect();
        assert_eq!(
            parse_directory(&before[0])[1],
            (2, false),
            "profile 2 disabled"
        );
        assert_eq!(
            &before[2][..],
            P2,
            "profile 2 unchanged since the research dump"
        );
        s.backup().unwrap();

        let original = before[2];
        let mut p = Profile(original);
        p.set_dpi(4, 6450);
        let changed = p.sealed();
        let wrote = s.write_sector(2, &changed);
        let read = s.read_sector(2);
        // Restore before any assert, so a failure never leaves the profile changed.
        let restored = s.write_sector(2, &original);
        let after: Vec<[u8; SECTOR_SIZE]> = (0..=5).map(|x| s.read_sector(x).unwrap()).collect();
        let current = s.call(F_ONBOARD_PROFILES, 4, &[]).unwrap();
        let dpi_after = s.call(F_ONBOARD_PROFILES, 0xB, &[]).unwrap()[0];
        println!(
            "write: {wrote:?}\nread back changed: {:?}\nrestore: {restored:?}",
            read.as_ref().map(|r| r[..] == changed[..])
        );

        wrote.unwrap();
        assert_eq!(read.unwrap()[..], changed[..]);
        restored.unwrap();
        assert!(after == before, "sectors 0-5 differ from before the test");
        assert_eq!((current[0], current[1], dpi_after), (0, 1, dpi_index));
    }

    /// RAM only: sets the current DPI level to another one, reads it back, restores it.
    #[test]
    #[ignore = "changes G502 state; needs RGBGUI_LIVE_WRITE=<this test>"]
    fn live_dpi_level() {
        let Some(mut s) = live_session("devices::g502::tests::live_dpi_level") else {
            return;
        };
        let before = s.call(F_ONBOARD_PROFILES, 0xB, &[]).unwrap()[0];
        let other = if before == 3 { 2 } else { 3 };
        let set = s.call(F_ONBOARD_PROFILES, 0xC, &[other]);
        let read = s.call(F_ONBOARD_PROFILES, 0xB, &[]).map(|r| r[0]);
        let sensor = s
            .call(F_ADJUSTABLE_DPI, 2, &[0])
            .map(|r| u16::from_be_bytes([r[1], r[2]]));
        let restored = s.call(F_ONBOARD_PROFILES, 0xC, &[before]);
        let after = s.call(F_ONBOARD_PROFILES, 0xB, &[]).unwrap()[0];
        let sensor_after = s.call(F_ADJUSTABLE_DPI, 2, &[0]).unwrap();
        println!(
            "level {before} -> {other}: set {set:?}, read {read:?}, sensor {sensor:?}; restore {restored:?} -> {after}, sensor {:?}",
            u16::from_be_bytes([sensor_after[1], sensor_after[2]])
        );
        set.unwrap();
        assert_eq!(read.unwrap(), other);
        assert_eq!(
            sensor.unwrap(),
            s.staged.dpi(other as usize),
            "sensor follows the level"
        );
        restored.unwrap();
        assert_eq!(after, before);
    }

    /// Active profile 1, current DPI level (1600 -> 1650):
    /// 1. raw write_sector without reselect: does the firmware reload by itself? (0x2201 fn2)
    /// 2. the same change through save() (the firmware reloads it; no reselect);
    /// 3. restore through save(); sectors 0-5, profile and level must be as before.
    #[test]
    #[ignore = "writes G502 flash; needs RGBGUI_LIVE_WRITE=<this test>"]
    fn live_save_active_profile() {
        let Some(mut s) = live_session("devices::g502::tests::live_save_active_profile") else {
            return;
        };
        // Never panics: a failed read must not skip the restore below.
        let sensor = |s: &mut Session<File>| {
            s.call(F_ADJUSTABLE_DPI, 2, &[0])
                .map_or(0, |r| u16::from_be_bytes([r[1], r[2]]))
        };
        assert_eq!(s.active, 1, "profile 1 active");
        assert!(!s.dirty());
        let level = s.call(F_ONBOARD_PROFILES, 0xB, &[]).unwrap()[0] as usize;
        let before: Vec<[u8; SECTOR_SIZE]> = (0..=5).map(|x| s.read_sector(x).unwrap()).collect();
        let old_dpi = s.flash.dpi(level);
        let new_dpi = old_dpi + 50;
        assert_eq!(sensor(&mut s), old_dpi, "sensor runs the current level");
        s.backup().unwrap();

        let original = before[1];
        let mut p = Profile(original);
        p.set_dpi(level, new_dpi);
        let changed = p.sealed();
        let raw = s.write_sector(1, &changed);
        let sensor_raw = sensor(&mut s);
        let raw_restore = s.write_sector(1, &original);
        let sensor_raw_restore = sensor(&mut s);

        s.staged.set_dpi(level, new_dpi);
        let saved = s.save();
        let sensor_saved = sensor(&mut s);
        let level_saved = s
            .call(F_ONBOARD_PROFILES, 0xB, &[])
            .map_or(9, |r| r[0] as usize);
        s.staged = Profile(original);
        let restored = s.save();
        let sensor_restored = sensor(&mut s);

        let after: Vec<[u8; SECTOR_SIZE]> = (0..=5).map(|x| s.read_sector(x).unwrap()).collect();
        let current = s.call(F_ONBOARD_PROFILES, 4, &[]).unwrap();
        let level_after = s.call(F_ONBOARD_PROFILES, 0xB, &[]).unwrap()[0] as usize;
        println!("level {level}: {old_dpi} -> {new_dpi}");
        println!(
            "raw write {raw:?}: sensor {sensor_raw} (auto reload: {})",
            sensor_raw == new_dpi
        );
        println!("raw restore {raw_restore:?}: sensor {sensor_raw_restore}");
        println!("save {saved:?}: sensor {sensor_saved}, level {level_saved}");
        println!("restore save {restored:?}: sensor {sensor_restored}, level {level_after}");

        raw.unwrap();
        raw_restore.unwrap();
        saved.unwrap();
        assert_eq!(
            (sensor_saved, level_saved),
            (new_dpi, level),
            "save applies the change"
        );
        restored.unwrap();
        assert!(after == before, "sectors 0-5 differ from before the test");
        assert_eq!(
            (current[0], current[1], level_after, sensor_restored),
            (0, 1, level, old_dpi)
        );
    }

    /// Enables disabled profile 2 through select_profile (writes the directory), switches
    /// to it, switches back, restores the DPI level and writes the original directory back.
    #[test]
    #[ignore = "writes the G502 profile directory; needs RGBGUI_LIVE_WRITE=<this test>"]
    fn live_select_profile() {
        let Some(mut s) = live_session("devices::g502::tests::live_select_profile") else {
            return;
        };
        let sensor = |s: &mut Session<File>| {
            s.call(F_ADJUSTABLE_DPI, 2, &[0])
                .map_or(0, |r| u16::from_be_bytes([r[1], r[2]]))
        };
        assert_eq!(
            s.call(F_ONBOARD_PROFILES, 2, &[]).unwrap()[0],
            1,
            "onboard mode"
        );
        assert_eq!(s.active, 1, "profile 1 active");
        let level = s.call(F_ONBOARD_PROFILES, 0xB, &[]).unwrap()[0];
        let before: Vec<[u8; SECTOR_SIZE]> = (0..=5).map(|x| s.read_sector(x).unwrap()).collect();
        assert_eq!(
            &before[0][..],
            DIR,
            "directory unchanged since the research dump"
        );
        let dpi_before = sensor(&mut s);
        s.backup().unwrap();

        // Keep the window on profile 2 short (the pointer runs at its default level).
        let selected = s.select_profile(2);
        let on_2 = (s.active, sensor(&mut s));
        let back = s.select_profile(1);
        let dir_written = s.read_sector(0).ok();
        let level_restore = s.call(F_ONBOARD_PROFILES, 0xC, &[level]);
        // Restore before any assert.
        let dir_restore = s.write_sector(0, &before[0]);
        let after: Vec<[u8; SECTOR_SIZE]> = (0..=5).map(|x| s.read_sector(x).unwrap()).collect();
        let current = s.call(F_ONBOARD_PROFILES, 4, &[]).unwrap();
        let level_after = s.call(F_ONBOARD_PROFILES, 0xB, &[]).unwrap()[0];
        let dpi_after = sensor(&mut s);
        println!("select 2 {selected:?}: active {} sensor {}", on_2.0, on_2.1);
        println!(
            "directory after select: {:02X?}",
            dir_written.map(|d| d[..8].to_vec())
        );
        println!(
            "select 1 {back:?}; level restore {level_restore:?}; directory restore {dir_restore:?}"
        );
        println!(
            "after: profile {:02X?} level {level_after} sensor {dpi_after}",
            &current[..2]
        );

        selected.unwrap();
        let mut want_dir = before[0];
        want_dir[6] = 1;
        seal(&mut want_dir);
        assert_eq!(dir_written.map(|d| d[..] == want_dir[..]), Some(true));
        assert_eq!(
            on_2,
            (2, s.staged.dpi(s.staged.default_dpi_index() as usize))
        );
        back.unwrap();
        level_restore.unwrap();
        dir_restore.unwrap();
        assert!(after == before, "sectors 0-5 differ from before the test");
        assert_eq!(
            (current[0], current[1], level_after, dpi_after),
            (0, 1, level, dpi_before)
        );
    }

    /// setZoneEffect on one zone (`RGBGUI_G502_ZONE`: 0 = DPI lights, 1 = logo, the
    /// default), RAM only (`p12 = 0`), then restored by re-sending the profile's effects
    /// for both zones (reselecting the active profile does not restore them). Index or ID
    /// for `p1`:
    /// - probe, no eyes needed: `p1 = 0x0A` is out of range as an index (4 effects) but is
    ///   breathing as an ID, so an error means index;
    /// - with `RGBGUI_G502_VISUAL=1`: fixed red for 6 s (`p1 = 1` means fixed either way),
    ///   then `p1 = 3` with breathing parameters for 10 s: breathing green = index,
    ///   colour cycle = ID, still red = ignored in onboard mode. `RGBGUI_G502_RED_ONLY=1`
    ///   skips the countdown and shows only solid red, for 10 s.
    #[test]
    #[ignore = "changes G502 lighting; needs RGBGUI_LIVE_WRITE=<this test>"]
    fn live_zone_effect() {
        let Some(mut s) = live_session("devices::g502::tests::live_zone_effect") else {
            return;
        };
        assert_eq!(
            s.call(F_ONBOARD_PROFILES, 2, &[]).unwrap()[0],
            1,
            "onboard mode"
        );
        assert!(s.read_only.is_none(), "{:?}", s.read_only);
        assert_eq!(s.active, 1, "profile 1 active");
        let level = s.call(F_ONBOARD_PROFILES, 0xB, &[]).unwrap()[0];
        let green = Led::Breathing {
            color: [0, 0xFF, 0],
            period_ms: 2000,
            brightness: 100,
        };
        // RGBGUI_G502_ZONE=0 checks the DPI lights instead of the logo (zone 1).
        let zone: u8 = std::env::var("RGBGUI_G502_ZONE").map_or(1, |z| z.parse().unwrap());
        let what = [
            "the 3 DPI lights on the left side",
            "the G logo on the back",
        ][zone as usize];
        let mut breathing = zone_effect_params(&green.encode(), zone, &[0, 1, 3, 0x0A]).unwrap();
        let wait = |secs| std::thread::sleep(std::time::Duration::from_secs(secs));

        breathing[1] = 0x0A;
        let probe = s.call(F_COLOR_LED_EFFECTS, 3, &breathing);
        println!("probe p1=0x0A: {probe:?} (error = index, Ok = ID)");
        let visual = std::env::var("RGBGUI_G502_VISUAL").as_deref() == Ok("1");
        let mut steps = vec![];
        if visual {
            let red =
                zone_effect_params(&Led::Fixed([0xFF, 0, 0]).encode(), zone, &[0, 1, 3, 0x0A])
                    .unwrap();
            println!("\n==========================================================");
            println!("  G502 LIGHTING CHECK: watch {what} of the mouse");
            println!("  Two steps, one question each: WHAT COLOUR is it?");
            println!("==========================================================");
            // RGBGUI_G502_RED_ONLY=1: no countdown, solid red for 10 s, then the restore.
            let red_only = std::env::var("RGBGUI_G502_RED_ONLY").as_deref() == Ok("1");
            for n in (1..=10).rev().filter(|_| !red_only) {
                println!("  starting in {n} s ...");
                wait(1);
            }
            println!(
                "\n>>> STEP 1 ({} s): is it SOLID RED?",
                if red_only { 10 } else { 6 }
            );
            steps.push(s.call(F_COLOR_LED_EFFECTS, 3, &red));
            wait(if red_only { 10 } else { 6 });
            if !red_only {
                breathing[1] = 3;
                println!(
                    "\n>>> STEP 2 (10 s): what colour now? GREEN (pulsing is fine) / RED / CHANGING COLOURS"
                );
                steps.push(s.call(F_COLOR_LED_EFFECTS, 3, &breathing));
                wait(10);
            }
        }
        // Restore: re-send the profile's own effects (reselecting the active profile does
        // not restore them, as this check showed).
        // Sent directly, so a failure shows instead of being skipped.
        let restore: Vec<io::Result<()>> = (0..ZONES).map(|z| s.send_staged_led(z)).collect();
        let level_restore = s.call(F_ONBOARD_PROFILES, 0xC, &[level]);
        println!("\n>>> DONE: both zones go back to the profile's colour cycle.");
        println!("steps {steps:?}; restore {restore:?}; level {level_restore:?}");
        for r in restore {
            r.unwrap();
        }
        level_restore.unwrap();
        assert_eq!(s.call(F_ONBOARD_PROFILES, 0xB, &[]).unwrap()[0], level);
        for st in steps {
            st.unwrap();
        }
    }

    /// Lighting through flash, in two runs with a replug in between (a replug ends the
    /// session). `RGBGUI_G502_LED_STEP=save`: Save logo = fixed blue to the active profile
    /// 1 through the normal Save path. `RGBGUI_G502_LED_STEP=restore`: write the original
    /// profile 1 bytes (the research dump) back, refusing if anything but the LED slots
    /// and the CRC differs from it.
    #[test]
    #[ignore = "writes G502 flash; needs RGBGUI_LIVE_WRITE=<this test>"]
    fn live_led_flash() {
        let Some(mut s) = live_session("devices::g502::tests::live_led_flash") else {
            return;
        };
        assert_eq!(s.active, 1, "profile 1 active");
        assert!(s.read_only.is_none(), "{:?}", s.read_only);
        let current = s.read_sector(1).unwrap();
        match std::env::var("RGBGUI_G502_LED_STEP").as_deref() {
            Ok("save") => {
                assert_eq!(
                    &current[..],
                    P1,
                    "profile 1 unchanged since the research dump"
                );
                s.set("led1_effect", &Value::Index(1)).unwrap();
                s.set("led1_color", &Value::Color([0, 0, 0xFF])).unwrap();
                s.set("save", &Value::Trigger).unwrap();
                let saved = s.read_sector(1).unwrap();
                println!(
                    "saved logo LED {:02X?}, alt {:02X?}",
                    &saved[219..230],
                    &saved[241..252]
                );
                println!(">>> Replug the cable now: the logo should stay SOLID BLUE.");
            }
            Ok("restore") => {
                let only_leds =
                    (0..SECTOR_SIZE - 2).all(|i| current[i] == P1[i] || (208..252).contains(&i));
                assert!(
                    only_leds,
                    "profile 1 differs outside the LED slots; not restoring"
                );
                let original: [u8; SECTOR_SIZE] = P1.try_into().unwrap();
                s.backup().unwrap();
                s.write_or_restore(1, &original, &current, "restoring profile 1")
                    .unwrap();
                assert_eq!(&s.read_sector(1).unwrap()[..], P1);
                println!(">>> Restored. Replug the cable: both zones should cycle colours again.");
            }
            _ => panic!("set RGBGUI_G502_LED_STEP=save or restore"),
        }
    }

    /// The UI's own calls, by eye: `set("led1_effect" = Fixed)` and `set("led1_color" =
    /// red)` must turn the logo solid red at once (preview, RAM only), and
    /// `set("discard")` must bring the saved colour cycle back. Nothing is written to flash.
    #[test]
    #[ignore = "changes G502 lighting; needs RGBGUI_LIVE_WRITE=<this test>"]
    fn live_preview_and_discard() {
        let Some(mut s) = live_session("devices::g502::tests::live_preview_and_discard") else {
            return;
        };
        assert_eq!(
            s.call(F_ONBOARD_PROFILES, 2, &[]).unwrap()[0],
            1,
            "onboard mode"
        );
        assert!(s.read_only.is_none(), "{:?}", s.read_only);
        let wait = |secs| std::thread::sleep(std::time::Duration::from_secs(secs));
        println!("\n>>> STEP 1 (8 s): the LOGO should turn SOLID RED right now");
        s.set("led1_effect", &Value::Index(1)).unwrap();
        s.set("led1_color", &Value::Color([0xFF, 0, 0])).unwrap();
        assert!(s.dirty());
        wait(8);
        println!(">>> STEP 2: Discard: the LOGO should go back to CYCLING COLOURS right now");
        s.set("discard", &Value::Trigger).unwrap();
        assert!(!s.dirty());
        assert_eq!(&s.read_sector(1).unwrap()[..], P1, "flash untouched");
    }

    /// The G-Shift bank on the mouse, in two runs, by function:
    /// `RGBGUI_G502_GSHIFT_STEP=save`: the battery-check button (G9) becomes "G-Shift", and in
    /// the G-Shift bank DPI up (G8) types "a". The user holds G9, presses G8 in a text field,
    /// and releases G8 before G9. While G9 is held, left and right click do nothing (the rest
    /// of the bank is unused).
    /// With `RGBGUI_G502_GSHIFT_OWN_SLOT=1`, save also makes G-Shift + G9 a left click (the
    /// second try).
    /// `restore`: puts the original profile 1 back from either save. It runs from a terminal
    /// with the keyboard alone, in case G-Shift sticks.
    #[test]
    #[ignore = "writes G502 flash; needs RGBGUI_LIVE_WRITE=<this test>"]
    fn live_gshift() {
        // The opt-in first, so a blanket `--ignored` run skips; then the step, so a missing
        // or wrong one never opens the mouse.
        if !crate::devices::live_write_opt_in("devices::g502::tests::live_gshift") {
            return;
        }
        let step = std::env::var("RGBGUI_G502_GSHIFT_STEP").unwrap_or_default();
        assert!(
            ["save", "restore"].contains(&step.as_str()),
            "set RGBGUI_G502_GSHIFT_STEP=save or restore"
        );
        let Some(mut s) = live_session("devices::g502::tests::live_gshift") else {
            return;
        };
        assert!(s.gshift, "the mouse reports a G-Shift bank");
        assert_eq!(s.active, 1, "profile 1 active");
        assert!(s.read_only.is_none(), "{:?}", s.read_only);
        let current = s.read_sector(1).unwrap();
        let original: [u8; SECTOR_SIZE] = P1.try_into().unwrap();
        if step == "save" {
            assert_eq!(
                current, original,
                "profile 1 unchanged since the research dump"
            );
            let own_slot =
                std::env::var_os("RGBGUI_G502_GSHIFT_OWN_SLOT").is_some_and(|v| v == "1");
            let target = gshift_test_sector(&original, own_slot);
            s.staged = Profile(target);
            s.save().unwrap();
            assert_eq!(s.read_sector(1).unwrap(), target);
            println!(">>> Saved. In a text field: hold G9 (battery check), press G8 (DPI up):");
            println!(
                ">>> it types 'a'. Release G8 before G9. Left/right click pause while G9 is held."
            );
        } else {
            if current == original {
                println!(">>> Profile 1 is already the original; nothing to write.");
                return;
            }
            assert!(
                current == gshift_test_sector(&original, false)
                    || current == gshift_test_sector(&original, true),
                "only the test change; not restoring"
            );
            s.backup().unwrap();
            s.check_writable().unwrap();
            assert_eq!(
                s.read_sector(1).unwrap(),
                current,
                "changed during the backup"
            );
            s.write_or_restore(1, &original, &current, "restoring profile 1")
                .unwrap();
            assert_eq!(s.read_sector(1).unwrap(), original);
            println!(
                ">>> Restored: G9 is the battery check again, and the G-Shift bank is unused."
            );
        }
    }

    /// Consumer bindings on the mouse, in two runs (#80). `RGBGUI_G502_ACTION_STEP=save`:
    /// through the normal Save path, the battery-check button (G9) becomes "Browser back"
    /// (AC Back, 0x0224); the user presses G9 in a browser and it goes back a page.
    /// `restore`: puts the original profile 1 back, from the keyboard alone if need be.
    /// Save needs profile 1 to equal the research dump, so the written bytes are exactly the
    /// ones `the_browser_back_test_writes_exactly_the_checked_bytes` pins (G9 at 64-67 and the
    /// CRC), and restore writes the dump back byte for byte. Run it in its own session, not
    /// while the G-Shift test (also G9) is applied: each refuses the other's state.
    #[test]
    #[ignore = "writes G502 flash; needs RGBGUI_LIVE_WRITE=<this test>"]
    fn live_browser_back() {
        if !crate::devices::live_write_opt_in("devices::g502::tests::live_browser_back") {
            return;
        }
        let step = std::env::var("RGBGUI_G502_ACTION_STEP").unwrap_or_default();
        assert!(
            ["save", "restore"].contains(&step.as_str()),
            "set RGBGUI_G502_ACTION_STEP=save or restore"
        );
        let Some(mut s) = live_session("devices::g502::tests::live_browser_back") else {
            return;
        };
        assert_eq!(s.active, 1, "profile 1 active");
        assert!(s.read_only.is_none(), "{:?}", s.read_only);
        let current = s.read_sector(1).unwrap();
        let original: [u8; SECTOR_SIZE] = P1.try_into().unwrap();
        if step == "save" {
            assert_eq!(
                current, original,
                "profile 1 unchanged since the research dump"
            );
            s.staged = Profile(browser_back_test_sector(&original));
            s.save().unwrap();
            assert_eq!(
                s.read_sector(1).unwrap(),
                browser_back_test_sector(&original)
            );
            println!(">>> Saved. In a browser, press G9 (battery check): it goes back a page.");
        } else {
            if current == original {
                println!(">>> Profile 1 is already the original; nothing to write.");
                return;
            }
            assert_eq!(
                current,
                browser_back_test_sector(&original),
                "only the test change; not restoring"
            );
            s.backup().unwrap();
            s.check_writable().unwrap();
            assert_eq!(
                s.read_sector(1).unwrap(),
                current,
                "changed during the backup"
            );
            s.write_or_restore(1, &original, &current, "restoring profile 1")
                .unwrap();
            assert_eq!(s.read_sector(1).unwrap(), original);
            println!(">>> Restored: G9 is the battery check again.");
        }
    }

    /// The live macro tests' variants (#24): name, macro sector, its image, profile 1 with G9
    /// bound to it. "a" ran in #202's sitting; "a-delay" was its fallback; "mixed-*" is the
    /// second sitting, every other step kind plain to see, with the consumer part picked by
    /// what the user can notice.
    fn macro_test_variants(
        p1: &[u8; SECTOR_SIZE],
    ) -> Vec<(&'static str, u16, [u8; SECTOR_SIZE], [u8; SECTOR_SIZE])> {
        let (a, a_bound) = macro_test_sectors(p1, false);
        let (ad, ad_bound) = macro_test_sectors(p1, true);
        let mut v = vec![("a", 6, a, a_bound), ("a-delay", 6, ad, ad_bound)];
        for consumer in ["volume", "mute", "none"] {
            let (m, bound) = mixed_test_sectors(p1, consumer);
            let name = match consumer {
                "volume" => "mixed-volume",
                "mute" => "mixed-mute",
                _ => "mixed-none",
            };
            v.push((name, 7, m, bound));
        }
        let (m, bound) = signs_test_sectors(p1);
        v.push(("signs-left-up", 7, m, bound));
        for name in ["left-click", "side-scroll"] {
            let (m, bound) = last_kinds_test_sectors(p1, name);
            v.push((name, 7, m, bound));
        }
        v
    }

    /// A macro on the mouse, in two runs (#24). `RGBGUI_G502_MACRO_VARIANT` picks one of
    /// `macro_test_variants` (default "a"). `RGBGUI_G502_MACRO_STEP=save`: the variant's macro
    /// sector (erased, or an empty macro) gets its macro, then the battery-check button (G9)
    /// on profile 1 is bound to it, macro first so the binding never points at an empty
    /// sector. `restore`: profile 1 back to the research dump first, then sectors 6 and 7 back
    /// to a sealed empty macro (End, then FF, CRC B9 2A) where they hold a test macro, each
    /// read back byte for byte; anything else is refused. Not a raw all-FF erase: in #202's
    /// sitting that one landed but reported a failure (memoryWriteEnd refuses a sector
    /// without a CRC). Both use the guarded write primitives directly.
    #[test]
    #[ignore = "writes G502 flash; needs RGBGUI_LIVE_WRITE=<this test>"]
    fn live_macro() {
        if !crate::devices::live_write_opt_in("devices::g502::tests::live_macro") {
            return;
        }
        let step = std::env::var("RGBGUI_G502_MACRO_STEP").unwrap_or_default();
        assert!(
            ["save", "restore"].contains(&step.as_str()),
            "set RGBGUI_G502_MACRO_STEP=save or restore"
        );
        let original: [u8; SECTOR_SIZE] = P1.try_into().unwrap();
        let variants = macro_test_variants(&original);
        let name = std::env::var("RGBGUI_G502_MACRO_VARIANT").unwrap_or_else(|_| "a".into());
        let picked = variants.iter().find(|v| v.0 == name).copied();
        assert!(picked.is_some() || step == "restore", "no variant {name}");
        let Some(mut s) = live_session("devices::g502::tests::live_macro") else {
            return;
        };
        assert_eq!(s.active, 1, "profile 1 active");
        assert!(s.read_only.is_none(), "{:?}", s.read_only);
        let erased = [0xFF; SECTOR_SIZE];
        let empty = sealed_macro(&[]);
        let p1 = s.read_sector(1).unwrap();
        if step == "save" {
            let (_, sector, macro_sector, bound) = picked.unwrap();
            let now = s.read_sector(sector).unwrap();
            assert_eq!(p1, original, "profile 1 unchanged since the research dump");
            assert!(
                now == erased || now == empty,
                "macro sector {sector} erased or empty"
            );
            s.write_macro_sector(sector, &macro_sector, &now).unwrap(); // backs up every sector
            assert_eq!(s.read_sector(sector).unwrap(), macro_sector);
            s.check_writable().unwrap();
            assert_eq!(
                s.read_sector(1).unwrap(),
                original,
                "profile 1 changed during the macro write"
            );
            s.write_or_restore(1, &bound, &original, "binding G9 to the macro")
                .unwrap();
            assert_eq!(s.read_sector(1).unwrap(), bound);
            println!(">>> Saved {name} in sector {sector}. Press G9 once and let go.");
        } else {
            if p1 == original {
                println!(">>> Profile 1 is already the original.");
            } else {
                assert!(
                    variants.iter().any(|v| v.3 == p1),
                    "profile 1 isn't the test's; not restoring"
                );
                s.backup().unwrap();
                s.check_writable().unwrap();
                assert_eq!(s.read_sector(1).unwrap(), p1, "changed during the backup");
                s.write_or_restore(1, &original, &p1, "restoring profile 1")
                    .unwrap();
                assert_eq!(s.read_sector(1).unwrap(), original);
                println!(">>> Profile 1 restored: G9 is the battery check again.");
            }
            for sector in [6, 7] {
                let now = s.read_sector(sector).unwrap();
                if now == erased || now == empty {
                    println!(">>> Sector {sector} holds no macro; nothing to write.");
                    continue;
                }
                assert!(
                    variants.iter().any(|v| v.1 == sector && v.2 == now),
                    "sector {sector} isn't a test macro; not overwriting"
                );
                // The guarded macro-sector writer: backup, checks, and the old bytes back on
                // failure.
                if let Err(e) = s.write_macro_sector(sector, &empty, &now) {
                    panic!(
                        "emptying sector {sector} failed ({e}); nothing references its macro \
                         now: report and stop"
                    );
                }
                assert_eq!(s.read_sector(sector).unwrap(), empty);
                println!(">>> Sector {sector} holds an empty macro now (sealed).");
            }
        }
    }

    /// A fake sysfs for the receiver path (#136): a power supply whose `device` links to a HID
    /// device directory named `hid`, which `bus/hid/devices` lists too.
    fn fake_sys(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rgbgui-g502-sys-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("class/power_supply")).unwrap();
        std::fs::create_dir_all(d.join("bus/hid/devices")).unwrap();
        d
    }

    fn fake_psy(sys: &Path, name: &str, hid: &str, attrs: &[(&str, &str)]) {
        let dev = sys.join("devices/usb1/1-2/1-2:1.2").join(hid);
        std::fs::create_dir_all(&dev).unwrap();
        let p = sys.join("class/power_supply").join(name);
        std::fs::create_dir_all(&p).unwrap();
        std::os::unix::fs::symlink(&dev, p.join("device")).unwrap();
        std::os::unix::fs::symlink(&dev, sys.join("bus/hid/devices").join(hid)).unwrap();
        for (k, v) in attrs {
            std::fs::write(p.join(k), format!("{v}\n")).unwrap();
        }
    }

    const ONLINE_57: &[(&str, &str)] = &[
        ("type", "Battery"),
        ("online", "1"),
        ("capacity", "57"),
        ("voltage_now", "3912000"),
        ("status", "Discharging"),
    ];

    #[test]
    fn the_receiver_battery_comes_from_the_kernels_power_supply() {
        let sys = fake_sys("present");
        fake_psy(&sys, "hidpp_battery_7", "0003:046D:407F.0031", ONLINE_57);
        assert_eq!(receiver_battery(&sys).as_deref(), Some("57 % (3912 mV)"));
        let c = wireless_controls(&sys).unwrap();
        let b = crate::notify::battery(&c).unwrap();
        assert_eq!(
            (b.percent, b.charging),
            (Some(57), false),
            "the watch reads it"
        );
        assert!(c.iter().any(|c| c.id == "connection"));
        let psy = sys.join("class/power_supply/hidpp_battery_7");
        for (status, want) in [
            ("Charging", "57 % (3912 mV), charging"),
            ("Full", "57 % (3912 mV), full"),
            ("Not charging", "57 % (3912 mV), not charging"),
        ] {
            std::fs::write(psy.join("status"), status).unwrap();
            assert_eq!(receiver_battery(&sys).as_deref(), Some(want));
        }
        std::fs::remove_dir_all(&sys).unwrap();
    }

    /// Disconnected ("Unknown", the kernel's disconnect path), missing or unreadable: unknown,
    /// never a stale capacity, and no battery readout at all, so the low-battery watch's hold
    /// isn't restarted on every doze. `online` = 0 alone is a live reading on power.
    #[test]
    fn an_offline_or_missing_receiver_battery_is_unknown() {
        let sys = fake_sys("offline");
        let mut on_power = ONLINE_57.to_vec();
        on_power[1] = ("online", "0");
        on_power[4] = ("status", "Not charging");
        fake_psy(&sys, "hidpp_battery_7", "0003:046D:407F.0031", &on_power);
        assert_eq!(
            receiver_battery(&sys).as_deref(),
            Some("57 % (3912 mV), not charging")
        );
        let psy = sys.join("class/power_supply/hidpp_battery_7");
        std::fs::write(psy.join("status"), "Unknown").unwrap();
        assert_eq!(receiver_battery(&sys), None);
        let c = wireless_controls(&sys).unwrap();
        assert_eq!(crate::notify::battery(&c), None, "no battery readout");
        let connection = c.iter().find(|c| c.id == "connection").unwrap();
        assert!(
            matches!(&connection.kind, Kind::Readout(t) if t.contains("off, asleep or out of range")),
            "{connection:?}"
        );
        // a reading again, but capacity unreadable
        std::fs::write(psy.join("status"), "Discharging").unwrap();
        std::fs::remove_file(psy.join("capacity")).unwrap();
        assert_eq!(receiver_battery(&sys), None);
        std::fs::remove_dir_all(&sys).unwrap();
        // no receiver child at all: the device is gone, not "unknown"
        let sys = fake_sys("none");
        assert_eq!(receiver_battery(&sys), None);
        let e = wireless_controls(&sys).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        std::fs::remove_dir_all(&sys).unwrap();
    }

    /// A fake hidraw node for a cable on `port` (046D:C08D, the HID++ interface), in a fake sysfs.
    fn fake_cable(sys: &Path, port: u8) {
        let dev = sys.join(format!(
            "devices/usb1/1-{port}/1-{port}:1.2/0003:046D:C08D.0028"
        ));
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(
            dev.join("uevent"),
            format!("HID_ID=0003:0000046D:0000C08D\nHID_NAME=Logitech G502\nHID_PHYS=usb-{port}/input2\n"),
        )
        .unwrap();
        std::fs::write(
            dev.join("report_descriptor"),
            [0x06, 0x00, 0xFF, 0x09, 0x01],
        )
        .unwrap();
        let node = sys.join(format!("class/hidraw/hidraw{port}"));
        std::fs::create_dir_all(&node).unwrap();
        std::os::unix::fs::symlink(&dev, node.join("device")).unwrap();
    }

    /// The cable stays authoritative, the user's daily page (#263 review): neither path means
    /// no device; with the cable, receiver or not, the cable is used; only with the receiver
    /// alone does the page show its battery, refuse settings and say why scenes can't show.
    #[test]
    fn the_cable_wins_and_the_receiver_only_fills_in() {
        for (name, cable, receiver) in [
            ("neither", false, false),
            ("cable", true, false),
            ("receiver", false, true),
            ("both", true, true),
        ] {
            let sys = fake_sys(&format!("pick-{name}"));
            if cable {
                fake_cable(&sys, 9);
            }
            if receiver {
                fake_psy(&sys, "hidpp_battery_7", "0003:046D:407F.0031", ONLINE_57);
            }
            let mut found = mice(&sys, wired_nodes(&sys));
            assert_eq!(found.len(), usize::from(cable || receiver), "{name}");
            let Some(mut g) = found.pop() else { continue };
            assert_eq!(g.id(), "g502:046d:c08d", "{name}");
            assert_eq!(g.cable_out(), !cable, "{name}");
            // only the receiver-only tree: a fake cable node names a real /dev/hidrawN
            if receiver && !cable {
                let c = g.controls().unwrap();
                assert_eq!(
                    c.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
                    ["battery", "connection"]
                );
                let e = g.set("dpi1", &Value::Number(800.0)).unwrap_err();
                assert!(e.to_string().contains("cable"), "{e}");
                assert!(matches!(
                    g.scene(&Scene::Off).fit,
                    crate::model::Fit::Unsupported(why) if why.contains("cable")
                ));
            }
            std::fs::remove_dir_all(&sys).unwrap();
        }
    }

    /// With the cable out there is no session, and that isn't an unplugged mouse to the worker (#454).
    #[test]
    fn a_change_without_the_cable_says_so() {
        use crate::worker::{Command, Status, Update, run};
        let sys = fake_sys("no-cable");
        fake_psy(&sys, "hidpp_battery_7", "0003:046D:407F.0031", ONLINE_57);
        let g = mice(&sys, wired_nodes(&sys)).remove(0);
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Command::Set {
            device: g.id(),
            control: "save@1".into(),
            value: Value::Trigger,
            seen: 0,
        })
        .unwrap();
        drop(tx);
        let answers = RefCell::new(Vec::new());
        run(vec![Box::new(g)], rx, |u| {
            if let Update::Device(d) = u
                && d.seq == 1
            {
                answers.borrow_mut().push(d.status);
            }
        });
        let answers = answers.into_inner();
        assert!(
            matches!(&answers[..], [Status::Refused(e)] if e.contains("connect the mouse's cable")),
            "{answers:?}"
        );
        std::fs::remove_dir_all(&sys).unwrap();
    }

    /// One alone is found again on any port, its last one first. Of two, each keeps to its port,
    /// and with its cable out it's gone: the receiver's battery may be the other one's (#424).
    #[test]
    fn a_second_mouse_never_takes_the_first_ones_place() {
        let sys = fake_sys("ports");
        fake_psy(&sys, "hidpp_battery_7", "0003:046D:407F.0031", ONLINE_57);
        let unplug = |port| std::fs::remove_dir_all(sys.join(format!("class/hidraw/hidraw{port}")));
        let on = |g: &G502| g.cable().map(|n| n.phys);
        let (nine, eight) = (
            Some("usb-9/input2".to_string()),
            Some("usb-8/input2".to_string()),
        );
        fake_cable(&sys, 9);
        let alone = mice(&sys, wired_nodes(&sys)).remove(0);
        fake_cable(&sys, 8);
        assert_eq!(on(&alone), nine, "its own port");
        let mut two = mice(&sys, wired_nodes(&sys));
        assert_eq!((on(&two[0]), on(&two[1])), (eight.clone(), nine));
        unplug(9).unwrap();
        assert_eq!((on(&alone), alone.cable_out()), (eight.clone(), false));
        assert_eq!((on(&two[0]), on(&two[1])), (eight, None));
        let e = two[1].controls().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        unplug(8).unwrap();
        assert!(alone.cable_out(), "the receiver has it");
        std::fs::remove_dir_all(&sys).unwrap();
    }

    /// The cable's own power supply (the kernel registers one for 046D:C08D too) is never
    /// taken for the receiver's: only the 407F child counts.
    #[test]
    fn the_cables_power_supply_isnt_the_receivers() {
        let sys = fake_sys("both");
        let mut wired = ONLINE_57.to_vec();
        wired[2] = ("capacity", "99");
        wired[4] = ("status", "Charging");
        fake_psy(&sys, "hidpp_battery_4", "0003:046D:C08D.0028", &wired);
        assert_eq!(receiver_battery(&sys), None, "the cable's only");
        assert!(!receiver_child(&sys));
        fake_psy(&sys, "hidpp_battery_7", "0003:046D:407F.0031", ONLINE_57);
        assert_eq!(receiver_battery(&sys).as_deref(), Some("57 % (3912 mV)"));
        std::fs::remove_dir_all(&sys).unwrap();
    }
}
