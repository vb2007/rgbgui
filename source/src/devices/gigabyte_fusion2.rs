//! Gigabyte RGB Fusion 2 USB (ITE IT5701/IT5702, `048d:5702`) on the Z790 AORUS ELITE DDR4.
//!
//! A pure protocol layer (every packet is a 64-byte feature report with ID `0xCC`) and the
//! [`Device`] driver on top of it, which turns UI changes into packet lists.
//! The protocol is documented in issue #6 ("Research dossier"). Only the commands in
//! [`ALLOWED_COMMANDS`] can be built; save-to-flash, Lamp Array and Gen2 scan are
//! deliberately absent because this firmware reports `support_cmd_flag = 0`.

pub const VENDOR_ID: u16 = 0x048d;
pub const PRODUCT_ID: u16 = 0x5702;
pub const USAGE_PAGE: u16 = 0xff89;
pub const REPORT_ID: u8 = 0xcc;
pub const PACKET_LEN: usize = 64;
/// Manual: D_LED headers drive at most 1000 LEDs; the length register tops out at 1024.
pub const MAX_ARGB_LEDS: usize = 1024;
/// The brightness byte is 0..=255 on this board: 255 is visibly brighter and whiter than 100
/// (visual session, 2026-12-21). Lower values tint white towards orange.
pub const MAX_BRIGHTNESS: u8 = 255;
/// Pulse stays at the vendor's old 0..=100 scale: OpenRGB caps it there for controller quirks
/// and above 100 is unchecked.
pub const MAX_PULSE_BRIGHTNESS: u8 = 100;

pub type Packet = [u8; PACKET_LEN];

const CMD_EFFECT_BASE: u8 = 0x20; // 0x20..=0x27, one per slot
/// The accent's slot.
const CMD_ACCENT: u8 = CMD_EFFECT_BASE + Zone::ChipsetAccent.slot();
const CMD_APPLY: u8 = 0x28;
const CMD_DIRECT_MASK: u8 = 0x32;
const CMD_CALIBRATION: u8 = 0x33;
const CMD_LENGTHS: u8 = 0x34;
const CMD_INFO: u8 = 0x60;

pub const ALLOWED_COMMANDS: &[u8] = &[
    0x20,
    0x21,
    0x22,
    0x23,
    0x24,
    0x25,
    0x26,
    0x27,
    CMD_APPLY,
    CMD_DIRECT_MASK,
    CMD_CALIBRATION,
    CMD_LENGTHS,
    0x58,
    0x59,
    CMD_INFO,
];

/// The only constructor of outgoing packets, so nothing outside the allowlist can be sent.
fn packet(cmd: u8) -> Packet {
    assert!(
        ALLOWED_COMMANDS.contains(&cmd),
        "command {cmd:#04x} is not allowed"
    );
    let mut p = [0; PACKET_LEN];
    p[0] = REPORT_ID;
    p[1] = cmd;
    p
}

fn put_u16(p: &mut Packet, at: usize, v: u16) {
    p[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(p: &mut Packet, at: usize, v: u32) {
    p[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn get_u32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

pub use crate::model::Rgb;

/// Lighting outputs on this board: effect slot `i` uses command `0x20 + i` and zone bit `1 << i`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone {
    LedC1,
    ChipsetAccent,
    LedC2,
    DLed1,
    DLed2,
}

impl Zone {
    pub const ALL: [Zone; 5] = [
        Zone::LedC1,
        Zone::ChipsetAccent,
        Zone::LedC2,
        Zone::DLed1,
        Zone::DLed2,
    ];

    pub const fn slot(self) -> u8 {
        match self {
            Zone::LedC1 => 1,
            Zone::ChipsetAccent => 2,
            Zone::LedC2 => 4,
            Zone::DLed1 => 5,
            Zone::DLed2 => 6,
        }
    }

    pub const fn mask(self) -> u32 {
        1 << self.slot()
    }

    pub const fn name(self) -> &'static str {
        match self {
            Zone::LedC1 => "LED_C1",
            Zone::ChipsetAccent => "Chipset accent",
            Zone::LedC2 => "LED_C2",
            Zone::DLed1 => "D_LED1",
            Zone::DLed2 => "D_LED2",
        }
    }
}

/// Addressable headers, the ones that take per-LED data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Header {
    DLed1,
    DLed2,
}

impl Header {
    const fn data_cmd(self) -> u8 {
        match self {
            Header::DLed1 => 0x58,
            Header::DLed2 => 0x59,
        }
    }
}

/// Order in which a strip expects the three colour bytes of each LED on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorOrder {
    Rgb,
    Rbg,
    Grb,
    Gbr,
    Brg,
    Bgr,
}

impl ColorOrder {
    pub const ALL: [ColorOrder; 6] = [
        Self::Rgb,
        Self::Rbg,
        Self::Grb,
        Self::Gbr,
        Self::Brg,
        Self::Bgr,
    ];

    /// Byte index of (r, g, b) inside a 3-byte LED triple. GRB is verified on the cooler, RGB
    /// and GRB words in `0x33`; what the firmware makes of the GBR and BRG words is unverified
    /// (OpenRGB's own table encodes "GBR" as a word it decodes as "BRG").
    const fn indices(self) -> [u8; 3] {
        match self {
            Self::Rgb => [0, 1, 2],
            Self::Rbg => [0, 2, 1],
            Self::Grb => [1, 0, 2],
            Self::Gbr => [2, 0, 1],
            Self::Brg => [1, 2, 0],
            Self::Bgr => [2, 1, 0],
        }
    }

    fn pack(self, c: Rgb) -> [u8; 3] {
        let [ri, gi, bi] = self.indices();
        let mut t = [0; 3];
        t[ri as usize] = c[0];
        t[gi as usize] = c[1];
        t[bi as usize] = c[2];
        t
    }

    /// Controller calibration word: little-endian bytes `b_idx, g_idx, r_idx, 0`.
    pub fn to_calibration(self) -> u32 {
        let [r, g, b] = self.indices();
        u32::from_le_bytes([b, g, r, 0])
    }

    /// `Ok(None)` is OFF (0); `Err` is a word that isn't a permutation.
    pub fn from_calibration(word: u32) -> Result<Option<Self>, u32> {
        if word == 0 {
            return Ok(None);
        }
        let [b, g, r, hi] = word.to_le_bytes();
        Self::ALL
            .into_iter()
            .find(|o| hi == 0 && o.indices() == [r, g, b])
            .map(Some)
            .ok_or(word)
    }

    /// Colour-order test: LED 0 is sent pure red and LED 1 pure green, packed with
    /// [`ColorOrder::Rgb`] (`encode_frame(h, &[red, green], ColorOrder::Rgb)`);
    /// the user reports what colour each LED shows.
    pub fn from_answers(seen_for_red: Channel, seen_for_green: Channel) -> Option<Self> {
        // Sent as RGB, byte 0 (red) lands on the strip's channel at position 0, byte 1 on position 1.
        let pos0 = seen_for_red;
        let pos1 = seen_for_green;
        if pos0 == pos1 {
            return None;
        }
        let pos2 = [Channel::Red, Channel::Green, Channel::Blue]
            .into_iter()
            .find(|c| *c != pos0 && *c != pos1)?;
        let wire = [pos0, pos1, pos2];
        let idx = |c| wire.iter().position(|w| *w == c).unwrap() as u8;
        let want = [idx(Channel::Red), idx(Channel::Green), idx(Channel::Blue)];
        Self::ALL.into_iter().find(|o| o.indices() == want)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Red,
    Green,
    Blue,
}

/// Raw calibration words as the controller stores them (preserved verbatim, even if malformed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Calibration {
    pub d_led1: u32,
    pub d_led2: u32,
    pub mainboard: u32,
    pub spare0: u32,
    pub spare1: u32,
}

/// ARGB length register class: how far the firmware's own effects run along a strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LengthClass {
    Upto32 = 0,
    Upto64 = 1,
    Upto256 = 2,
    Upto512 = 3,
    Upto1024 = 4,
}

impl LengthClass {
    pub fn for_count(n: usize) -> Self {
        match n {
            0..=32 => Self::Upto32,
            33..=64 => Self::Upto64,
            65..=256 => Self::Upto256,
            257..=512 => Self::Upto512,
            _ => Self::Upto1024,
        }
    }

    pub fn capacity(self) -> usize {
        [32, 64, 256, 512, 1024][self as usize]
    }

    fn from_nibble(n: u8) -> Option<Self> {
        [
            Self::Upto32,
            Self::Upto64,
            Self::Upto256,
            Self::Upto512,
            Self::Upto1024,
        ]
        .get(n as usize)
        .copied()
    }
}

/// Decoded reply to the `0x60` info query: the only state the controller reports back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub product: u8,
    pub device_num: u8,
    pub strip_detect: u8,
    pub firmware: [u8; 4],
    /// Raw nibbles for the six length registers (only D_LED1 = 0 and D_LED2 = 1 exist here).
    pub length_nibbles: [u8; 6],
    pub support_flags: u8,
    pub name: String,
    pub calibration: Calibration,
    pub chip_id: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum InfoError {
    TooShort(usize),
    BadReportId(u8),
    BadProduct(u8),
    UnknownFirmware(String),
}

impl Info {
    pub fn decode(b: &[u8]) -> Result<Self, InfoError> {
        if b.len() < PACKET_LEN {
            return Err(InfoError::TooShort(b.len()));
        }
        if b[0] != REPORT_ID {
            return Err(InfoError::BadReportId(b[0]));
        }
        if b[1] != 0x01 {
            return Err(InfoError::BadProduct(b[1]));
        }
        let raw_name = &b[12..40];
        let end = raw_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(raw_name.len());
        let name = String::from_utf8_lossy(&raw_name[..end]).into_owned();
        if !(name.starts_with("IT5701-GIGABYTE") || name.starts_with("IT5702-GIGABYTE")) {
            return Err(InfoError::UnknownFirmware(name));
        }
        let mut length_nibbles = [0; 6];
        for (i, byte) in b[8..11].iter().enumerate() {
            length_nibbles[2 * i] = byte & 0x0f;
            length_nibbles[2 * i + 1] = byte >> 4;
        }
        Ok(Self {
            product: b[1],
            device_num: b[2],
            strip_detect: b[3],
            firmware: b[4..8].try_into().unwrap(),
            length_nibbles,
            support_flags: b[11],
            name,
            calibration: Calibration {
                spare0: get_u32(b, 40),
                d_led1: get_u32(b, 44),
                d_led2: get_u32(b, 48),
                mainboard: get_u32(b, 52),
                spare1: get_u32(b, 60),
            },
            chip_id: get_u32(b, 56),
        })
    }

    pub fn length_class(&self, h: Header) -> Option<LengthClass> {
        LengthClass::from_nibble(self.length_nibbles[h as usize])
    }

    /// Bit 0 of `support_cmd_flag`: save-to-flash (`0x47`/`0x5E`). Unset on this firmware.
    pub fn supports_persistence(&self) -> bool {
        self.support_flags & 0x01 != 0
    }
}

/// `cc 60`: ask for the info block; read it back with a get-feature of report `0xCC`.
pub fn query_info() -> Packet {
    packet(CMD_INFO)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    Slowest,
    Slower,
    Normal,
    Faster,
    Fastest,
    Ludicrous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffectKind {
    Off,
    Static,
    Pulse,
    Flash,
    DoubleFlash,
    ColorCycle,
    /// Parameters from OpenRGB; seen working on this board. (Type 6 "wave" is left out on
    /// purpose: on D_LED2 it blacked the header until its slot was cleared with type 0.)
    Random,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Effect {
    pub kind: EffectKind,
    pub color: Rgb,
    /// 0..=255 ([`MAX_BRIGHTNESS`]); pulse is clamped to [`MAX_PULSE_BRIGHTNESS`].
    pub brightness: u8,
    pub speed: Speed,
    /// Pulse, flash and double flash: 0 uses `color`, 1..=7 cycle through that many palette
    /// colours. Colour cycle: 1..=7 palette colours (0 means 7). Clamped to 7: the firmware
    /// misbehaves above that (Exo).
    pub colors: u8,
    /// Flash only: flashes per period, 1..=7.
    pub flashes: u8,
    /// Colour cycle only: fade between colours, or cut hard (period1 = 0, pending a visual check).
    pub fade: bool,
}

impl Default for Effect {
    fn default() -> Self {
        Self {
            kind: EffectKind::Static,
            color: [255, 255, 255],
            brightness: MAX_BRIGHTNESS,
            speed: Speed::Normal,
            colors: 0,
            flashes: 1,
            fade: true,
        }
    }
}

/// Periods p0..p3 (ms) and params [30..34) per speed step, from captures of Gigabyte's app
/// (liquidctl and Exo; liquidctl's two `0x0890` entries are a typo for `0x0898` = 2200).
fn timing(kind: EffectKind, speed: Speed) -> ([u16; 4], [u8; 4]) {
    let s = speed as usize;
    match kind {
        EffectKind::Off | EffectKind::Static => ([0; 4], [0; 4]),
        EffectKind::Pulse => {
            let p0 = [1600, 1400, 1200, 1000, 900, 800][s];
            ([p0, p0, [800, 700, 500, 500, 450, 400][s], 0], [0, 1, 0, 0])
        }
        EffectKind::Flash => (
            [100, 100, [2400, 2200, 2000, 1800, 1600, 1400][s], 0],
            [0, 1, 1, 0],
        ),
        EffectKind::DoubleFlash => (
            [100, 100, [2600, 2400, 2200, 2000, 1800, 1600][s], 0],
            [0, 1, 2, 0],
        ),
        EffectKind::ColorCycle => (
            [
                [1400, 1150, 850, 760, 550, 460][s],
                [1200, 1050, 750, 660, 450, 360][s],
                0,
                0,
            ],
            [7, 0, 0, 0],
        ),
        EffectKind::Random => ([100, 0, 0, 0], [1, 5, 0, 0]),
    }
}

fn effect_type(kind: EffectKind) -> u8 {
    match kind {
        // Off is static black at brightness 0, as the vendor apps do; type 0 only clears a slot.
        EffectKind::Off | EffectKind::Static => 1,
        EffectKind::Pulse => 2,
        EffectKind::Flash | EffectKind::DoubleFlash => 3,
        EffectKind::ColorCycle => 4,
        EffectKind::Random => 8,
    }
}

/// `cc 2i`: stage an effect on one zone. Takes effect on [`apply`].
pub fn encode_effect(zone: Zone, e: &Effect) -> Packet {
    let mut p = packet(CMD_EFFECT_BASE + zone.slot());
    put_u32(&mut p, 2, zone.mask());
    p[11] = effect_type(e.kind);
    if e.kind == EffectKind::Off {
        return p;
    }
    let max = if e.kind == EffectKind::Pulse {
        MAX_PULSE_BRIGHTNESS
    } else {
        MAX_BRIGHTNESS
    };
    p[12] = e.brightness.min(max);
    if matches!(
        e.kind,
        EffectKind::Static | EffectKind::Pulse | EffectKind::Flash | EffectKind::DoubleFlash
    ) {
        p[14..17].copy_from_slice(&[e.color[2], e.color[1], e.color[0]]);
    }
    let (mut periods, mut params) = timing(e.kind, e.speed);
    match e.kind {
        EffectKind::Pulse | EffectKind::Flash | EffectKind::DoubleFlash => {
            params[0] = e.colors.min(7)
        }
        EffectKind::ColorCycle => {
            params[0] = if e.colors == 0 { 7 } else { e.colors.min(7) };
            if !e.fade {
                periods[1] = 0;
            }
        }
        _ => {}
    }
    if e.kind == EffectKind::Flash {
        params[2] = e.flashes.clamp(1, 7);
    }
    for (i, v) in periods.into_iter().enumerate() {
        put_u16(&mut p, 22 + 2 * i, v);
    }
    p[30..34].copy_from_slice(&params);
    p
}

/// Gigabyte's start-up sequence: both headers out of per-LED mode, then each of the eight slots
/// emptied (type 0, an empty body) with an apply of its own. An emptied slot is dark, or shows its
/// boot look after a power loss. Nothing less is known to free a stuck D_LED2 (visual session) or
/// accent: after a power loss the accent ignored every effect, also with each slot emptied one by
/// one, until all of this went out right before it (#292).
pub fn lighting_reset() -> Vec<Packet> {
    let mut out = vec![direct_mode(false, false)];
    out.extend((0..8).flat_map(|s| [packet(CMD_EFFECT_BASE + s), apply(1 << s)]));
    out
}

/// `cc 28`: apply the staged effects of every zone in `mask`.
pub fn apply(mask: u32) -> Packet {
    let mut p = packet(CMD_APPLY);
    put_u32(&mut p, 2, mask);
    p
}

/// `cc 32`: which addressable headers take per-LED data instead of their effect slot.
/// Always sent whole (both bits), never as a delta.
pub fn direct_mode(d_led1: bool, d_led2: bool) -> Packet {
    let mut p = packet(CMD_DIRECT_MASK);
    p[2] = u8::from(d_led1) | u8::from(d_led2) << 1;
    p
}

/// Which calibration word a guarded `0x33` changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalWord {
    DLed1,
    DLed2,
}

/// The `0x33` field order came from OpenRGB alone. Confirmed on this board (2026-12-21):
/// changing D_LED2's word moved only `0x60` bytes 48..51, and writing it back restored them.
pub const CALIBRATION_FIELD_ORDER_VERIFIED: bool = true;

/// Builds a whole `0x33` from a `0x60` read taken just before, with exactly one word changed.
/// Every `0x33` carries all five words (0 = OFF), so a malformed word in the read refuses the write.
pub fn encode_calibration_change(
    fresh: &Info,
    word: CalWord,
    order: ColorOrder,
) -> Result<Packet, String> {
    let mut c = fresh.calibration;
    for w in [c.d_led1, c.d_led2, c.mainboard, c.spare0, c.spare1] {
        ColorOrder::from_calibration(w)
            .map_err(|w| format!("controller calibration word {w:#010x} is malformed"))?;
    }
    // The session told the mainboard and spare0 positions apart only because both held the
    // same value: refuse any other state rather than risk swapping them.
    if c.mainboard != c.spare0 {
        return Err("calibration only verified while the mainboard and spare0 words match".into());
    }
    *match word {
        CalWord::DLed1 => &mut c.d_led1,
        CalWord::DLed2 => &mut c.d_led2,
    } = order.to_calibration();
    Ok(encode_calibration(&c))
}

/// `cc 33`: write all colour-order calibration words. Private: only
/// [`encode_calibration_change`] may build one. Words not being changed must be
/// passed through from [`Info::calibration`] so nothing is erased.
fn encode_calibration(c: &Calibration) -> Packet {
    let mut p = packet(CMD_CALIBRATION);
    put_u32(&mut p, 2, c.d_led1);
    put_u32(&mut p, 6, c.d_led2);
    put_u32(&mut p, 10, c.mainboard);
    put_u32(&mut p, 14, c.spare0);
    put_u32(&mut p, 18, c.spare1);
    p
}

/// `cc 34`: set one header's length class. Every other nibble, including the other header's
/// and any malformed one, is kept exactly as `current` read it.
pub fn encode_lengths(h: Header, class: LengthClass, current: &Info) -> Packet {
    let mut n = current.length_nibbles;
    n[h as usize] = class as u8;
    lengths_packet(n)
}

fn lengths_packet(n: [u8; 6]) -> Packet {
    let mut p = packet(CMD_LENGTHS);
    for i in 0..3 {
        p[2 + i] = (n[2 * i + 1] & 0x0f) << 4 | (n[2 * i] & 0x0f);
    }
    p
}

const LEDS_PER_PACKET: usize = 19;

/// `cc 58/59`: one direct-mode frame for a header, ⌈n/19⌉ packets. LEDs past
/// [`MAX_ARGB_LEDS`] are dropped.
pub fn encode_frame(h: Header, leds: &[Rgb], order: ColorOrder) -> Vec<Packet> {
    let leds = &leds[..leds.len().min(MAX_ARGB_LEDS)];
    leds.chunks(LEDS_PER_PACKET)
        .enumerate()
        .map(|(i, chunk)| {
            let mut p = packet(h.data_cmd());
            put_u16(&mut p, 2, (i * LEDS_PER_PACKET * 3) as u16);
            p[4] = (chunk.len() * 3) as u8;
            for (j, c) in chunk.iter().enumerate() {
                p[5 + 3 * j..8 + 3 * j].copy_from_slice(&order.pack(*c));
            }
            p
        })
        .collect()
}

/// Calibration ruler: LEDs `0..n` dim white, every 10th blue, the last one red, the rest off.
/// `len` is how many LEDs to send (so LEDs past `n` are explicitly turned off).
pub fn ruler_frame(n: usize, len: usize) -> Vec<Rgb> {
    (0..len.max(n))
        .map(|i| match i {
            _ if i >= n => [0, 0, 0],
            _ if i + 1 == n => [255, 0, 0],
            _ if (i + 1) % 10 == 0 => [0, 0, 255],
            _ => [24, 24, 24],
        })
        .collect()
}

// ---------------------------------------------------------------------------------------
// Device driver
// ---------------------------------------------------------------------------------------

use crate::config::{self, Settings};
use crate::instance;
use crate::model::{
    self, Control, Device, DeviceKind, Kind, Reconnect, Scene, ScenePlan, Value, refusal,
};
use crate::resume;
use crate::transport::hidraw::{self, Hidraw, HidrawNode};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{fs, io};

/// Boards whose slot map (§3 of the #6 dossier) has been checked by eye.
/// shortcut: other RGB Fusion 2 boards put their zones on other slots (OpenRGB keeps a table);
/// add a board here once its map is checked rather than guessing names.
const VERIFIED_BOARDS: &[&str] = &["Z790 AORUS ELITE DDR4"];

fn board_is_verified() -> bool {
    std::fs::read_to_string("/sys/class/dmi/id/board_name")
        .is_ok_and(|n| VERIFIED_BOARDS.contains(&n.trim()))
}

/// Finds the controller in sysfs by VID:PID and its report descriptor, on a verified board
/// only; opens nothing. The firmware name is checked when the node is first opened.
pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    if !board_is_verified() {
        return Ok(Vec::new());
    }
    Ok(hidraw::find(VENDOR_ID, PRODUCT_ID)
        .into_iter()
        .filter(|n| {
            n.report_descriptor()
                .is_ok_and(|d| is_fusion2_descriptor(&d))
        })
        .map(|n| Box::new(Fusion2::real(n)) as Box<dyn Device>)
        .collect())
}

/// Vendor usage page `0xFF89` and report ID `0xCC`, as in the descriptor read from the board.
fn is_fusion2_descriptor(d: &[u8]) -> bool {
    d.windows(3).any(|w| w == [0x06, 0x89, 0xff]) && d.windows(2).any(|w| w == [0x85, REPORT_ID])
}

const ZONE_KEYS: [&str; 5] = ["led_c1", "accent", "led_c2", "d_led1", "d_led2"];
const SPEEDS: [(Speed, &str); 6] = [
    (Speed::Slowest, "Slowest"),
    (Speed::Slower, "Slower"),
    (Speed::Normal, "Normal"),
    (Speed::Faster, "Faster"),
    (Speed::Fastest, "Fastest"),
    (Speed::Ludicrous, "Ludicrous"),
];
const SEEN: [Option<Channel>; 4] = [
    None,
    Some(Channel::Red),
    Some(Channel::Green),
    Some(Channel::Blue),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Whatever the board shows now: effects can't be read back, so nothing is assumed.
    Unchanged,
    Effect(EffectKind),
    /// Per-LED colours from the strip editor (addressable headers only).
    Direct,
}

impl Mode {
    fn label(self) -> &'static str {
        match self {
            Mode::Unchanged => "Unchanged",
            Mode::Direct => "Per LED",
            Mode::Effect(k) => match k {
                EffectKind::Off => "Off",
                EffectKind::Static => "Static",
                EffectKind::Pulse => "Pulse",
                EffectKind::Flash => "Flash",
                EffectKind::DoubleFlash => "Double flash",
                EffectKind::ColorCycle => "Colour cycle",
                EffectKind::Random => "Random",
            },
        }
    }
}

fn other(h: Header) -> Header {
    match h {
        Header::DLed1 => Header::DLed2,
        Header::DLed2 => Header::DLed1,
    }
}

fn header_zone(h: Header) -> Zone {
    match h {
        Header::DLed1 => Zone::DLed1,
        Header::DLed2 => Zone::DLed2,
    }
}

fn header_zone_index(h: Header) -> usize {
    zone_index(header_zone(h))
}

fn zone_index(zone: Zone) -> usize {
    Zone::ALL.iter().position(|z| *z == zone).unwrap()
}

fn header_of(zone: Zone) -> Option<Header> {
    match zone {
        Zone::DLed1 => Some(Header::DLed1),
        Zone::DLed2 => Some(Header::DLed2),
        _ => None,
    }
}

/// The modes a user can pick. `Unchanged` isn't one: it's the unknown starting state (index `None`).
fn modes(zone: Zone) -> Vec<Mode> {
    use EffectKind::*;
    let mut m = Vec::new();
    m.extend([Off, Static, Pulse, Flash, DoubleFlash, ColorCycle, Random].map(Mode::Effect));
    if header_of(zone).is_some() {
        m.push(Mode::Direct);
    }
    m
}

/// Per-zone white balance: the gain on each channel, out of 255, for every colour this driver
/// sends to the zone (effect colours and per-LED frames; black stays black). The board's own
/// LEDs have weak blue, so full white looks orange there (#6, #205); the presets lower red more
/// than green, in steps big enough to tell apart. Colours the board picks itself (colour cycle,
/// random, palette effects) can't be corrected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WhiteBalance {
    #[default]
    None,
    Light,
    Medium,
    Strong,
}

impl WhiteBalance {
    pub const ALL: [Self; 4] = [Self::None, Self::Light, Self::Medium, Self::Strong];

    /// Red, green and blue gains out of 255.
    pub fn gains(self) -> [u8; 3] {
        match self {
            Self::None => [255, 255, 255],
            Self::Light => [210, 225, 255],
            Self::Medium => [160, 190, 255],
            Self::Strong => [110, 150, 255],
        }
    }

    pub fn scale(self, c: Rgb) -> Rgb {
        let g = self.gains();
        std::array::from_fn(|i| ((u16::from(c[i]) * u16::from(g[i]) + 127) / 255) as u8)
    }

    fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Light => "Light",
            Self::Medium => "Medium",
            Self::Strong => "Strong",
        }
    }
}

#[derive(Clone)]
struct ZoneState {
    /// Applied to every colour sent to this zone.
    wb: WhiteBalance,
    mode: Mode,
    /// Effect parameters; `kind` comes from `mode`.
    e: Effect,
    /// The effect packet last written to this slot, to skip identical rewrites.
    sent: Option<Packet>,
}

#[derive(Clone, Default)]
struct HeaderState {
    /// Strip colours; the length is the user-calibrated LED count (0 = not set up).
    leds: Vec<Option<Rgb>>,
    /// The colours past a lowered LED count, for when it goes up again (#724).
    tail: Vec<Option<Rgb>>,
    order: Option<ColorOrder>,
    ruler: bool,
    order_test: bool,
    seen: [Option<Channel>; 2],
    /// How many LEDs may be lit, by the last frame or an earlier run, so a shorter frame blanks
    /// the rest.
    lit: usize,
    /// What the last frame lit (trailing dark LEDs trimmed), its byte order and the
    /// calibrated count it darkened up to.
    last_frame: Option<(ColorOrder, Vec<Rgb>, usize)>,
}

/// Feature-report I/O: the hidraw node, or a stand-in in tests.
trait FeatureIo: Send {
    /// The device was unplugged since the open.
    fn gone(&self) -> bool {
        false
    }
    fn send_feature(&self, report: &[u8]) -> io::Result<()>;
    fn get_feature(&self, buf: &mut [u8]) -> io::Result<usize>;
}

impl FeatureIo for Hidraw {
    fn gone(&self) -> bool {
        Hidraw::gone(self)
    }
    fn send_feature(&self, report: &[u8]) -> io::Result<()> {
        Hidraw::send_feature(self, report)
    }
    fn get_feature(&self, buf: &mut [u8]) -> io::Result<usize> {
        Hidraw::get_feature(self, buf)
    }
}

pub struct Fusion2 {
    /// `None` only in unit tests, which never open a device.
    node: Option<HidrawNode>,
    dev: Option<Box<dyn FeatureIo>>,
    /// Saved calibration is applied on the first open only: re-opening after a failed send
    /// must not reset the user's painted per-LED colours.
    calibration_loaded: bool,
    /// Not reported to `take_reconnected` yet: the board may have booted into its own lighting.
    fresh: bool,
    info: Option<Info>,
    zones: [ZoneState; 5],
    headers: [HeaderState; 2],
    /// The `0x32` bits as last sent; `None` until then, since the register can't be read back.
    direct: [Option<bool>; 2],
    /// `asleep` right before the [`lighting_reset`] that last freed the accent (`note_reset`), so
    /// a sleep ends it; `None` before it and after a failure.
    freed: Option<Duration>,
    /// Keeps that for the app's next start, until the PC restarts or the user's last login ends.
    /// `None`: only this session knows.
    freed_file: Option<PathBuf>,
    /// A reset for the accent began and didn't end well, so any zone may be dark: reported once
    /// to `take_reconnected`, for a restore.
    emptied: bool,
    /// A `0x32` was sent, or tried, in this session: an unknown bit may then be one of ours.
    direct_touched: bool,
    /// User calibration as last saved to the config store (#22).
    saved: Settings,
    last_effect: Option<Instant>,
    /// Flash wear on effect writes is unknown: at most one per this interval.
    effect_interval: Duration,
    /// The firmware needs time to switch after `0x32`.
    switch_wait: Duration,
    /// Save LED counts and orders to the calibration store after a change. Only the model
    /// test turns this (and the waits above) off; the live harness keeps the real values.
    save_calibration: bool,
    /// How waits happen; a test swaps in a recorder to prove the waits above are kept.
    sleep: fn(Duration),
    /// How long the PC has slept since its boot; a test sets its own.
    asleep: fn() -> Duration,
}

const EFFECT_INTERVAL: Duration = Duration::from_millis(100);
const DIRECT_SWITCH_WAIT: Duration = Duration::from_millis(50);

/// Asks twice and takes nothing from two different answers: the calibration words and lengths read
/// here go back to the controller, which keeps the words (#1062). The same wrong answer twice
/// isn't noticed.
fn read_info(dev: &dyn FeatureIo) -> io::Result<Info> {
    let (first, second) = (ask_info(dev)?, ask_info(dev)?);
    // not used here, and nobody knows when it changes
    let strip_detect = second.strip_detect;
    if (Info {
        strip_detect,
        ..first
    }) != second
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the controller gave two different answers",
        ));
    }
    Ok(second)
}

fn ask_info(dev: &dyn FeatureIo) -> io::Result<Info> {
    dev.send_feature(&query_info())?;
    let mut buf = [0; PACKET_LEN];
    buf[0] = REPORT_ID;
    let n = dev.get_feature(&mut buf)?;
    decode_reply(&buf[..n])
}

/// Decodes only the bytes the device actually returned: a short reply must fail, not decode
/// as zero calibration words (which read as OFF and would let a `0x33` erase them).
fn decode_reply(reply: &[u8]) -> io::Result<Info> {
    Info::decode(reply).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected controller: {e:?}"),
        )
    })
}

impl Fusion2 {
    /// For the real board: the accent's reset is remembered from one start of the app to the next.
    fn real(node: HidrawNode) -> Self {
        let dir = instance::runtime_dir().ok();
        Self {
            freed_file: dir.map(|d| d.join("rgbgui/accent-freed")),
            ..Self::new(Some(node))
        }
    }

    fn new(node: Option<HidrawNode>) -> Self {
        Self {
            node,
            dev: None,
            calibration_loaded: false,
            fresh: true,
            info: None,
            zones: std::array::from_fn(|_| ZoneState {
                wb: WhiteBalance::None,
                mode: Mode::Unchanged,
                e: Effect::default(),
                sent: None,
            }),
            headers: Default::default(),
            direct: [None; 2],
            freed: None,
            freed_file: None,
            emptied: false,
            direct_touched: false,
            saved: Settings::new(),
            last_effect: None,
            effect_interval: EFFECT_INTERVAL,
            switch_wait: DIRECT_SWITCH_WAIT,
            save_calibration: true,
            sleep: std::thread::sleep,
            asleep: resume::asleep,
        }
    }

    /// Opens the node and reads the info block once. Only `cc 60` and a get-feature are sent.
    fn open(&mut self) -> io::Result<&dyn FeatureIo> {
        if self.dev.as_ref().is_some_and(|d| d.gone()) {
            // a refresh sends nothing, so no send would tell; what comes back starts afresh
            self.lose();
        }
        if self.dev.is_none() {
            let node = self
                .node
                .as_ref()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no device node"))?;
            let dev = Hidraw::open(node)?;
            let id = self.id();
            self.attach(Box::new(dev), || config::load(&id))?;
        }
        Ok(self.dev.as_deref().unwrap())
    }

    /// Reads `0x60` from a freshly opened node and keeps it.
    /// `saved` loads the calibration store; it runs on the first open only.
    fn attach(
        &mut self,
        dev: Box<dyn FeatureIo>,
        saved: impl FnOnce() -> Settings,
    ) -> io::Result<()> {
        let info = read_info(&*dev).inspect_err(|e| {
            // it dropped off just now: the accent's note must not outlive its power (#1109)
            if e.raw_os_error() == Some(libc::ENODEV) {
                self.lose();
            }
        })?;
        let first = !self.calibration_loaded;
        if first {
            self.load_calibration(saved());
        }
        // An earlier run may have lit that much: the first frame has to darken it, also when its
        // own length is shorter (#1138).
        for h in [Header::DLed1, Header::DLed2] {
            let old = info.length_class(h).map_or(0, LengthClass::capacity);
            let hs = &mut self.headers[h as usize];
            hs.lit = hs.lit.max(old).min(MAX_ARGB_LEDS);
        }
        self.set_info(info);
        if first {
            // The orders the controller told aren't the user's change. Not on a reopen: a
            // change that couldn't be saved stays due.
            self.saved = self.settings();
        }
        self.dev = Some(dev);
        Ok(())
    }

    /// Calibration first: a stored colour order wins over the controller's hint.
    fn load_calibration(&mut self, saved: Settings) {
        self.apply_settings(&saved);
        self.saved = saved;
        self.calibration_loaded = true;
    }

    /// Explicit action only: stores a header's colour order in the controller, where the
    /// firmware's own effects read it. Re-reads `0x60` before and after and checks that
    /// exactly one word changed.
    fn write_order(&mut self, h: Header) -> io::Result<()> {
        if !CALIBRATION_FIELD_ORDER_VERIFIED {
            return Err(refusal(
                io::ErrorKind::Other,
                "not verified on this board yet",
            ));
        }
        self.write_order_unchecked(h)
    }

    fn write_order_unchecked(&mut self, h: Header) -> io::Result<()> {
        let order = self.headers[h as usize]
            .order
            .ok_or_else(|| refusal(io::ErrorKind::Other, "no colour order chosen"))?;
        let word = if h == Header::DLed1 {
            CalWord::DLed1
        } else {
            CalWord::DLed2
        };
        let dev = self.open()?;
        let before = read_info(dev)?;
        let packet = encode_calibration_change(&before, word, order)
            .map_err(|why| refusal(io::ErrorKind::Other, why))?;
        let mut want = before.calibration;
        *if h == Header::DLed1 {
            &mut want.d_led1
        } else {
            &mut want.d_led2
        } = order.to_calibration();
        if want != before.calibration {
            dev.send_feature(&packet)?;
        }
        let after = read_info(dev)?;
        let ok = after.calibration == want;
        self.info = Some(after);
        if !ok {
            return Err(io::Error::other(
                "calibration read back differs from what was written",
            ));
        }
        Ok(())
    }

    fn set_info(&mut self, info: Info) {
        let c = info.calibration;
        for (h, word) in self.headers.iter_mut().zip([c.d_led1, c.d_led2]) {
            h.order = h
                .order
                .or(ColorOrder::from_calibration(word).ok().flatten());
        }
        self.info = Some(info);
    }

    /// What a header's `0x32` bit should be, from its own state.
    fn wants_direct(&self, h: Header) -> bool {
        let hs = &self.headers[h as usize];
        hs.ruler || hs.order_test || self.zones[header_zone_index(h)].mode == Mode::Direct
    }

    /// Drops everything cached about what the controller is showing, so the next change
    /// writes it again: after Reset lighting and after any failed send.
    fn forget_hardware_state(&mut self) {
        self.direct = [None; 2];
        for z in &mut self.zones {
            z.sent = None;
        }
        for h in &mut self.headers {
            h.last_frame = None;
        }
    }

    /// The controller is gone or a send failed: it may have lost power, so nothing is assumed.
    fn lose(&mut self) {
        self.forget_hardware_state();
        self.freed = None;
        if let Some(file) = &self.freed_file {
            let _ = fs::remove_file(file);
        }
        self.dev = None;
    }

    /// Whether the accent takes effects: this session or an earlier one freed it since the PC last
    /// started or slept (#292).
    fn accent_freed(&self) -> bool {
        let saved = || {
            let text = fs::read_to_string(self.freed_file.as_ref()?).ok()?;
            let (boot, ms) = text.split_once(' ')?;
            let ms = (boot == boot_id()).then(|| ms.parse().ok())??;
            Some(Duration::from_millis(ms))
        };
        let now = (self.asleep)();
        let fits = |then| !resume::woke(then, now);
        self.freed.is_some_and(fits) || saved().is_some_and(fits)
    }

    /// Call after `sent` reached the board, with `asleep` from before its first packet: a sleep
    /// between two of them may have undone it. Only a [`lighting_reset`] with the accent's effect
    /// right after it counts, as nothing else was seen to free it.
    fn note_reset(&mut self, sent: &[Packet], asleep: Duration) {
        let rest = sent.strip_prefix(&lighting_reset()[..]);
        if rest.is_some_and(|r| r.first().is_some_and(|p| p[1] == CMD_ACCENT)) {
            (self.freed, self.emptied) = (Some(asleep), false);
            if let Some(file) = &self.freed_file {
                // not written: the next start sends the reset once more
                let _ = fs::create_dir_all(file.parent().unwrap());
                let _ = fs::write(file, format!("{} {}", boot_id(), asleep.as_millis()));
            }
        }
    }

    /// After a failed send: the page shows `before` again, the last state the board got. Painted
    /// colours stay, so they can be sent again. Nothing is assumed on the controller, and the
    /// next call re-reads 0x60 (length classes).
    fn roll_back(&mut self, (zones, headers): ([ZoneState; 5], [HeaderState; 2])) {
        self.zones = zones;
        for (h, old) in self.headers.iter_mut().zip(headers) {
            // a part of a longer frame may be lit: the next one has to darken it
            let lit = h.lit.max(old.lit);
            let painted = std::mem::replace(h, HeaderState { lit, ..old }).leds;
            if painted.len() == h.leds.len() {
                h.leds = painted;
            }
        }
        // shortcut: after a failed send the reset may have left other zones dark that still show
        // their look here; with the restore switch off, until the accent's next change
        self.lose();
    }

    /// Stores the calibration if it changed since the last save (set and apply_scene alike).
    fn save_calibration_if_changed(&mut self) -> io::Result<()> {
        let now = self.settings();
        if self.save_calibration && now != self.saved {
            config::save(&self.id(), &now)?;
            self.saved = now;
        }
        Ok(())
    }

    /// LED count and colour order per header, and white balance per zone: the calibration this
    /// controller can't keep.
    fn settings(&self) -> Settings {
        let mut s = Settings::new();
        for (key, z) in ZONE_KEYS.iter().zip(&self.zones) {
            if z.wb != WhiteBalance::None {
                s.insert(format!("{key}.white_balance.value"), z.wb.label().into());
            }
        }
        for (key, h) in ["d_led1", "d_led2"].into_iter().zip(&self.headers) {
            if !h.leds.is_empty() {
                s.insert(format!("{key}.leds.count"), h.leds.len().to_string());
            }
            if let Some(o) = h.order {
                s.insert(
                    format!("{key}.order.value"),
                    format!("{o:?}").to_uppercase(),
                );
            }
        }
        s
    }

    /// Ignores missing or malformed entries: calibration is a convenience, never an error.
    fn apply_settings(&mut self, s: &Settings) {
        for (key, z) in ZONE_KEYS.iter().zip(&mut self.zones) {
            if let Some(v) = s.get(&format!("{key}.white_balance.value")) {
                z.wb = WhiteBalance::ALL
                    .into_iter()
                    .find(|w| w.label().eq_ignore_ascii_case(v))
                    .unwrap_or(z.wb);
            }
        }
        for (key, h) in ["d_led1", "d_led2"].into_iter().zip(&mut self.headers) {
            if let Some(n) = s
                .get(&format!("{key}.leds.count"))
                .and_then(|v| v.parse().ok())
            {
                h.leds = vec![None; usize::min(n, MAX_ARGB_LEDS)];
            }
            if let Some(v) = s.get(&format!("{key}.order.value")) {
                h.order = ColorOrder::ALL
                    .into_iter()
                    .find(|o| format!("{o:?}").eq_ignore_ascii_case(v))
                    .or(h.order);
            }
        }
    }

    fn build_controls(&self) -> Vec<Control> {
        let mut out = Vec::new();
        if let Some(info) = &self.info {
            out.push(
                Control::new("firmware", "Firmware", Kind::Readout(info.name.clone()))
                    .group("Controller"),
            );
            let save = if info.supports_persistence() {
                "Supported, not used yet"
            } else {
                "Not supported by this firmware"
            };
            out.push(
                Control::new("saving", "Saving to the board", Kind::Readout(save.into()))
                    .group("Controller"),
            );
            out.push(
                Control::new("reset", "Reset lighting", Kind::Action)
                    .group("Controller")
                    .help("Turns every zone's effect off, Per LED too."),
            );
        }
        for (zi, zone) in Zone::ALL.into_iter().enumerate() {
            let (key, group, z) = (ZONE_KEYS[zi], zone.name(), &self.zones[zi]);
            let id = |f: &str| format!("{key}.{f}");
            let options = modes(zone);
            let index = options.iter().position(|m| *m == z.mode);
            let labels = options.iter().map(|m| m.label().to_string()).collect();
            out.push(
                Control::new(
                    &id("mode"),
                    "Effect",
                    Kind::Choice {
                        options: labels,
                        index,
                    },
                )
                .group(group),
            );
            let options = WhiteBalance::ALL.map(|w| w.label().to_string()).to_vec();
            let index = WhiteBalance::ALL.iter().position(|w| *w == z.wb);
            out.push(
                Control::new(
                    &id("white_balance"),
                    "White balance",
                    Kind::Choice { options, index },
                )
                .group(group),
            );
            if let Mode::Effect(k) = z.mode {
                use EffectKind::*;
                if matches!(k, Static | Pulse | Flash | DoubleFlash) {
                    out.push(
                        Control::new(&id("color"), "Colour", Kind::Color(Some(z.e.color)))
                            .group(group),
                    );
                }
                if k != Off {
                    let max = if k == Pulse {
                        MAX_PULSE_BRIGHTNESS
                    } else {
                        MAX_BRIGHTNESS
                    };
                    let kind = Kind::Slider {
                        value: z.e.brightness.min(max) as f32,
                        min: 0.0,
                        max: max as f32,
                        step: 1.0,
                        unit: String::new(),
                    };
                    out.push(Control::new(&id("brightness"), "Brightness", kind).group(group));
                }
                if matches!(k, Pulse | Flash | DoubleFlash | ColorCycle) {
                    let options = SPEEDS.iter().map(|s| s.1.to_string()).collect();
                    let index = SPEEDS.iter().position(|s| s.0 == z.e.speed);
                    out.push(
                        Control::new(&id("speed"), "Speed", Kind::Choice { options, index })
                            .group(group),
                    );
                }
                let slider = |value: u8, min: f32| Kind::Slider {
                    value: value as f32,
                    min,
                    max: 7.0,
                    step: 1.0,
                    unit: String::new(),
                };
                if matches!(k, Pulse | Flash | DoubleFlash) {
                    let c = Control::new(&id("colors"), "Palette colours", slider(z.e.colors, 0.0));
                    out.push(c.group(group).help("At 0, only the colour above is used."));
                }
                if k == ColorCycle {
                    let n = if z.e.colors == 0 { 7 } else { z.e.colors };
                    out.push(
                        Control::new(&id("colors"), "Palette colours", slider(n, 1.0)).group(group),
                    );
                    out.push(
                        Control::new(
                            &id("fade"),
                            "Fade between colours",
                            Kind::Toggle(Some(z.e.fade)),
                        )
                        .group(group),
                    );
                }
                if k == Flash {
                    out.push(
                        Control::new(&id("flashes"), "Flashes", slider(z.e.flashes, 1.0))
                            .group(group),
                    );
                }
            }
            let Some(h) = header_of(zone) else { continue };
            let hs = &self.headers[h as usize];
            let strip = Kind::Strip {
                led_count: hs.leds.len(),
                max_leds: MAX_ARGB_LEDS,
                colors: hs.leds.clone(),
            };
            out.push(Control::new(&id("leds"), "LEDs", strip).group(group).help(
                "These colours show only with the effect Per LED. Set the LED count first: \
                         at 0, nothing lights up, the ruler included.",
            ));
            out.push(
                Control::new(
                    &id("ruler"),
                    "Calibration ruler",
                    Kind::Toggle(Some(hs.ruler)),
                )
                .group(group)
                .help(
                    "Lights LEDs up to the LED count: every 10th is blue, the last is red, the \
                     others are dim white. The count is right when the strip's last LED is red.",
                ),
            );
            let options = ColorOrder::ALL
                .iter()
                .map(|o| format!("{o:?}").to_uppercase())
                .collect();
            let index = ColorOrder::ALL.iter().position(|o| Some(*o) == hs.order);
            out.push(
                Control::new(
                    &id("order"),
                    "Colour order",
                    Kind::Choice { options, index },
                )
                .group(group),
            );
            out.push(
                Control::new(
                    &id("order_test"),
                    "Test colour order",
                    Kind::Toggle(Some(hs.order_test)),
                )
                .group(group)
                .help(
                    "Lights the first two LEDs. Choose the colours you see, and the colour order \
                     is set.",
                ),
            );
            if hs.order_test {
                for (k, label) in [
                    "LED 1 is sent red; it shows",
                    "LED 2 is sent green; it shows",
                ]
                .into_iter()
                .enumerate()
                {
                    let options = ["?", "Red", "Green", "Blue"].map(String::from).to_vec();
                    let index = SEEN.iter().position(|s| *s == hs.seen[k]);
                    let f = if k == 0 { "seen_red" } else { "seen_green" };
                    out.push(
                        Control::new(&id(f), label, Kind::Choice { options, index }).group(group),
                    );
                }
            }
            // The firmware's own effects use the controller's stored order, not ours.
            let mut write = Control::new(
                &id("order_write"),
                "Use this order for hardware effects too",
                Kind::Action,
            );
            write.enabled = CALIBRATION_FIELD_ORDER_VERIFIED;
            if let Some(info) = &self.info {
                let c = info.calibration;
                let word = [c.d_led1, c.d_led2][h as usize];
                let order = ColorOrder::from_calibration(word).ok().flatten();
                let name = order.map_or("no set order".into(), |o| format!("{o:?}").to_uppercase());
                write = write.help(&format!("The board's own effects use {name} now."));
            }
            out.push(write.group(group));
        }
        out
    }

    /// Validates a UI change against the current controls, updates the cached state and
    /// returns the packets that bring the board in line. Talks to no hardware.
    fn plan(&mut self, id: &str, value: &Value) -> io::Result<Vec<Packet>> {
        model::apply(&mut self.build_controls(), id, value)?;
        if id == "reset" {
            for z in &mut self.zones {
                z.mode = Mode::Unchanged;
            }
            for h in &mut self.headers {
                h.ruler = false;
                h.order_test = false;
            }
            return Ok(self.reset());
        }
        let (key, field) = id.split_once('.').unwrap_or((id, ""));
        let zi = ZONE_KEYS
            .iter()
            .position(|k| *k == key)
            .ok_or_else(|| refusal(io::ErrorKind::InvalidInput, format!("{id} is read-only")))?;
        let zone = Zone::ALL[zi];
        let z = &mut self.zones[zi];
        match (field, value) {
            ("mode", Value::Index(i)) => {
                let mode = modes(zone)[*i];
                if z.mode != mode {
                    z.mode = mode;
                    z.e.colors = 0; // palette counts mean different things per effect
                }
                // They'd hide the effect just chosen (#724).
                if let Some(h) = header_of(zone) {
                    let hs = &mut self.headers[h as usize];
                    (hs.ruler, hs.order_test) = (false, false);
                }
            }
            ("color", Value::Color(c)) => z.e.color = *c,
            // 100 is all Pulse shows of a brighter stored value: writing it back must not dim a
            // later Static (#200)
            ("brightness", Value::Number(b)) if z.mode == Mode::Effect(EffectKind::Pulse) => {
                let b = *b as u8;
                if z.e.brightness.min(MAX_PULSE_BRIGHTNESS) != b {
                    z.e.brightness = b;
                }
            }
            ("brightness", Value::Number(b)) => z.e.brightness = *b as u8,
            ("speed", Value::Index(i)) => z.e.speed = SPEEDS[*i].0,
            ("colors", Value::Number(n)) => z.e.colors = *n as u8,
            ("flashes", Value::Number(n)) => z.e.flashes = *n as u8,
            ("fade", Value::Bool(b)) => z.e.fade = *b,
            ("white_balance", Value::Index(i)) => z.wb = WhiteBalance::ALL[*i],
            _ => {
                let h = header_of(zone).expect("only headers have other controls");
                let hs = &mut self.headers[h as usize];
                match (field, value) {
                    ("leds", Value::LedColor(i, c)) => hs.leds[*i] = Some(*c),
                    ("leds", Value::LedCount(n)) => {
                        // The class follows in length_for, once the header is shown.
                        let mut cut = hs.leds.split_off(hs.leds.len().min(*n));
                        cut.append(&mut hs.tail);
                        let back = cut.len().min(*n - hs.leds.len());
                        hs.leds.extend(cut.drain(..back));
                        hs.leds.resize(*n, None);
                        hs.tail = cut;
                    }
                    ("ruler", Value::Bool(b)) => {
                        hs.ruler = *b;
                        hs.order_test &= !*b;
                    }
                    ("order", Value::Index(i)) => hs.order = Some(ColorOrder::ALL[*i]),
                    ("order_test", Value::Bool(b)) => {
                        hs.order_test = *b;
                        hs.seen = [None; 2];
                        hs.ruler &= !*b;
                    }
                    ("seen_red" | "seen_green", Value::Index(i)) => {
                        let k = usize::from(field == "seen_green");
                        if SEEN[*i].is_some() && SEEN[*i] == hs.seen[1 - k] {
                            return Err(refusal(
                                io::ErrorKind::InvalidInput,
                                "the two LEDs can't both show the same colour: check the other \
                                 answer first",
                            ));
                        }
                        hs.seen[k] = SEEN[*i];
                        if let [Some(r), Some(g)] = hs.seen
                            && let Some(o) = ColorOrder::from_answers(r, g)
                        {
                            hs.order = Some(o);
                            hs.order_test = false;
                        }
                    }
                    _ => unreachable!("model::apply accepted {id} = {value:?}"),
                }
            }
        }
        Ok(self.bring_in_line(zone))
    }

    /// The [`lighting_reset`], and what is known of the board after it.
    fn reset(&mut self) -> Vec<Packet> {
        self.forget_hardware_state();
        self.direct = [Some(false); 2];
        lighting_reset()
    }

    /// What `zone` still needs to show its state, in one order for every header touched: length
    /// classes, then the shared 0x32, then each header's content (frame, or effect and apply).
    fn bring_in_line(&mut self, zone: Zone) -> Vec<Packet> {
        let Some(h) = header_of(zone) else {
            return self.content(zone);
        };
        let mut out = Vec::new();
        let stale = self.mask_change(h);
        let mut targets = vec![h];
        if stale.is_some_and(|s| s[other(h) as usize]) {
            // The 0x32 moves the other header too: bring it up to date the same way.
            targets.push(other(h));
        }
        for &t in &targets {
            out.extend(self.length_for(t));
        }
        if let Some(stale) = stale {
            out.push(self.commit_mask(stale));
        }
        for &t in &targets {
            out.extend(self.content(header_zone(t)));
        }
        out
    }

    /// `plan` for each of `changes`, each packet with the index of its change, up to the one that
    /// is refused.
    fn plan_each(&mut self, changes: &[(String, Value)]) -> Batch {
        let mut packets = Vec::new();
        for (i, (id, value)) in changes.iter().enumerate() {
            // plan() checks before it changes anything, so a refusal leaves the state as is.
            match self.plan(id, value) {
                Ok(ps) => packets.extend(ps.into_iter().map(|p| (i, p))),
                Err(e) => return (packets, Some((i, e))),
            }
        }
        (packets, None)
    }

    /// `plan_each`, with each slot written once. If the accent gets its first effect since a power
    /// loss (`accent_freed`), the reset goes first and that effect right after it, the only order
    /// seen to work (#292). At the end comes what else the app shows, as the reset took that too;
    /// it counts as part of the last change.
    fn plan_all(&mut self, changes: &[(String, Value)]) -> Batch {
        let before = (
            self.zones.clone(),
            self.headers.clone(),
            self.direct,
            self.direct_touched,
            self.info.clone(),
        );
        let accent = |(_, p): &(usize, Packet)| p[1] == CMD_ACCENT && p[11] != 0;
        let (packets, refused) = self.plan_each(changes);
        if !packets.iter().any(accent) || self.accent_freed() {
            return (coalesce(packets), refused);
        }
        (
            self.zones,
            self.headers,
            self.direct,
            self.direct_touched,
            self.info,
        ) = before;
        self.emptied = true; // until note_reset
        let mut out: Vec<_> = self.reset().into_iter().map(|p| (0, p)).collect();
        let (mut packets, refused) = self.plan_each(changes);
        let done = refused.as_ref().map_or(changes.len(), |(i, _)| *i);
        for zone in Zone::ALL {
            let rest = self.bring_in_line(zone);
            packets.extend(rest.into_iter().map(|p| (done - 1, p)));
        }
        let mut packets = coalesce(packets);
        if let Some(at) = packets.iter().position(accent) {
            packets[..at + 2].rotate_right(2); // with its apply
        }
        out.extend(packets);
        (out, refused)
    }

    /// `cc 34` for a header that is shown (effect, frame, ruler or test) and calibrated, when
    /// the controller's class doesn't fit its LED count (e.g. after a power cycle).
    fn length_for(&mut self, h: Header) -> Option<Packet> {
        if !self.owns_length(h) {
            return None;
        }
        self.length_packet(h, self.headers[h as usize].leds.len())
    }

    fn owns_length(&self, h: Header) -> bool {
        let hs = &self.headers[h as usize];
        let shown =
            hs.ruler || hs.order_test || self.zones[header_zone_index(h)].mode != Mode::Unchanged;
        shown && !hs.leds.is_empty()
    }

    /// `cc 34` as it has to go out right now: another program may have changed the length of a
    /// header this app doesn't show since the last read (#1109).
    fn live_lengths(&mut self) -> io::Result<Packet> {
        let dev = self.dev.as_deref().unwrap();
        let info = read_info(dev).or_else(|e| match e.kind() {
            // that program may have done it between the two answers
            io::ErrorKind::InvalidData => read_info(dev),
            _ => Err(e),
        })?;
        let mut n = info.length_nibbles;
        for h in [Header::DLed1, Header::DLed2] {
            if self.owns_length(h) {
                n[h as usize] = LengthClass::for_count(self.headers[h as usize].leds.len()) as u8;
            }
        }
        if let Some(info) = &mut self.info {
            info.length_nibbles = n;
        }
        Ok(lengths_packet(n))
    }

    /// Whether editing header `h` needs a `0x32`, and which headers' bits it would change.
    /// The other header's bit always follows that header's own state.
    fn mask_change(&self, h: Header) -> Option<[bool; 2]> {
        let want = [
            self.wants_direct(Header::DLed1),
            self.wants_direct(Header::DLed2),
        ];
        let hi = h as usize;
        let send = match self.direct[hi] {
            Some(known) => known != want[hi],
            // Unknown register: leave it alone while the header stays "Unchanged", unless a
            // failed change may have left our own bit in it (#343).
            None => {
                want[hi]
                    || self.direct_touched
                    || self.zones[header_zone_index(h)].mode != Mode::Unchanged
            }
        };
        send.then(|| [0, 1].map(|i| self.direct[i] != Some(want[i])))
    }

    /// Records the new `0x32` bits and marks what they make stale: a header entering per-LED
    /// mode blanks up to its (already restored) length class, one leaving it gets its effect
    /// written again.
    fn commit_mask(&mut self, stale: [bool; 2]) -> Packet {
        let want = [
            self.wants_direct(Header::DLed1),
            self.wants_direct(Header::DLed2),
        ];
        for (i, h) in [Header::DLed1, Header::DLed2].into_iter().enumerate() {
            if stale[i] {
                if want[i] {
                    let capacity = self
                        .info
                        .as_ref()
                        .and_then(|info| info.length_class(h))
                        .map_or(0, LengthClass::capacity);
                    let hs = &mut self.headers[i];
                    hs.last_frame = None;
                    hs.lit = MAX_ARGB_LEDS.min(hs.lit.max(hs.leds.len()).max(capacity));
                } else {
                    self.zones[header_zone_index(h)].sent = None;
                }
            }
            self.direct[i] = Some(want[i]);
        }
        self.direct_touched = true;
        direct_mode(want[0], want[1])
    }

    /// `cc 34` when the header's length class has to change for `n` LEDs.
    fn length_packet(&mut self, h: Header, n: usize) -> Option<Packet> {
        let info = self.info.as_mut()?;
        let want = LengthClass::for_count(n);
        if info.length_class(h) == Some(want) {
            return None;
        }
        if self.direct[h as usize] != Some(true) {
            // An effect may have lit that much: the first frame has to darken it (#1138).
            let old = info.length_class(h).map_or(0, LengthClass::capacity);
            let hs = &mut self.headers[h as usize];
            hs.lit = hs.lit.max(old);
        }
        let p = encode_lengths(h, want, info);
        info.length_nibbles[h as usize] = want as u8;
        Some(p)
    }

    /// A zone's content: the per-LED frame while a header shows one, otherwise its effect and
    /// an apply of exactly that slot. Skips what is already known to be on the controller.
    fn content(&mut self, zone: Zone) -> Vec<Packet> {
        let mut out = Vec::new();
        let zi = zone_index(zone);
        let wb = self.zones[zi].wb;
        if let Some(h) = header_of(zone)
            && self.wants_direct(h)
        {
            let hs = &mut self.headers[h as usize];
            let n = hs.leds.len();
            let (mut frame, order) = if hs.ruler {
                (ruler_frame(n, 0), hs.order.unwrap_or(ColorOrder::Grb))
            } else if hs.order_test {
                (vec![[255, 0, 0], [0, 255, 0]], ColorOrder::Rgb)
            } else {
                (
                    // The ruler and colour test above stay pure channels: they find the order.
                    hs.leds
                        .iter()
                        .map(|c| wb.scale(c.unwrap_or_default()))
                        .collect(),
                    hs.order.unwrap_or(ColorOrder::Grb),
                )
            };
            let mut shown = frame.clone();
            while shown.last() == Some(&[0, 0, 0]) {
                shown.pop();
            }
            let key = Some((order, shown, n));
            if key != hs.last_frame {
                let lit = frame.len();
                // Dark up to the calibrated count (a shorter frame, like the colour test, must
                // not leave the rest showing old data) and over anything lit before.
                frame.resize(lit.max(hs.lit).max(n), [0, 0, 0]);
                hs.lit = lit;
                out.extend(encode_frame(h, &frame, order));
                hs.last_frame = key;
            }
            return out;
        }
        if let Mode::Effect(kind) = self.zones[zi].mode {
            let e = self.zones[zi].e;
            let p = encode_effect(
                zone,
                &Effect {
                    kind,
                    color: wb.scale(e.color),
                    ..e
                },
            );
            if self.zones[zi].sent != Some(p) {
                self.zones[zi].sent = Some(p);
                out.push(p);
                out.push(apply(zone.mask())); // exactly the slot just written
            }
        }
        out
    }
}

impl Device for Fusion2 {
    fn id(&self) -> String {
        format!("gigabyte_fusion2:{VENDOR_ID:04x}:{PRODUCT_ID:04x}")
    }

    fn name(&self) -> String {
        "Gigabyte RGB Fusion 2 (motherboard)".into()
    }

    fn kind(&self) -> DeviceKind {
        DeviceKind::Motherboard
    }

    fn scene(&self, scene: &Scene) -> ScenePlan {
        scene_plan(
            scene,
            &self.headers,
            self.zones.each_ref().map(|z| z.e.brightness),
        )
    }

    /// The whole scene at once (#200): every change is checked and planned before anything
    /// is sent, then an effect write that a later one to the same slot replaces is dropped
    /// with its apply. A zone that changes mode and colour gets one effect write (no flash of
    /// its old colour), and a scene takes at most one paced write per zone, plus the reset the
    /// first time (`plan_all`). The trait's contract holds: on `Err((i, _))` exactly `changes[..i]`
    /// reached the board, so a refused change still gets the ones before it sent, as one `set` at
    /// a time would. Only the accent, sent first after a reset, may be further than that when a
    /// send fails; it's sent again then.
    fn apply_scene(&mut self, changes: &[(String, Value)]) -> Result<(), (usize, io::Error)> {
        self.open().map_err(|e| (0, e))?;
        let before = (
            self.zones.clone(),
            self.headers.clone(),
            self.direct,
            self.info.clone(),
        );
        let asleep = (self.asleep)();
        let (sent, refused) = self.plan_all(changes);
        if sent.is_empty()
            && let Err(e) = self.send_all(&[])
        {
            self.roll_back((before.0, before.1));
            return Err((0, e));
        }
        for (k, (_, p)) in sent.iter().enumerate() {
            if let Err(e) = self.send_all(&[*p]) {
                // The first change with anything (or a write that replaced it) not sent yet.
                let i = sent[k..].iter().map(|(i, _)| *i).min().unwrap_or(0);
                // Show what one set at a time would: the changes before the failed one, not
                // the whole planned scene.
                (self.zones, self.headers, self.direct, self.info) = before;
                for (id, value) in &changes[..i] {
                    if self.plan(id, value).is_err() {
                        break;
                    }
                }
                let reached = (self.zones.clone(), self.headers.clone());
                self.roll_back(reached);
                return Err((i, e));
            }
        }
        let sent: Vec<Packet> = sent.into_iter().map(|(_, p)| p).collect();
        self.note_reset(&sent, asleep);
        if let Some((i, e)) = refused {
            // changes[..i] were sent: keep their calibration, as set() would have (#247).
            // If that save fails, its error is reported in place of the refusal.
            self.save_calibration_if_changed().map_err(|e| (i, e))?;
            return Err((i, e));
        }
        self.save_calibration_if_changed()
            .map_err(|e| (changes.len(), e))
    }

    fn controls(&mut self) -> io::Result<Vec<Control>> {
        self.open()?;
        Ok(self.build_controls())
    }

    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        self.open()?;
        if let Some(key) = control.strip_suffix(".order_write") {
            model::apply(&mut self.build_controls(), control, value)?;
            let r = self.write_order(if key == "d_led1" {
                Header::DLed1
            } else {
                Header::DLed2
            });
            if r.is_err() {
                self.lose();
            }
            return r;
        }
        let before = (self.zones.clone(), self.headers.clone());
        let asleep = (self.asleep)();
        let (packets, refused) = self.plan_all(&[(control.to_string(), value.clone())]);
        if let Some((_, e)) = refused {
            return Err(e);
        }
        let packets: Vec<Packet> = packets.into_iter().map(|(_, p)| p).collect();
        if let Err(e) = self.send_all(&packets) {
            // A failed reset may have emptied some slots: the modes stay unknown.
            let shown = match control {
                "reset" => (self.zones.clone(), self.headers.clone()),
                _ => before,
            };
            self.roll_back(shown);
            return Err(e);
        }
        self.note_reset(&packets, asleep);
        self.save_calibration_if_changed()
    }

    /// Each zone's mode before its parameters, which `plan` refuses without it; a header's LED
    /// colours before it, so per-LED mode starts with one whole frame. The firmware can't save
    /// any of this (`support_cmd_flag` 0). The calibration isn't listed: `calibration.conf`
    /// keeps it.
    fn volatile_controls(&self) -> &'static [&'static str] {
        &[
            "led_c1.mode",
            "led_c1.brightness",
            "led_c1.color",
            "led_c1.speed",
            "led_c1.colors",
            "led_c1.flashes",
            "led_c1.fade",
            "accent.mode",
            "accent.brightness",
            "accent.color",
            "accent.speed",
            "accent.colors",
            "accent.flashes",
            "accent.fade",
            "led_c2.mode",
            "led_c2.brightness",
            "led_c2.color",
            "led_c2.speed",
            "led_c2.colors",
            "led_c2.flashes",
            "led_c2.fade",
            "d_led1.leds",
            "d_led1.mode",
            "d_led1.brightness",
            "d_led1.color",
            "d_led1.speed",
            "d_led1.colors",
            "d_led1.flashes",
            "d_led1.fade",
            "d_led2.leds",
            "d_led2.mode",
            "d_led2.brightness",
            "d_led2.color",
            "d_led2.speed",
            "d_led2.colors",
            "d_led2.flashes",
            "d_led2.fade",
        ]
    }
    fn write_only(&self) -> bool {
        true
    }
    fn forget_shown(&mut self) {
        self.forget_hardware_state();
        // the length classes went with the power too; a lost node is opened again
        match self.dev.as_deref().map(read_info) {
            Some(Ok(info)) => self.set_info(info),
            Some(Err(_)) => self.lose(),
            None => {}
        }
    }
    /// Once, when the node first opens: nothing says whether the board lost power since. And after
    /// a reset for the accent that failed (`emptied`), when the board can be read again.
    fn take_reconnected(&mut self) -> Option<Reconnect> {
        self.dev.as_ref()?;
        let emptied = std::mem::take(&mut self.emptied);
        match std::mem::take(&mut self.fresh) {
            true => Some(Reconnect::PoweredOn),
            false => emptied.then_some(Reconnect::Diverged),
        }
    }
}

/// Planned packets, each with the index of its change, and the change that was refused.
type Batch = (Vec<(usize, Packet)>, Option<(usize, io::Error)>);

/// This start of the PC: the runtime folder can outlast it when it's in `/tmp`.
fn boot_id() -> String {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id");
    id.unwrap_or_default().trim().into()
}

/// Drops each effect write that a later write to the same slot replaces, with the apply of
/// exactly that slot right after it. Everything else keeps its order. Each packet carries the
/// first change it stands for: its own, or that of a write it replaced, so a failed send can
/// say which changes never reached the board. Emptying a slot (type 0) isn't an effect write:
/// the one after it doesn't replace it.
fn coalesce(packets: Vec<(usize, Packet)>) -> Vec<(usize, Packet)> {
    let effect = |p: &Packet| (CMD_EFFECT_BASE..CMD_APPLY).contains(&p[1]) && p[11] != 0;
    let n = packets.len();
    let mut keep = vec![true; n];
    let mut first: Vec<usize> = packets.iter().map(|(i, _)| *i).collect();
    for k in 0..n {
        let p = &packets[k].1;
        if !effect(p) {
            continue;
        }
        if let Some(m) = (k + 1..n).find(|&m| packets[m].1[1] == p[1]) {
            keep[k] = false;
            first[m] = first[m].min(first[k]);
            if let Some((_, a)) = packets.get(k + 1)
                && a[1] == CMD_APPLY
                && a[2..6] == p[2..6]
            {
                keep[k + 1] = false;
            }
        }
    }
    // A kept effect's apply stands in for the dropped ones' applies too (#247).
    for m in 0..n.saturating_sub(1) {
        let (p, a) = (&packets[m].1, &packets[m + 1].1);
        if keep[m] && keep[m + 1] && effect(p) && a[1] == CMD_APPLY && a[2..6] == p[2..6] {
            first[m + 1] = first[m + 1].min(first[m]);
        }
    }
    packets
        .into_iter()
        .zip(first)
        .zip(keep)
        .filter_map(|(((_, p), i), k)| k.then_some((i, p)))
        .collect()
}

/// A scene on every zone, each zone's mode before its colour (the colour control exists only
/// in a colour mode). A header with its calibration ruler or colour test on would stay in
/// per-LED mode, so those go off first. Sends no save command, so nothing here survives a full
/// power-off: D_LED2 came back white and the accent orange-ish (#74). Effect writes are
/// paced 100 ms apart (EFFECT_INTERVAL); [`Fusion2`]'s `apply_scene` sends one per zone, which
/// is the plan's cost. The first scene after a power loss also sends the reset for the accent
/// (#292), about 1.3 s in all; the cost only orders the devices, so it leaves that out.
/// `brightness` is each zone's stored brightness: pulse's cap of 100 is only raised to, never
/// stored over a brighter one, so a later static white still goes out at 255.
fn scene_plan(scene: &Scene, headers: &[HeaderState; 2], brightness: [u8; 5]) -> ScenePlan {
    use EffectKind::*;
    let mut changes = Vec::new();
    for (zi, zone) in Zone::ALL.into_iter().enumerate() {
        let key = ZONE_KEYS[zi];
        let mut set = |f: &str, v: Value| changes.push((format!("{key}.{f}"), v));
        if let Some(h) = header_of(zone) {
            let hs = &headers[h as usize];
            if hs.ruler {
                set("ruler", Value::Bool(false));
            }
            if hs.order_test {
                set("order_test", Value::Bool(false));
            }
        }
        let mode = |k| {
            let i = modes(zone).iter().position(|m| *m == Mode::Effect(k));
            Value::Index(i.expect("every zone has the effect modes"))
        };
        // Full brightness with every lit scene: a zone keeps its last brightness otherwise,
        // and white below 255 looks orange on this board (#6, #200). Pulse's own cap is 100.
        let full = |k| {
            Value::Number(f32::from(if k == Pulse {
                MAX_PULSE_BRIGHTNESS
            } else {
                MAX_BRIGHTNESS
            }))
        };
        match *scene {
            Scene::Off => set("mode", mode(Off)),
            Scene::Static(c) => {
                set("mode", mode(Static));
                set("brightness", full(Static));
                set("color", Value::Color(c));
            }
            Scene::Rainbow => {
                set("mode", mode(ColorCycle));
                set("brightness", full(ColorCycle));
                set("colors", Value::Number(7.0));
                set("fade", Value::Bool(true));
            }
            // Pulse's palette is the board's own, so each zone pulses in one of the two colours.
            // The accent (the board's own LEDs, weak in blue) gets the first colour and the
            // D_LED2 cooler the second, so both lit zones on this PC differ and a blue second
            // colour lands where it shows (#200: red/blue left the accent "dark").
            Scene::TwoColour(a, b) => {
                set("mode", mode(Pulse));
                // Pulse is capped at 100 on the wire anyway; storing 100 over 255 would make a
                // later Static white go out at 100, the orange #200 fixes.
                if brightness[zi] < MAX_PULSE_BRIGHTNESS {
                    set("brightness", full(Pulse));
                }
                set("color", Value::Color(if zi % 2 == 1 { a } else { b }));
                set("colors", Value::Number(0.0));
            }
        }
    }
    let mut plan = match scene {
        Scene::Off | Scene::Static(_) => ScenePlan::exact(changes),
        Scene::Rainbow => ScenePlan::close(
            changes,
            "each zone fades through the board's colour palette on its own",
        ),
        Scene::TwoColour(..) => ScenePlan::close(
            changes,
            "zones alternate between the two colours, each pulsing; the board's own LEDs show blue only faintly",
        ),
    };
    // apply_scene writes each zone's effect once.
    plan.cost = EFFECT_INTERVAL * Zone::ALL.len() as u32;
    plan
}

impl Fusion2 {
    /// With nothing to send, asks the controller for its info block instead, as opening it does:
    /// a change that is already shown counts as done only if the controller is still there (#343).
    fn send_all(&mut self, packets: &[Packet]) -> io::Result<()> {
        if packets.is_empty() {
            return read_info(self.dev.as_deref().unwrap()).map(drop);
        }
        for p in packets {
            if (CMD_EFFECT_BASE..CMD_APPLY).contains(&p[1]) {
                // Flash wear on effect writes is unknown: at most one every 100 ms.
                if let Some(wait) = self
                    .last_effect
                    .map(|t| self.effect_interval.saturating_sub(t.elapsed()))
                {
                    (self.sleep)(wait);
                }
                self.last_effect = Some(Instant::now());
            }
            let p = match p[1] {
                CMD_LENGTHS => self.live_lengths()?,
                _ => *p,
            };
            self.dev.as_deref().unwrap().send_feature(&p)?;
            if p[1] == CMD_DIRECT_MASK {
                (self.sleep)(self.switch_wait);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `0x60` reply read from the real board (IT5701 V3.5.2.0, 2026-12-21).
    const LIVE_INFO: &str = "cc 01 00 07 03 05 02 00 00 00 00 00 49 54 35 37 30 31 2d 47 49 47 41 42 59 54 45 20 56 33 2e 35 \
                             2e 32 2e 30 00 00 00 00 00 01 02 00 02 00 01 00 02 00 01 00 00 01 02 00 00 01 01 57 00 00 00 00";

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    fn expect(p: &[u8], s: &str) {
        let mut want = hex(s);
        want.resize(PACKET_LEN, 0);
        assert_eq!(p, &want[..]);
    }

    #[test]
    fn decodes_live_info() {
        let i = Info::decode(&hex(LIVE_INFO)).unwrap();
        assert_eq!(i.name, "IT5701-GIGABYTE V3.5.2.0");
        assert_eq!(i.firmware, [3, 5, 2, 0]);
        assert_eq!(
            (i.product, i.device_num, i.strip_detect, i.support_flags),
            (1, 0, 7, 0)
        );
        assert!(!i.supports_persistence());
        assert_eq!(i.length_class(Header::DLed1), Some(LengthClass::Upto32));
        assert_eq!(i.chip_id, 0x5701_0100);
        let c = i.calibration;
        assert_eq!(
            ColorOrder::from_calibration(c.d_led1),
            Ok(Some(ColorOrder::Grb))
        );
        assert_eq!(
            ColorOrder::from_calibration(c.d_led2),
            Ok(Some(ColorOrder::Grb))
        );
        assert_eq!(
            ColorOrder::from_calibration(c.mainboard),
            Ok(Some(ColorOrder::Bgr))
        );
        assert_eq!(
            ColorOrder::from_calibration(c.spare0),
            Ok(Some(ColorOrder::Bgr))
        );
        assert_eq!(ColorOrder::from_calibration(c.spare1), Ok(None));
    }

    #[test]
    fn rejects_bad_info() {
        assert_eq!(Info::decode(&[0xcc; 10]), Err(InfoError::TooShort(10)));
        let mut b = hex(LIVE_INFO);
        b[0] = 0;
        assert_eq!(Info::decode(&b), Err(InfoError::BadReportId(0)));
        let mut b = hex(LIVE_INFO);
        b[12] = b'X';
        assert!(matches!(
            Info::decode(&b),
            Err(InfoError::UnknownFirmware(_))
        ));
    }

    #[test]
    fn calibration_words_round_trip() {
        assert_eq!(ColorOrder::Grb.to_calibration(), 0x0001_0002);
        assert_eq!(ColorOrder::Bgr.to_calibration(), 0x0002_0100);
        for o in ColorOrder::ALL {
            assert_eq!(
                ColorOrder::from_calibration(o.to_calibration()),
                Ok(Some(o))
            );
        }
        assert_eq!(ColorOrder::from_calibration(0x0000_0101), Err(0x101));
        assert_eq!(ColorOrder::from_calibration(0x0102_0100), Err(0x0102_0100));
    }

    #[test]
    fn info_query() {
        expect(&query_info(), "cc 60");
    }

    #[test]
    fn static_effect_on_led_c1() {
        let e = Effect {
            kind: EffectKind::Static,
            color: [0xff, 0x21, 0x00],
            brightness: 90,
            speed: Speed::Normal,
            ..Default::default()
        };
        expect(
            &encode_effect(Zone::LedC1, &e),
            "cc 21 02 00 00 00 00 00 00 00 00 01 5a 00 00 21 ff 00",
        );
    }

    #[test]
    fn pulse_matches_vendor_capture() {
        // liquidctl `pulse` normal: periods b0 04 b0 04 f4 01, then 00 00, params 00 01 00.
        let e = Effect {
            kind: EffectKind::Pulse,
            color: [1, 2, 3],
            brightness: 100,
            speed: Speed::Normal,
            ..Default::default()
        };
        expect(
            &encode_effect(Zone::DLed1, &e),
            "cc 25 20 00 00 00 00 00 00 00 00 02 64 00 03 02 01 00 00 00 00 00 \
             b0 04 b0 04 f4 01 00 00 00 01 00",
        );
    }

    #[test]
    fn flash_and_double_flash() {
        let e = Effect {
            kind: EffectKind::Flash,
            color: [0, 0, 0xff],
            brightness: 100,
            speed: Speed::Slowest,
            ..Default::default()
        };
        expect(
            &encode_effect(Zone::LedC2, &e),
            "cc 24 10 00 00 00 00 00 00 00 00 03 64 00 ff 00 00 00 00 00 00 00 \
             64 00 64 00 60 09 00 00 00 01 01",
        );
        let e = Effect {
            kind: EffectKind::DoubleFlash,
            ..e
        };
        expect(
            &encode_effect(Zone::DLed2, &e),
            "cc 26 40 00 00 00 00 00 00 00 00 03 64 00 ff 00 00 00 00 00 00 00 \
             64 00 64 00 28 0a 00 00 00 01 02",
        );
    }

    #[test]
    fn color_cycle_ignores_color() {
        let e = Effect {
            kind: EffectKind::ColorCycle,
            color: [9, 8, 7],
            brightness: 100,
            speed: Speed::Ludicrous,
            ..Default::default()
        };
        expect(
            &encode_effect(Zone::ChipsetAccent, &e),
            "cc 22 04 00 00 00 00 00 00 00 00 04 64 00 00 00 00 00 00 00 00 00 \
             cc 01 68 01 00 00 00 00 07 00 00",
        );
    }

    #[test]
    fn brightness_is_full_range_except_pulse() {
        let e = Effect {
            kind: EffectKind::Static,
            color: [0, 0, 0],
            brightness: 255,
            speed: Speed::Normal,
            ..Default::default()
        };
        assert_eq!(encode_effect(Zone::LedC1, &e)[12], 255);
        let e = Effect {
            kind: EffectKind::Pulse,
            ..e
        };
        assert_eq!(encode_effect(Zone::LedC1, &e)[12], 100);
    }

    #[test]
    fn off_is_static_black() {
        let e = Effect {
            kind: EffectKind::Off,
            color: [9, 9, 9],
            brightness: 50,
            ..Default::default()
        };
        expect(
            &encode_effect(Zone::DLed2, &e),
            "cc 26 40 00 00 00 00 00 00 00 00 01 00 00 00 00 00",
        );
    }

    #[test]
    fn flash_typo_is_fixed() {
        let e = Effect {
            kind: EffectKind::Flash,
            speed: Speed::Slower,
            ..Default::default()
        };
        assert_eq!(encode_effect(Zone::LedC1, &e)[26..28], [0x98, 0x08]);
        let e = Effect {
            kind: EffectKind::DoubleFlash,
            speed: Speed::Normal,
            ..Default::default()
        };
        assert_eq!(encode_effect(Zone::LedC1, &e)[26..28], [0x98, 0x08]);
    }

    #[test]
    fn palette_flash_count_and_cut_are_bounded() {
        let e = Effect {
            kind: EffectKind::Pulse,
            colors: 200,
            ..Default::default()
        };
        assert_eq!(encode_effect(Zone::LedC1, &e)[30], 7);
        let e = Effect {
            kind: EffectKind::Flash,
            colors: 3,
            flashes: 0,
            ..Default::default()
        };
        assert_eq!(encode_effect(Zone::LedC1, &e)[30..33], [3, 1, 1]);
        let e = Effect { flashes: 99, ..e };
        assert_eq!(encode_effect(Zone::LedC1, &e)[32], 7);
        // Double flash keeps its fixed count of 2.
        let e = Effect {
            kind: EffectKind::DoubleFlash,
            flashes: 5,
            ..e
        };
        assert_eq!(encode_effect(Zone::LedC1, &e)[32], 2);
        let e = Effect {
            kind: EffectKind::ColorCycle,
            colors: 0,
            fade: false,
            ..Default::default()
        };
        let p = encode_effect(Zone::LedC1, &e);
        assert_eq!((p[30], &p[24..26]), (7, &[0, 0][..]));
        let e = Effect {
            colors: 9,
            fade: true,
            ..e
        };
        assert_eq!(
            encode_effect(Zone::LedC1, &e)[30],
            7,
            "cycle palette clamped too"
        );
        let e = Effect { colors: 3, ..e };
        assert_eq!(encode_effect(Zone::LedC1, &e)[30], 3);
    }

    #[test]
    fn colour_cycle_fade_never_exceeds_its_period() {
        // Exo: period1 must be <= period0 for colour cycle.
        for speed in SPEEDS.map(|s| s.0) {
            let (p, _) = timing(EffectKind::ColorCycle, speed);
            assert!(p[1] <= p[0], "{speed:?}");
        }
    }

    #[test]
    fn random() {
        let e = Effect {
            kind: EffectKind::Random,
            ..Default::default()
        };
        let p = encode_effect(Zone::DLed1, &e);
        assert_eq!(
            (p[11], &p[22..24], &p[30..34]),
            (8, &[100, 0][..], &[1, 5, 0, 0][..])
        );
    }

    #[test]
    fn apply_and_direct() {
        let all = Zone::ALL.iter().fold(0, |m, z| m | z.mask());
        assert_eq!(all, 0x76);
        expect(&apply(all), "cc 28 76");
        expect(&apply(0xff), "cc 28 ff");
        expect(&direct_mode(true, true), "cc 32 03");
        expect(&direct_mode(false, true), "cc 32 02");
    }

    #[test]
    fn calibration_write_preserves_other_words() {
        let mut c = Info::decode(&hex(LIVE_INFO)).unwrap().calibration;
        c.d_led2 = ColorOrder::Rgb.to_calibration();
        expect(
            &encode_calibration(&c),
            "cc 33 02 00 01 00 02 01 00 00 00 01 02 00 00 01 02 00 00 00 00 00",
        );
    }

    #[test]
    fn length_classes() {
        assert_eq!(LengthClass::for_count(0), LengthClass::Upto32);
        assert_eq!(LengthClass::for_count(32), LengthClass::Upto32);
        assert_eq!(LengthClass::for_count(33), LengthClass::Upto64);
        assert_eq!(LengthClass::for_count(256), LengthClass::Upto256);
        assert_eq!(LengthClass::for_count(257), LengthClass::Upto512);
        assert_eq!(LengthClass::for_count(1000), LengthClass::Upto1024);
        let mut b = hex(LIVE_INFO);
        b[8] = 0x05; // a malformed D_LED1 nibble survives a D_LED2 write…
        b[9] = 0x31; // …and so do the unused registers
        let info = Info::decode(&b).unwrap();
        expect(
            &encode_lengths(Header::DLed2, LengthClass::Upto1024, &info),
            "cc 34 45 31 00",
        );
        expect(
            &encode_lengths(Header::DLed1, LengthClass::Upto64, &info),
            "cc 34 01 31 00",
        );
    }

    #[test]
    fn short_info_reply_is_refused() {
        // A get-feature that returns fewer bytes must not decode as zero (OFF) calibration words.
        let live = hex(LIVE_INFO);
        assert!(decode_reply(&live[..40]).is_err());
        assert!(decode_reply(&live).is_ok());
    }

    #[test]
    fn frame_chunks_and_orders_bytes() {
        let leds: Vec<Rgb> = (0..20).map(|i| [i, 0x80, 0xf0]).collect();
        let f = encode_frame(Header::DLed1, &leds, ColorOrder::Grb);
        assert_eq!(f.len(), 2);
        assert_eq!(&f[0][..8], &hex("cc 58 00 00 39 80 00 f0")[..]);
        assert_eq!(&f[0][59..64], &hex("80 12 f0 00 00")[..]);
        expect(&f[1], "cc 58 39 00 03 80 13 f0");
        let f = encode_frame(Header::DLed2, &leds[..1], ColorOrder::Rgb);
        expect(&f[0], "cc 59 00 00 03 00 80 f0");
    }

    #[test]
    fn frame_is_capped() {
        let f = encode_frame(Header::DLed1, &vec![[0, 0, 0]; 2000], ColorOrder::Grb);
        assert_eq!(f.len(), MAX_ARGB_LEDS.div_ceil(19));
        let last = f.last().unwrap();
        assert_eq!(u16::from_le_bytes([last[2], last[3]]), 53 * 57);
        assert_eq!(last[4], 17 * 3);
    }

    #[test]
    #[should_panic(expected = "not allowed")]
    fn save_to_flash_cannot_be_built() {
        packet(0x5e);
    }

    #[test]
    fn ruler() {
        let f = ruler_frame(12, 15);
        assert_eq!(f.len(), 15);
        assert_eq!(f[0], [24, 24, 24]);
        assert_eq!(f[9], [0, 0, 255]);
        assert_eq!(f[11], [255, 0, 0]);
        assert_eq!(f[12..], [[0, 0, 0]; 3]);
        assert!(ruler_frame(0, 0).is_empty());
    }

    #[test]
    fn color_order_from_answers() {
        use Channel::*;
        for o in ColorOrder::ALL {
            // Simulate the strip: what channel shows up when byte 0 / byte 1 is lit.
            let [ri, gi, bi] = o.indices();
            let at = |pos| {
                if ri == pos {
                    Red
                } else if gi == pos {
                    Green
                } else {
                    assert_eq!(bi, pos);
                    Blue
                }
            };
            assert_eq!(ColorOrder::from_answers(at(0), at(1)), Some(o));
        }
        assert_eq!(ColorOrder::from_answers(Red, Red), None);
    }

    /// The report descriptor read from the real board's sysfs.
    const LIVE_DESCRIPTOR: &str = "06 89 ff 09 10 a1 01 85 5a 09 01 15 00 26 ff 00 75 08 95 10 b1 00 c0 \
                                   06 89 ff 09 cc a1 01 85 cc 09 01 15 00 26 ff 00 75 08 95 3f b1 00 c0";

    fn driver() -> Fusion2 {
        let mut d = Fusion2::new(None);
        d.set_info(Info::decode(&hex(LIVE_INFO)).unwrap());
        d
    }

    fn mode_index(zone: Zone, m: Mode) -> Value {
        Value::Index(modes(zone).iter().position(|x| *x == m).unwrap())
    }

    #[test]
    fn white_balance_presets_lower_red_and_green_in_clear_steps_and_keep_black() {
        assert_eq!(WhiteBalance::None.scale([12, 200, 255]), [12, 200, 255]);
        let whites = WhiteBalance::ALL.map(|w| w.scale([255, 255, 255]));
        assert_eq!(
            whites,
            [
                [255, 255, 255],
                [210, 225, 255],
                [160, 190, 255],
                [110, 150, 255]
            ]
        );
        for pair in whites.windows(2) {
            // Each step lowers red and green by at least 30, so neighbours look different.
            assert!(pair[0][0] - pair[1][0] >= 30 && pair[0][1] - pair[1][1] >= 30);
        }
        for w in WhiteBalance::ALL {
            assert_eq!(w.scale([0, 0, 0]), [0, 0, 0], "{w:?}: black stays black");
        }
        assert_eq!(
            WhiteBalance::Medium.scale([255, 0, 0]),
            [160, 0, 0],
            "pure red stays red"
        );
    }

    #[test]
    fn an_effect_colour_is_sent_white_balanced_and_a_preset_change_resends_it() {
        let mut d = driver();
        let stat = mode_index(Zone::ChipsetAccent, Mode::Effect(EffectKind::Static));
        d.plan("accent.mode", &stat).unwrap();
        d.plan("accent.color", &Value::Color([255, 255, 255]))
            .unwrap();
        let p = d.plan("accent.white_balance", &Value::Index(2)).unwrap();
        // BGR on the wire: blue ff, green be (190), red a0 (160).
        assert_eq!(
            &p[0][..17],
            &[
                0xcc, 0x22, 0x04, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, 0, 0xff, 0xbe, 0xa0
            ]
        );
        assert_eq!(p[1], apply(0x04));
        assert!(
            d.plan("accent.white_balance", &Value::Index(2))
                .unwrap()
                .is_empty(),
            "unchanged"
        );
        // The user's chosen colour stays as chosen; only the wire is scaled.
        assert_eq!(
            d.zones[zone_index(Zone::ChipsetAccent)].e.color,
            [255, 255, 255]
        );
        // Off is unaffected.
        let off = mode_index(Zone::ChipsetAccent, Mode::Effect(EffectKind::Off));
        let p = d.plan("accent.mode", &off).unwrap();
        assert_eq!(p[0][11..17], [1, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn per_led_frames_are_white_balanced_but_the_ruler_isnt() {
        let mut d = driver();
        d.plan("d_led2.leds", &Value::LedCount(1)).unwrap();
        d.plan("d_led2.white_balance", &Value::Index(3)).unwrap();
        d.plan("d_led2.mode", &mode_index(Zone::DLed2, Mode::Direct))
            .unwrap();
        let p = d
            .plan("d_led2.leds", &Value::LedColor(0, [255, 255, 255]))
            .unwrap();
        let order = d.headers[1].order.unwrap_or(ColorOrder::Grb);
        assert_eq!(p, encode_frame(Header::DLed2, &[[110, 150, 255]], order));
        // A preset change on a lit strip re-sends the frame, scaled the new way.
        let p = d.plan("d_led2.white_balance", &Value::Index(1)).unwrap();
        assert_eq!(p, encode_frame(Header::DLed2, &[[210, 225, 255]], order));
        let p = d.plan("d_led2.ruler", &Value::Bool(true)).unwrap();
        assert!(
            p.ends_with(&encode_frame(Header::DLed2, &ruler_frame(1, 0), order)),
            "the ruler stays pure channels"
        );
    }

    #[test]
    fn white_balance_is_kept_in_the_calibration_store() {
        let mut d = driver();
        assert!(
            !d.settings().keys().any(|k| k.contains("white_balance")),
            "None isn't stored"
        );
        d.plan("accent.white_balance", &Value::Index(2)).unwrap();
        let s = d.settings();
        assert_eq!(
            s.get("accent.white_balance.value").map(String::as_str),
            Some("Medium")
        );
        let mut e = driver();
        e.apply_settings(&s);
        assert_eq!(
            e.zones[zone_index(Zone::ChipsetAccent)].wb,
            WhiteBalance::Medium
        );
        let mut bad = Settings::new();
        bad.insert("accent.white_balance.value".into(), "Purple".into());
        e.apply_settings(&bad);
        assert_eq!(
            e.zones[zone_index(Zone::ChipsetAccent)].wb,
            WhiteBalance::Medium,
            "ignored"
        );
    }

    #[test]
    fn scene_plans_go_through_the_drivers_own_checks() {
        let scenes = [
            Scene::Off,
            Scene::Static([1, 2, 3]),
            Scene::Rainbow,
            Scene::TwoColour([255, 0, 0], [0, 0, 255]),
        ];
        // with a header's calibration on, a scene has two more changes
        let mut calibrating = driver();
        calibrating
            .plan("d_led1.ruler", &Value::Bool(true))
            .unwrap();
        calibrating
            .plan("d_led2.order_test", &Value::Bool(true))
            .unwrap();
        for s in &scenes {
            // after the RAM (under 0.5 s) and before one keyboard SET (2 s), in either state (#198)
            for headers in [&driver().headers, &calibrating.headers] {
                let cost = scene_plan(s, headers, [255; 5]).cost;
                assert!(
                    cost >= EFFECT_INTERVAL * 5 && cost < Duration::from_secs(2),
                    "{s:?}"
                );
            }
            let plan = scene_plan(s, &driver().headers, [255; 5]);
            // `plan` re-renders the controls before each change, as `set` does, so a colour
            // before its mode or a value out of range fails here.
            let mut d = driver();
            for (id, v) in &plan.changes {
                assert!(!id.contains("reset"), "{s:?}: {id}");
                d.plan(id, v).unwrap_or_else(|e| panic!("{s:?} {id}: {e}"));
            }
            for key in ZONE_KEYS {
                assert!(
                    plan.changes.iter().any(|(id, _)| id.starts_with(key)),
                    "{s:?} {key}"
                );
            }
        }
        let two = scene_plan(
            &Scene::TwoColour([1, 1, 1], [2, 2, 2]),
            &driver().headers,
            [255; 5],
        )
        .changes;
        assert_eq!(
            two[0],
            (
                "led_c1.mode".into(),
                mode_index(Zone::LedC1, Mode::Effect(EffectKind::Pulse))
            )
        );
        // Full brightness stays stored: pulse caps it to 100 on the wire by itself.
        assert_eq!(two[1], ("led_c1.color".into(), Value::Color([2, 2, 2])));
        assert_eq!(
            two[4],
            ("accent.color".into(), Value::Color([1, 1, 1])),
            "the first colour"
        );
        let dim = scene_plan(
            &Scene::TwoColour([1, 1, 1], [2, 2, 2]),
            &driver().headers,
            [50; 5],
        )
        .changes;
        assert_eq!(
            dim[1],
            ("led_c1.brightness".into(), Value::Number(100.0)),
            "a dimmer zone is raised to pulse's cap"
        );
        let colour = |key: &str| {
            two.iter()
                .find(|(id, _)| *id == format!("{key}.color"))
                .unwrap()
                .1
                .clone()
        };
        assert_ne!(
            colour("accent"),
            colour("d_led2"),
            "the two lit zones here differ"
        );
    }

    #[test]
    fn all_white_shows_at_full_brightness_whatever_a_zone_was_set_to() {
        // #200: a zone left at a lower brightness made "All white" look orange.
        let mut d = driver();
        d.plan(
            "accent.mode",
            &mode_index(Zone::ChipsetAccent, Mode::Effect(EffectKind::Static)),
        )
        .unwrap();
        d.plan("accent.brightness", &Value::Number(50.0)).unwrap();
        let mut last = std::collections::BTreeMap::new();
        for (id, v) in d.scene(&Scene::Static([255, 255, 255])).changes {
            for p in d.plan(&id, &v).unwrap() {
                if (CMD_EFFECT_BASE..CMD_APPLY).contains(&p[1]) {
                    last.insert(p[1], p);
                }
            }
        }
        assert_eq!(last.len(), 5, "every zone's slot");
        for (cmd, p) in last {
            assert_eq!(
                (p[11], p[12], &p[14..17]),
                (1, 0xff, &[0xff, 0xff, 0xff][..]),
                "slot {cmd:#04x}: static white at 255"
            );
        }
    }

    #[test]
    fn a_scene_turns_a_headers_calibration_off_first() {
        let mut d = driver();
        d.plan("d_led1.leds", &Value::LedCount(3)).unwrap();
        d.plan("d_led1.ruler", &Value::Bool(true)).unwrap();
        d.plan("d_led2.order_test", &Value::Bool(true)).unwrap();
        let plan = d.scene(&Scene::Static([9, 9, 9]));
        let ids: Vec<&str> = plan.changes.iter().map(|c| &*c.0).collect();
        let pos = |id: &str| ids.iter().position(|i| *i == id).unwrap();
        assert!(pos("d_led1.ruler") < pos("d_led1.mode"));
        assert!(pos("d_led2.order_test") < pos("d_led2.mode"));
        for (id, v) in &plan.changes {
            d.plan(id, v).unwrap();
        }
        assert!(!d.headers[0].ruler && !d.headers[1].order_test);
        assert_eq!(d.zones[3].mode, Mode::Effect(EffectKind::Static));
        // Off calibration stays untouched.
        assert!(
            !driver()
                .scene(&Scene::Off)
                .changes
                .iter()
                .any(|c| c.0.contains("ruler"))
        );
    }

    #[test]
    fn descriptor_match() {
        assert!(is_fusion2_descriptor(&hex(LIVE_DESCRIPTOR)));
        assert!(!is_fusion2_descriptor(&hex("06 00 ff 09 01 a1 01 85 cc")));
    }

    #[test]
    fn fresh_state_assumes_nothing() {
        let d = driver();
        let c = d.build_controls();
        let mode = c.iter().find(|c| c.id == "led_c1.mode").unwrap();
        assert!(matches!(&mode.kind, Kind::Choice { index: None, options } if options[0] == "Off"));
        assert!(!c.iter().any(|c| c.id == "led_c1.color"));
        let leds = c.iter().find(|c| c.id == "d_led1.leds").unwrap();
        assert_eq!(
            leds.kind,
            Kind::Strip {
                led_count: 0,
                max_leds: 1024,
                colors: vec![]
            }
        );
        // Colour order is read back from the controller's calibration (GRB).
        let order = c.iter().find(|c| c.id == "d_led2.order").unwrap();
        assert!(matches!(&order.kind, Kind::Choice { index: Some(2), .. }));
    }

    #[test]
    fn static_on_led_c1_sends_effect_and_apply() {
        let mut d = driver();
        let p = d
            .plan(
                "led_c1.mode",
                &mode_index(Zone::LedC1, Mode::Effect(EffectKind::Static)),
            )
            .unwrap();
        let e = Effect {
            kind: EffectKind::Static,
            color: [255, 255, 255],
            brightness: 255,
            speed: Speed::Normal,
            ..Default::default()
        };
        assert_eq!(p, vec![encode_effect(Zone::LedC1, &e), apply(0x02)]);
        let p = d.plan("led_c1.color", &Value::Color([1, 2, 3])).unwrap();
        assert_eq!(p[0][14..17], [3, 2, 1]);
    }

    #[test]
    fn invalid_values_are_refused_before_any_packet() {
        let mut d = driver();
        assert!(d.plan("led_c1.mode", &Value::Index(99)).is_err());
        assert!(d.plan("led_c1.color", &Value::Color([1, 2, 3])).is_err()); // hidden in Unchanged
        assert!(d.plan("d_led1.leds", &Value::LedCount(1025)).is_err());
        assert!(d.plan("firmware", &Value::Trigger).is_err());
        assert!(d.plan("led_c1.leds", &Value::LedCount(1)).is_err());
    }

    #[test]
    fn nothing_connected_is_quiet() {
        let mut d = driver();
        // Ruler on an uncalibrated header: direct mode, then the 32-LED class blanked once.
        let mut want = vec![direct_mode(true, false)];
        want.extend(encode_frame(
            Header::DLed1,
            &[[0, 0, 0]; 32],
            ColorOrder::Grb,
        ));
        assert_eq!(d.plan("d_led1.ruler", &Value::Bool(true)).unwrap(), want);
        assert_eq!(
            d.plan("d_led1.ruler", &Value::Bool(false)).unwrap(),
            vec![direct_mode(false, false)]
        );
    }

    #[test]
    fn ruler_grows_length_class_and_blanks_when_shrinking() {
        let mut d = driver();
        d.plan("d_led1.ruler", &Value::Bool(true)).unwrap();
        let p = d.plan("d_led1.leds", &Value::LedCount(12)).unwrap();
        assert_eq!(
            p,
            encode_frame(Header::DLed1, &ruler_frame(12, 0), ColorOrder::Grb)
        );
        let p = d.plan("d_led1.leds", &Value::LedCount(40)).unwrap();
        expect(&p[0], "cc 34 01 00 00");
        assert_eq!(
            p[1..],
            encode_frame(Header::DLed1, &ruler_frame(40, 0), ColorOrder::Grb)[..]
        );
        // Shrinking resends the old range so LEDs past the new end go dark.
        let p = d.plan("d_led1.leds", &Value::LedCount(5)).unwrap();
        expect(&p[0], "cc 34 00 00 00");
        assert_eq!(
            p[1..],
            encode_frame(Header::DLed1, &ruler_frame(5, 40), ColorOrder::Grb)[..]
        );
        // The next frame no longer needs to.
        let p = d.plan("d_led1.leds", &Value::LedCount(6)).unwrap();
        assert_eq!(p.len(), 1);
    }

    #[test]
    fn identical_frames_are_skipped() {
        let mut d = driver();
        d.plan("d_led2.leds", &Value::LedCount(3)).unwrap();
        // Never-written LEDs are unknown, not black.
        assert!(
            matches!(&d.build_controls().iter().find(|c| c.id == "d_led2.leds").unwrap().kind,
            Kind::Strip { colors, .. } if *colors == vec![None; 3])
        );
        d.plan("d_led2.mode", &mode_index(Zone::DLed2, Mode::Direct))
            .unwrap();
        assert_eq!(
            d.plan("d_led2.order", &Value::Index(2)).unwrap(),
            Vec::<Packet>::new()
        ); // GRB again
        let p = d
            .plan("d_led2.leds", &Value::LedColor(0, [10, 20, 30]))
            .unwrap();
        expect(&p[0], "cc 59 00 00 09 14 0a 1e");
    }

    #[test]
    fn colour_order_test_sets_the_order() {
        let mut d = driver();
        d.plan("d_led1.leds", &Value::LedCount(4)).unwrap();
        // Start from RGB, so arriving at GRB proves the answers set it (the controller hint is GRB).
        d.plan("d_led1.order", &Value::Index(0)).unwrap();
        assert_eq!(d.headers[0].order, Some(ColorOrder::Rgb));
        let p = d.plan("d_led1.order_test", &Value::Bool(true)).unwrap();
        assert_eq!(p[0], direct_mode(true, false));
        // The rest of the 32-LED class is sent dark too, in case something had lit it.
        expect(&p[1], "cc 58 00 00 39 ff 00 00 00 ff 00");
        assert_eq!(p.len(), 3);
        assert!(
            d.build_controls()
                .iter()
                .any(|c| c.id == "d_led1.seen_green")
        );
        // A GRB strip shows green for byte 0 and red for byte 1.
        assert_eq!(
            d.plan("d_led1.seen_red", &Value::Index(2)).unwrap(),
            Vec::<Packet>::new()
        );
        let p = d.plan("d_led1.seen_green", &Value::Index(1)).unwrap();
        assert_eq!(d.headers[0].order, Some(ColorOrder::Grb));
        assert!(!d.headers[0].order_test);
        // Back to the header's mode (Unchanged): leave direct mode.
        assert_eq!(p, vec![direct_mode(false, false)]);
    }

    #[test]
    fn unknown_direct_mask_is_cleared_before_an_effect() {
        // OpenRGB or an earlier run may have left a header in per-LED mode.
        let mut d = driver();
        let p = d
            .plan(
                "d_led1.mode",
                &mode_index(Zone::DLed1, Mode::Effect(EffectKind::Static)),
            )
            .unwrap();
        expect(&p[0], "cc 32 00");
        assert_eq!(p.len(), 3);
        // Known now: the next effect change doesn't resend it.
        assert_eq!(
            d.plan("d_led1.brightness", &Value::Number(50.0))
                .unwrap()
                .len(),
            2
        );
        // "Unchanged" on an unknown register leaves it alone (a fresh driver, so no bit is known).
        let mut fresh = driver();
        assert_eq!(fresh.direct, [None; 2]);
        let p = fresh.plan("d_led2.order", &Value::Index(0)).unwrap();
        assert_eq!(p, Vec::<Packet>::new());
        assert_eq!(fresh.direct, [None; 2]);
    }

    #[test]
    fn reset_and_failed_sends_forget_cached_hardware_state() {
        let mut d = driver();
        let direct = mode_index(Zone::DLed2, Mode::Direct);
        d.plan("d_led2.leds", &Value::LedCount(2)).unwrap();
        d.plan("d_led2.mode", &direct).unwrap();
        d.plan("reset", &Value::Trigger).unwrap();
        // Per LED again after Reset: the 0x32 bit and the frame are both sent again.
        let p = d.plan("d_led2.mode", &direct).unwrap();
        assert_eq!(p[0], direct_mode(false, true));
        assert_eq!(p[1][1], 0x59);
        // A failed send of a planned cc 32 (set() forgets on error): the next edit resends it.
        let stat = mode_index(Zone::DLed2, Mode::Effect(EffectKind::Static));
        let p = d.plan("d_led2.mode", &stat).unwrap();
        assert_eq!(p[0], direct_mode(false, false));
        d.forget_hardware_state();
        let p = d.plan("d_led2.color", &Value::Color([1, 2, 3])).unwrap();
        assert_eq!(p[0], direct_mode(false, false));
        assert_eq!(p.len(), 3); // and the effect is rewritten too
    }

    #[test]
    fn saved_count_restores_the_length_class_before_the_first_write() {
        // Saved 100 LEDs, but the controller came up at the 32 class (e.g. after a power cycle).
        let mut d = Fusion2::new(None);
        let saved: Settings = [("d_led1.leds.count".to_string(), "100".to_string())].into();
        d.apply_settings(&saved);
        d.set_info(Info::decode(&hex(LIVE_INFO)).unwrap());
        let stat = mode_index(Zone::DLed1, Mode::Effect(EffectKind::Static));
        let p = d.plan("d_led1.mode", &stat).unwrap();
        expect(&p[0], "cc 34 02 00 00");
        assert_eq!(p.len(), 4); // lengths, cc 32, effect, apply
        // Uncalibrated headers and untouched modes leave the class alone.
        let mut d = driver();
        let p = d.plan("d_led2.order", &Value::Index(1)).unwrap();
        assert!(p.iter().all(|p| p[1] != 0x34));
    }

    #[test]
    fn calibration_round_trips_through_settings() {
        let mut d = driver();
        d.plan("d_led1.leds", &Value::LedCount(27)).unwrap();
        d.plan("d_led2.order", &Value::Index(0)).unwrap();
        let s = d.settings();
        let want: Settings = [
            ("d_led1.leds.count", "27"),
            ("d_led1.order.value", "GRB"),
            ("d_led2.order.value", "RGB"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        assert_eq!(s, want);
        let mut fresh = Fusion2::new(None);
        fresh.apply_settings(&s);
        fresh.set_info(Info::decode(&hex(LIVE_INFO)).unwrap()); // controller hint must not override
        assert_eq!(fresh.headers[0].leds.len(), 27);
        assert_eq!(fresh.headers[1].order, Some(ColorOrder::Rgb));
        // Garbage is ignored and the count is capped.
        let bad: Settings = [
            ("d_led1.leds.count", "x"),
            ("d_led2.leds.count", "99999"),
            ("d_led2.order.value", "XYZ"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        fresh.apply_settings(&bad);
        assert_eq!(
            (fresh.headers[0].leds.len(), fresh.headers[1].leds.len()),
            (27, MAX_ARGB_LEDS)
        );
        assert_eq!(fresh.headers[1].order, Some(ColorOrder::Rgb));
    }

    #[test]
    fn guarded_calibration_changes_exactly_one_word() {
        let live = hex(LIVE_INFO);
        let info = Info::decode(&live).unwrap();
        let p = encode_calibration_change(&info, CalWord::DLed2, ColorOrder::Rgb).unwrap();
        // Remap per the verifier: 0x60[44..48]→[2..6], [48..52]→[6..10], [52..56]→[10..14],
        // [40..44]→[14..18], [60..64]→[18..22]; [22..38] stay 0.
        assert_eq!(p[2..6], live[44..48]);
        assert_eq!(p[6..10], ColorOrder::Rgb.to_calibration().to_le_bytes());
        assert_eq!(p[10..14], live[52..56]);
        assert_eq!(p[14..18], live[40..44]);
        assert_eq!(p[18..22], live[60..64]);
        assert!(p[22..].iter().all(|&b| b == 0));
        // Round trip: a 0x60 that reflected this write decodes to the same five words.
        let mut after = live.clone();
        after[48..52].copy_from_slice(&p[6..10]);
        let c = Info::decode(&after).unwrap().calibration;
        assert_eq!(
            (c.d_led1, c.d_led2, c.mainboard, c.spare0, c.spare1),
            (
                info.calibration.d_led1,
                0x0000_0102,
                info.calibration.mainboard,
                info.calibration.spare0,
                0
            )
        );
        // A malformed word anywhere refuses the whole write.
        let mut bad = live.clone();
        bad[60] = 0x05;
        assert!(
            encode_calibration_change(
                &Info::decode(&bad).unwrap(),
                CalWord::DLed1,
                ColorOrder::Grb
            )
            .is_err()
        );
        // Mainboard and spare0 positions are only verified while they hold the same word.
        let mut odd = live.clone();
        odd[52..56].copy_from_slice(&ColorOrder::Rgb.to_calibration().to_le_bytes());
        let odd = Info::decode(&odd).unwrap();
        assert!(encode_calibration_change(&odd, CalWord::DLed2, ColorOrder::Grb).is_err());
    }

    #[test]
    fn calibration_write_is_an_explicit_action_only() {
        let mut d = driver();
        let c = d.build_controls();
        assert!(
            c.iter()
                .find(|c| c.id == "d_led1.order_write")
                .unwrap()
                .enabled
        );
        // No other control ever plans a 0x33.
        let mut packets = d.plan("d_led1.order", &Value::Index(0)).unwrap();
        packets.extend(
            d.plan("d_led1.mode", &mode_index(Zone::DLed1, Mode::Direct))
                .unwrap(),
        );
        assert!(packets.iter().all(|p| p[1] != 0x33));
    }

    #[test]
    fn the_page_names_the_order_the_boards_own_effects_use() {
        let mut d = driver();
        for (word, name) in [
            (ColorOrder::Rgb.to_calibration(), "RGB"),
            (0, "no set order"),
            (0x05, "no set order"),
        ] {
            // as write_order_unchecked leaves it after its last read
            d.info.as_mut().unwrap().calibration.d_led1 = word;
            let help = |id: &str| {
                let c = d.build_controls().into_iter().find(|c| c.id == id);
                c.unwrap().help.unwrap()
            };
            let want = |name: &str| format!("The board's own effects use {name} now.");
            assert_eq!(help("d_led1.order_write"), want(name));
            assert_eq!(help("d_led2.order_write"), want("GRB"), "its own word");
        }
    }

    #[test]
    fn identical_effects_are_not_rewritten() {
        let mut d = driver();
        let mode = mode_index(Zone::LedC2, Mode::Effect(EffectKind::Static));
        assert_eq!(d.plan("led_c2.mode", &mode).unwrap().len(), 2);
        assert_eq!(
            d.plan("led_c2.color", &Value::Color([255, 255, 255]))
                .unwrap(),
            Vec::<Packet>::new()
        );
        assert_eq!(
            d.plan("led_c2.color", &Value::Color([255, 0, 0])).unwrap()[1],
            apply(0x10)
        );
    }

    #[test]
    fn leaving_the_ruler_rewrites_an_unchanged_effect() {
        let mut d = driver();
        let stat = mode_index(Zone::DLed2, Mode::Effect(EffectKind::Static));
        let p = d.plan("d_led2.mode", &stat).unwrap();
        let effect = p[1];
        d.plan("d_led2.ruler", &Value::Bool(true)).unwrap();
        // The effect itself didn't change, but the slot must show again.
        let p = d.plan("d_led2.ruler", &Value::Bool(false)).unwrap();
        assert_eq!(p, vec![direct_mode(false, false), effect, apply(0x40)]);
    }

    #[test]
    fn choosing_the_same_effect_keeps_the_palette_and_a_scene_sets_its_own() {
        let mut d = driver();
        let pulse = mode_index(Zone::LedC1, Mode::Effect(EffectKind::Pulse));
        d.plan("led_c1.mode", &pulse).unwrap();
        d.plan("led_c1.colors", &Value::Number(3.0)).unwrap();
        assert!(d.plan("led_c1.mode", &pulse).unwrap().is_empty());
        assert_eq!(d.zones[0].e.colors, 3);
        for (scene, colors) in [
            (Scene::TwoColour([1, 1, 1], [2, 2, 2]), 0),
            (Scene::Rainbow, 7),
        ] {
            let mut changes = scene_plan(&scene, &d.headers, [255; 5]).changes;
            changes.retain(|(id, _)| id.starts_with("led_c1."));
            let (mode, rest) = changes.split_first().unwrap();
            d.plan(&mode.0, &mode.1).unwrap();
            d.plan("led_c1.colors", &Value::Number(3.0)).unwrap();
            for (id, v) in std::iter::once(mode).chain(rest) {
                d.plan(id, v).unwrap();
            }
            assert_eq!(d.zones[0].e.colors, colors, "{scene:?}");
        }
    }

    #[test]
    fn a_lowered_led_count_keeps_the_painted_colours_for_later() {
        let mut d = driver();
        let count = |d: &mut Fusion2, n| {
            d.plan("d_led1.leds", &Value::LedCount(n)).unwrap();
        };
        count(&mut d, 4);
        let painted = [1, 2, 3, 4].map(|n| Some([n; 3]));
        for (i, c) in painted.iter().enumerate() {
            d.plan("d_led1.leds", &Value::LedColor(i, c.unwrap()))
                .unwrap();
        }
        count(&mut d, 3);
        count(&mut d, 1);
        assert_eq!(d.headers[0].leds, painted[..1]);
        count(&mut d, 2);
        assert_eq!(d.headers[0].leds, painted[..2]);
        d.plan("d_led1.leds", &Value::LedColor(1, [9; 3])).unwrap();
        count(&mut d, 5);
        let want = [painted[0], Some([9; 3]), painted[2], painted[3], None];
        assert_eq!(d.headers[0].leds, want);
    }

    #[test]
    fn two_equal_answers_of_the_colour_test_are_refused() {
        let mut d = driver();
        d.plan("d_led1.order_test", &Value::Bool(true)).unwrap();
        d.plan("d_led1.seen_red", &Value::Index(1)).unwrap();
        let e = d.plan("d_led1.seen_green", &Value::Index(1)).unwrap_err();
        assert!(e.to_string().starts_with("the two LEDs can't both"), "{e}");
        assert_eq!(d.headers[0].seen, [Some(Channel::Red), None]);
        d.plan("d_led1.seen_red", &Value::Index(2)).unwrap();
        d.plan("d_led1.seen_green", &Value::Index(1)).unwrap();
        assert_eq!(d.headers[0].order, Some(ColorOrder::Grb));
        assert!(!d.headers[0].order_test);
    }

    #[test]
    fn choosing_an_effect_ends_the_ruler_and_the_colour_test() {
        for overlay in ["d_led2.ruler", "d_led2.order_test"] {
            let mut d = driver();
            let stat = mode_index(Zone::DLed2, Mode::Effect(EffectKind::Static));
            let effect = d.plan("d_led2.mode", &stat).unwrap()[1];
            d.plan(overlay, &Value::Bool(true)).unwrap();
            // also when it's the effect from before
            let p = d.plan("d_led2.mode", &stat).unwrap();
            assert_eq!(p, vec![direct_mode(false, false), effect, apply(0x40)]);
            assert!(!d.headers[1].ruler && !d.headers[1].order_test);
        }
    }

    #[test]
    fn reset_empties_every_slot_and_forgets_modes() {
        let mut d = driver();
        let stat = mode_index(Zone::LedC1, Mode::Effect(EffectKind::Static));
        d.plan("led_c1.mode", &stat).unwrap();
        d.plan("d_led1.ruler", &Value::Bool(true)).unwrap();
        d.plan("d_led2.order_test", &Value::Bool(true)).unwrap();
        let p = d.plan("reset", &Value::Trigger).unwrap();
        assert!(
            !d.headers[0].ruler && !d.headers[1].order_test,
            "Reset ends ruler and test"
        );
        assert_eq!(p.len(), 17);
        expect(&p[0], "cc 32 00"); // per-LED mode off on both headers
        expect(&p[1], "cc 20");
        expect(&p[2], "cc 28 01");
        expect(&p[15], "cc 27");
        expect(&p[16], "cc 28 80");
        assert_eq!(d.direct, [Some(false); 2]);
        assert!(
            d.zones
                .iter()
                .all(|z| z.mode == Mode::Unchanged && z.sent.is_none())
        );
        // The next effect is written even if it matches the one before the reset.
        assert_eq!(d.plan("led_c1.mode", &stat).unwrap().len(), 2);
    }

    /// What `accent-slots.py full` sent on the real board on 2026-12-30, up to its green: the one
    /// sequence that freed a stuck accent, whose effect came right after it (#292).
    const RESET: [&str; 17] = [
        "cc 32", "cc 20", "cc 28 01", "cc 21", "cc 28 02", "cc 22", "cc 28 04", "cc 23",
        "cc 28 08", "cc 24", "cc 28 10", "cc 25", "cc 28 20", "cc 26", "cc 28 40", "cc 27",
        "cc 28 80",
    ];

    /// Whether `sent` starts with the reset and the accent's effect with its apply, with no other
    /// reset after them. Without a reset: false.
    fn freed_accent(sent: &[Packet]) -> bool {
        let clear = |p: &&Packet| (0x20..0x28).contains(&p[1]) && p[11] == 0;
        let clears = sent.iter().filter(clear).count();
        if clears == 0 {
            return false;
        }
        assert_eq!(clears, 8, "one reset");
        for (p, want) in sent.iter().zip(RESET) {
            expect(p, want);
        }
        assert_eq!((sent[17][1], sent[17][11] != 0), (0x22, true));
        assert_eq!(sent[18], apply(Zone::ChipsetAccent.mask()));
        true
    }

    /// The packets `d` sends for `changes`, in one batch or one by one.
    fn sent_for(
        (d, sim): &mut (Fusion2, std::sync::Arc<std::sync::Mutex<SimState>>),
        changes: &[(&str, Value)],
        batch: bool,
    ) -> Vec<Packet> {
        sim.lock().unwrap().log.clear();
        let owned = |(id, v): &(&str, Value)| (id.to_string(), v.clone());
        match batch {
            true => {
                let changes: Vec<_> = changes.iter().map(owned).collect();
                d.apply_scene(&changes).unwrap()
            }
            false => changes.iter().for_each(|(id, v)| d.set(id, v).unwrap()),
        }
        for zone in Zone::ALL {
            shows(d, &sim.lock().unwrap(), zone).unwrap();
        }
        sim.lock().unwrap().log.clone()
    }

    fn accent(kind: EffectKind) -> (&'static str, Value) {
        let zone = Zone::ChipsetAccent;
        ("accent.mode", mode_index(zone, Mode::Effect(kind)))
    }

    #[test]
    fn the_accents_first_effect_goes_out_right_after_a_whole_reset() {
        let mut board = sim_board(24, &[]);
        let stat = |z| mode_index(z, Mode::Effect(EffectKind::Static));
        let cooler = [("d_led2.mode", stat(Zone::DLed2))];
        assert!(!freed_accent(&sent_for(&mut board, &cooler, false)));
        // refused without a mode: nothing is sent, and the accent still has to be freed
        let dim = Value::Number(9.0);
        board.0.set("accent.brightness", &dim).unwrap_err();
        let first = sent_for(&mut board, &[accent(EffectKind::Static)], false);
        assert!(freed_accent(&first));
        assert_eq!(first.len(), 17 + 2 + 2, "the reset, the accent, the cooler");
        expect(
            &first[17],
            "cc 22 04 00 00 00 00 00 00 00 00 01 ff 00 ff ff ff",
        );
        let red = [("accent.color", Value::Color([255, 0, 0]))];
        assert_eq!(sent_for(&mut board, &red, false).len(), 2, "only once");
        board.0.set("reset", &Value::Trigger).unwrap();
        let again = sent_for(&mut board, &[accent(EffectKind::Static)], false);
        assert_eq!(again.len(), 2, "free since the first one");
        // the page's reset alone doesn't count: another zone may be written right after it
        let mut board = sim_board(24, &[]);
        board.0.set("reset", &Value::Trigger).unwrap();
        let c1 = [("led_c1.mode", stat(Zone::LedC1))];
        assert_eq!(sent_for(&mut board, &c1, false).len(), 2);
        let first = sent_for(&mut board, &[accent(EffectKind::Static)], false);
        assert!(freed_accent(&first));
    }

    #[test]
    fn what_the_reset_for_the_accent_took_from_other_zones_comes_back_once() {
        let stat = |z| mode_index(z, Mode::Effect(EffectKind::Static));
        let others = [
            ("led_c1.mode", stat(Zone::LedC1)),
            ("d_led1.mode", mode_index(Zone::DLed1, Mode::Direct)),
            ("d_led2.mode", stat(Zone::DLed2)),
            ("d_led2.color", Value::Color([255, 0, 0])),
        ];
        let green = [
            accent(EffectKind::Static),
            ("accent.color", Value::Color([0, 255, 0])),
        ];
        let once = |sent: &[Packet]| {
            assert!(freed_accent(sent));
            let count = |cmd| sent[17..].iter().filter(|p| p[1] == cmd).count();
            let effects = [0x20, 0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27].map(count);
            assert_eq!(effects, [0, 1, 1, 0, 0, 0, 1, 0], "LED_C1, accent, D_LED2");
            assert_eq!(count(0x32), 1, "D_LED1 back in per-LED mode");
            assert_eq!(count(0x58), 2, "a frame for 24 LEDs");
        };
        // set before: written back after the accent
        let mut board = sim_board(24, &others);
        let paint = Value::LedColor(3, [1, 2, 3]);
        board.0.set("d_led1.leds", &paint).unwrap();
        once(&sent_for(&mut board, &green, true));
        // in one batch, before the accent and after it
        once(&sent_for(
            &mut sim_board(24, &[]),
            &[&others[..], &green].concat(),
            true,
        ));
        once(&sent_for(
            &mut sim_board(24, &[]),
            &[&green[..], &others].concat(),
            true,
        ));
        // a zone the app doesn't know gets nothing
        let sent = sent_for(&mut sim_board(24, &[]), &green, true);
        // and this is, byte by byte, all that `full` sent
        let green = [
            "cc 22 04 00 00 00 00 00 00 00 00 01 ff 00 00 ff",
            "cc 28 04",
        ];
        assert_eq!(sent.len(), 17 + 2);
        for (p, want) in sent.iter().zip(RESET.iter().chain(&green)) {
            expect(p, want);
        }
        // a scene, whose LED_C1 comes before the accent
        let mut board = sim_board(24, &[]);
        let scene = board.0.scene(&Scene::Static([1, 2, 3])).changes;
        let scene: Vec<_> = scene.iter().map(|(id, v)| (&**id, v.clone())).collect();
        let sent = sent_for(&mut board, &scene, true);
        assert!(freed_accent(&sent));
        assert_eq!(sent.len(), 17 + 2 * Zone::ALL.len());
    }

    #[test]
    fn a_first_accent_change_that_fails_at_any_frame_sends_the_whole_reset_again() {
        let cooler = ("d_led2.mode", mode_index(Zone::DLed2, Mode::Direct));
        let change = [accent(EffectKind::Static)];
        let frames = sent_for(
            &mut sim_board(24, std::slice::from_ref(&cooler)),
            &change,
            false,
        )
        .len();
        assert!(frames > 17 + 2 + 1, "{frames}");
        for k in 0..frames {
            let mut board = sim_board(24, std::slice::from_ref(&cooler));
            board.1.lock().unwrap().fail_at = Some(k);
            board.0.set(change[0].0, &change[0].1).unwrap_err();
            let sim = Box::new(Sim(board.1.clone()));
            board.0.attach(sim, Settings::new).unwrap(); // back again
            // sent_for checks that every zone shows its state, the cooler too
            assert!(
                freed_accent(&sent_for(&mut board, &change, false)),
                "frame {k}"
            );
        }
    }

    #[test]
    fn a_sleep_between_the_packets_of_the_reset_sends_it_again() {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static SLEPT: AtomicU64 = AtomicU64::new(0);
        for batch in [false, true] {
            SLEPT.store(0, Relaxed);
            let mut board = sim_board(24, &[]);
            board.0.asleep = || Duration::from_secs(SLEPT.load(Relaxed));
            board.0.sleep = |_| SLEPT.store(60, Relaxed); // the PC, in the wait after `cc 32`
            let mut frees = |kind| freed_accent(&sent_for(&mut board, &[accent(kind)], batch));
            assert!(frees(EffectKind::Static));
            assert!(frees(EffectKind::Off), "slept, batch: {batch}");
            assert!(!frees(EffectKind::Static), "not since, batch: {batch}");
        }
    }

    #[test]
    fn the_accent_is_freed_once_per_start_or_sleep_of_the_pc_not_of_the_app() {
        let dir = std::env::temp_dir().join(format!("rgbgui-test-accent-{}", std::process::id()));
        let file = dir.join("rgbgui/accent-freed");
        let start = |asleep| {
            let mut board = sim_board(24, &[]);
            board.0.freed_file = Some(file.clone());
            board.0.asleep = asleep;
            board
        };
        let frees =
            |board: &mut (Fusion2, _), kind| freed_accent(&sent_for(board, &[accent(kind)], false));
        let none: fn() -> Duration = || Duration::ZERO;
        let minute: fn() -> Duration = || Duration::from_secs(60);
        use EffectKind::{Off, Static};
        assert!(frees(&mut start(none), Static), "the first start");
        let mut app = start(none);
        assert!(!frees(&mut app, Static), "the app's next start");
        app.0.asleep = minute;
        assert!(frees(&mut app, Off), "the PC slept while the app ran");
        assert!(!frees(&mut start(minute), Static), "and the next start");
        app.0.asleep = || Duration::from_secs(120);
        app.0.forget_hardware_state(); // as before a restore
        assert!(frees(&mut app, Off), "another sleep");
        app.0.forget_hardware_state();
        assert!(!frees(&mut app, Off), "a restore with no sleep before it");
        // a failed send: the board may have lost power
        let sent = app.1.lock().unwrap().sent;
        app.1.lock().unwrap().fail_at = Some(sent);
        let (id, v) = accent(Static);
        app.0.set(id, &v).unwrap_err();
        assert!(!file.exists());
        for text in ["", "x", "0", "another-boot 0", &format!("{} x", boot_id())] {
            fs::write(&file, text).unwrap();
            assert!(frees(&mut start(none), Static), "{text:?}");
        }
        // no folder to write to: once per session
        fs::remove_dir_all(&dir).unwrap();
        fs::write(&dir, "").unwrap();
        let mut app = start(none);
        assert!(frees(&mut app, Static));
        assert!(!frees(&mut app, Off));
        fs::remove_file(&dir).unwrap();
    }

    /// The controller may have lost its power then, and with it the accent's reset (#1109).
    #[test]
    fn a_controller_that_drops_off_while_it_opens_takes_the_accents_note_with_it() {
        let dir = std::env::temp_dir().join(format!("rgbgui-test-note-{}", std::process::id()));
        let file = dir.join("rgbgui/accent-freed");
        for (error, kept) in [
            (libc::ENODEV, false),
            // it's still there: another reset would only make every light blink
            (libc::EPIPE, true),
        ] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, format!("{} 0", boot_id())).unwrap();
            let mut d = driver();
            d.freed_file = Some(file.clone());
            d.asleep = || Duration::ZERO;
            assert!(d.accent_freed());
            let (io, _) = answers(vec![Err(io::Error::from_raw_os_error(error))]);
            let e = d.attach(io, Settings::new).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(error));
            assert_eq!((file.exists(), d.accent_freed()), (kept, kept), "{error}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Stands in for the hidraw node: replies with the live 0x60 block, optionally short,
    /// and can fail every send like an unplugged device.
    /// Always replies with the live `0x60` block, so a `0x33` never shows in the read-back.
    struct FakeIo {
        reply_len: usize,
        /// Fails every send of this command, like an unplug mid-way.
        fail_cmd: Option<u8>,
        gone: bool,
    }

    impl FakeIo {
        fn ok() -> Box<Self> {
            Box::new(Self {
                reply_len: 64,
                fail_cmd: None,
                gone: false,
            })
        }
    }

    impl FeatureIo for FakeIo {
        fn gone(&self) -> bool {
            self.gone
        }
        fn send_feature(&self, report: &[u8]) -> io::Result<()> {
            if self.fail_cmd == Some(report[1]) {
                Err(io::Error::new(io::ErrorKind::NotFound, "unplugged"))
            } else {
                Ok(())
            }
        }
        fn get_feature(&self, buf: &mut [u8]) -> io::Result<usize> {
            let live = hex(LIVE_INFO);
            buf[..self.reply_len].copy_from_slice(&live[..self.reply_len]);
            buf[self.reply_len..].fill(0);
            Ok(self.reply_len)
        }
    }

    #[test]
    fn read_info_decodes_only_the_returned_bytes() {
        assert!(
            read_info(&FakeIo {
                reply_len: 40,
                ..*FakeIo::ok()
            })
            .is_err()
        );
        assert!(read_info(&*FakeIo::ok()).is_ok());
    }

    /// Gives these answers one after the other, then the live one; records what is sent.
    struct Answers {
        next: std::sync::Mutex<std::collections::VecDeque<io::Result<Vec<u8>>>>,
        log: Log,
    }

    impl FeatureIo for Answers {
        fn send_feature(&self, report: &[u8]) -> io::Result<()> {
            self.log.send_feature(report)
        }
        fn get_feature(&self, buf: &mut [u8]) -> io::Result<usize> {
            let next = self.next.lock().unwrap().pop_front();
            let answer = next.unwrap_or_else(|| Ok(hex(LIVE_INFO)))?;
            buf[..answer.len()].copy_from_slice(&answer);
            Ok(answer.len())
        }
    }

    fn answers(next: Vec<io::Result<Vec<u8>>>) -> (Box<Answers>, Log) {
        let (next, log) = (std::sync::Mutex::new(next.into()), Log::default());
        let io = Answers {
            next,
            log: log.clone(),
        };
        (Box::new(io), log)
    }

    /// The live answer with `bytes` from `at` on.
    fn answer_with(at: usize, bytes: &[u8]) -> Vec<u8> {
        let mut info = hex(LIVE_INFO);
        info[at..at + bytes.len()].copy_from_slice(bytes);
        info
    }

    #[test]
    fn two_different_answers_are_refused() {
        let live = || Ok(hex(LIVE_INFO));
        let wrong = [
            ("a length", answer_with(8, &[0x21])),
            ("a flag", answer_with(11, &[1])),
            ("the name's end", answer_with(28, b"9")),
            ("the colour orders", answer_with(40, &[0; 16])),
        ];
        for (what, wrong) in wrong {
            for pair in [[Ok(wrong.clone()), live()], [live(), Ok(wrong.clone())]] {
                let e = read_info(&*answers(pair.into()).0).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{what}");
            }
            // the known rest: the same wrong answer twice
            let (io, _) = answers(vec![Ok(wrong.clone()), Ok(wrong.clone())]);
            assert_eq!(read_info(&*io).unwrap(), Info::decode(&wrong).unwrap());
        }
        // strip_detect isn't used, so it may differ
        assert!(read_info(&*answers(vec![Ok(answer_with(3, &[0]))]).0).is_ok());
    }

    #[test]
    fn one_failing_answer_of_two_fails_the_read() {
        let lost = || Err(io::Error::from_raw_os_error(libc::EPIPE));
        let live = || Ok(hex(LIVE_INFO));
        for pair in [vec![lost()], vec![live(), lost()]] {
            let e = read_info(&*answers(pair).0).unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::EPIPE));
        }
        let short = vec![live(), Ok(hex(LIVE_INFO)[..40].to_vec())];
        assert!(read_info(&*answers(short).0).is_err());
    }

    /// A `0x33` writes every word back, so zeros in one answer would erase the other headers'.
    #[test]
    fn a_colour_order_isnt_written_on_two_different_answers() {
        let mut d = driver();
        d.calibration_loaded = true;
        d.save_calibration = false;
        d.plan("d_led2.order", &Value::Index(0)).unwrap();
        let (io, log) = answers(vec![Ok(answer_with(40, &[0; 16]))]);
        d.dev = Some(io);
        assert!(d.set("d_led2.order_write", &Value::Trigger).is_err());
        let sent = log.0.lock().unwrap().clone();
        assert_eq!(
            sent,
            vec![query_info().to_vec(); 2],
            "only the two questions"
        );
    }

    #[test]
    fn a_colour_order_from_a_wrong_first_answer_isnt_taken() {
        let mut d = driver();
        d.save_calibration = false;
        d.headers[0].order = None;
        let rgb = ColorOrder::Rgb.to_calibration().to_le_bytes();
        let (io, _) = answers(vec![Ok(answer_with(44, &rgb))]);
        assert!(d.attach(io, Settings::new).is_err());
        assert_eq!(d.headers[0].order, None);
        d.attach(FakeIo::ok(), Settings::new).unwrap(); // the next read
        let live = Info::decode(&hex(LIVE_INFO)).unwrap().calibration.d_led1;
        assert_eq!(
            d.headers[0].order.map(ColorOrder::to_calibration),
            Some(live)
        );
    }

    fn shown_mode(d: &mut Fusion2, id: &str) -> Kind {
        let c = d.controls().unwrap();
        c.into_iter().find(|c| c.id == id).unwrap().kind
    }

    #[test]
    fn a_change_the_board_never_got_isnt_shown_as_done() {
        let mut d = driver();
        d.calibration_loaded = true;
        d.save_calibration = false;
        d.dev = Some(FakeIo::ok());
        d.set(
            "accent.mode",
            &mode_index(Zone::ChipsetAccent, Mode::Effect(EffectKind::Static)),
        )
        .unwrap();
        let before = shown_mode(&mut d, "accent.mode");
        d.dev = Some(Box::new(FakeIo {
            fail_cmd: Some(d.zones[zone_index(Zone::ChipsetAccent)].sent.unwrap()[1]),
            ..*FakeIo::ok()
        }));
        let off = mode_index(Zone::ChipsetAccent, Mode::Effect(EffectKind::Off));
        assert!(d.set("accent.mode", &off).is_err());
        d.attach(FakeIo::ok(), Settings::new).unwrap(); // back again
        assert_eq!(shown_mode(&mut d, "accent.mode"), before);
    }

    /// A repeat has nothing to send, so the driver asks for the info block: a lost controller
    /// answers nothing.
    #[test]
    fn a_repeated_change_on_a_lost_controller_isnt_reported_as_done() {
        for scene in [false, true] {
            let (mut d, log) = logged_driver();
            let changes = match scene {
                true => d.scene(&Scene::Static([1, 2, 3])).changes,
                false => vec![(
                    "accent.mode".to_string(),
                    mode_index(Zone::ChipsetAccent, Mode::Effect(EffectKind::Static)),
                )],
            };
            let run = |d: &mut Fusion2| match scene {
                true => d.apply_scene(&changes).map_err(|(i, _)| i),
                false => d.set(&changes[0].0, &changes[0].1).map_err(|_| 0),
            };
            run(&mut d).unwrap();
            log.0.lock().unwrap().clear();
            run(&mut d).unwrap();
            assert_eq!(
                *log.0.lock().unwrap(),
                vec![query_info().to_vec(); 2],
                "one read"
            );
            d.dev = Some(Box::new(FakeIo {
                fail_cmd: Some(query_info()[1]),
                ..*FakeIo::ok()
            }));
            assert_eq!(run(&mut d), Err(0), "scene: {scene}");
            log.0.lock().unwrap().clear();
            d.dev = Some(Box::new(log.clone())); // back again: now it is sent
            run(&mut d).unwrap();
            assert!(!last_effects(&log).is_empty(), "scene: {scene}");
        }
    }

    /// What each zone's lights show: a header in per-LED mode its `leds` first LEDs, any other
    /// zone its applied slot.
    fn lights(s: &SimState, leds: usize) -> Vec<(bool, Vec<u8>)> {
        let slot = |z: Zone| {
            (
                false,
                s.applied[z.slot() as usize].map_or(vec![], Vec::from),
            )
        };
        let zone = |z| match header_of(z) {
            Some(h) if s.mask & (1 << h as u8) != 0 => {
                (true, s.frames[h as usize][..leds * 3].to_vec())
            }
            _ => slot(z),
        };
        Zone::ALL.map(zone).to_vec()
    }

    /// A driver on a simulated board, after `setup`; each header has `leds` LEDs.
    fn sim_board(
        leds: usize,
        setup: &[(&str, Value)],
    ) -> (Fusion2, std::sync::Arc<std::sync::Mutex<SimState>>) {
        let sim = std::sync::Arc::new(std::sync::Mutex::new(SimState {
            mask: 0,
            lengths: [0; 3],
            staged: [None; 8],
            applied: [None; 8],
            frames: [vec![0xaa; 3072], vec![0xaa; 3072]],
            fail_at: None,
            sent: 0,
            log: Vec::new(),
        }));
        let mut d = Fusion2::new(None);
        d.save_calibration = false;
        d.sleep = |_| {};
        let count = |h: &str| (format!("{h}.leds.count"), leds.to_string());
        let saved = [count("d_led1"), count("d_led2")].into();
        d.attach(Box::new(Sim(sim.clone())), || saved).unwrap();
        for (id, v) in setup {
            d.set(id, v).unwrap();
        }
        sim.lock().unwrap().sent = 0;
        (d, sim)
    }

    /// `cc 34` carries every header's length: what another program set meanwhile stays, except on
    /// the headers this app shows (#1109).
    #[test]
    fn a_length_packet_keeps_what_another_program_set() {
        let stat = |z| mode_index(z, Mode::Effect(EffectKind::Static));
        let lengths = |sent: &[Packet]| -> Vec<Vec<u8>> {
            let p = sent.iter().filter(|p| p[1] == CMD_LENGTHS);
            p.map(|p| p[2..5].to_vec()).collect()
        };
        for batch in [false, true] {
            let mut board = sim_board(100, &[("d_led1.mode", stat(Zone::DLed1))]);
            assert_eq!(board.1.lock().unwrap().lengths, [0x02, 0, 0]);
            // D_LED2 to 512, and headers this board doesn't have
            board.1.lock().unwrap().lengths = [0x32, 0x14, 0x0f];
            let shorter = [("d_led1.leds", Value::LedCount(40))];
            let sent = sent_for(&mut board, &shorter, batch);
            assert_eq!(lengths(&sent), [[0x31, 0x14, 0x0f]], "batch: {batch}");
            // now D_LED2 is shown too: its length is ours, the rest still isn't
            let sent = sent_for(&mut board, &[("d_led2.mode", stat(Zone::DLed2))], batch);
            assert_eq!(lengths(&sent), [[0x21, 0x14, 0x0f]], "batch: {batch}");
            // a length of ours that another program changed goes back with the next packet
            board.1.lock().unwrap().lengths = [0x44, 0, 0];
            let longer = [("d_led1.leds", Value::LedCount(300))];
            let sent = sent_for(&mut board, &longer, batch);
            assert_eq!(lengths(&sent), [[0x23, 0, 0]], "batch: {batch}");
        }
        // both headers in one batch: no packet puts back what was read before, also if the batch
        // stops halfway
        let both = [Zone::DLed1, Zone::DLed2]
            .map(|z| (format!("{}.mode", ZONE_KEYS[zone_index(z)]), stat(z)));
        for fail_at in [None, Some(1), Some(2), Some(3), Some(4)] {
            let (mut d, sim) = sim_board(100, &[]);
            sim.lock().unwrap().lengths = [0x44, 0x01, 0];
            sim.lock().unwrap().fail_at = fail_at;
            assert_eq!(d.apply_scene(&both).is_ok(), fail_at.is_none());
            for sent in lengths(&sim.lock().unwrap().log) {
                assert_eq!(sent, [0x22, 0x01, 0], "{fail_at:?}");
            }
        }
    }

    /// Another program can send its lengths between the two answers: that's no reason to fail, but
    /// a controller that goes on like this, or that is gone, gets no length.
    #[test]
    fn two_different_answers_before_a_length_are_asked_for_once_more() {
        let other = |b| Ok(answer_with(8, &[b]));
        let lost = || Err(io::Error::from_raw_os_error(libc::EPIPE));
        for batch in [false, true] {
            for (next, works) in [
                (
                    vec![other(0x20), other(0x40), other(0x40), other(0x40)],
                    true,
                ),
                (
                    vec![other(0x20), other(0x40), other(0x20), other(0x40)],
                    false,
                ),
                (vec![lost()], false),
            ] {
                let mut d = driver();
                d.calibration_loaded = true;
                d.save_calibration = false;
                d.sleep = |_| {};
                d.zones[zone_index(Zone::DLed1)].mode = Mode::Effect(EffectKind::Static);
                let (io, log) = answers(next);
                d.dev = Some(io);
                let (id, count) = ("d_led1.leds", Value::LedCount(100));
                let done = match batch {
                    true => d.apply_scene(&[(id.into(), count)]).is_ok(),
                    false => d.set(id, &count).is_ok(),
                };
                assert_eq!((done, d.dev.is_some()), (works, works), "batch: {batch}");
                let sent = log.0.lock().unwrap();
                let lengths = sent
                    .iter()
                    .find(|p| p[1] != CMD_INFO)
                    .map(|p| p[1..5].to_vec());
                assert_eq!(lengths, works.then(|| vec![CMD_LENGTHS, 0x42, 0, 0]));
            }
        }
    }

    /// An earlier run may have painted the strip up to the length class it left on the controller:
    /// the first frame darkens all of that, also with a lower count (#1138).
    #[test]
    fn the_first_frame_after_a_start_darkens_the_old_length() {
        let ruler = ("d_led1.ruler", Value::Bool(true));
        let per_led = ("d_led1.mode", mode_index(Zone::DLed1, Mode::Direct));
        let stat = |z| mode_index(z, Mode::Effect(EffectKind::Static));
        let first = ("d_led1.mode", stat(Zone::DLed1));
        let other = ("d_led2.mode", stat(Zone::DLed2));
        for steps in [
            vec![&ruler],
            vec![&per_led],
            vec![&first, &per_led],
            vec![&other, &per_led],
        ] {
            for fail_at in (0..12).map(Some).chain([None]) {
                let (mut d, sim) = sim_board(20, &[]);
                sim.lock().unwrap().lengths = [0x01, 0, 0]; // 64 LEDs
                let saved = [("d_led1.leds.count".to_string(), "20".to_string())].into();
                d.attach(Box::new(Sim(sim.clone())), || saved).unwrap();
                sim.lock().unwrap().fail_at = fail_at;
                for (id, value) in &steps {
                    if d.set(id, value).is_err() {
                        d.attach(Box::new(Sim(sim.clone())), Settings::new).unwrap();
                        d.set(id, value).unwrap();
                    }
                }
                let s = sim.lock().unwrap();
                let past = &s.frames[0][20 * 3..64 * 3];
                assert!(
                    past.iter().all(|b| *b == 0),
                    "{steps:?}, failed at {fail_at:?}"
                );
                assert_eq!(s.lengths, [0, 0, 0]);
            }
        }
    }

    /// An effect lights the strip up to the length class: after a longer one in between, the first
    /// frame darkens all of that (#1138).
    #[test]
    fn the_first_frame_after_an_effect_darkens_its_longest_length() {
        let per_led = ("d_led1.mode", mode_index(Zone::DLed1, Mode::Direct));
        let effect = mode_index(Zone::DLed1, Mode::Effect(EffectKind::Static));
        let effect = ("d_led1.mode", effect);
        let count = |n| ("d_led1.leds", Value::LedCount(n));
        for last in [("d_led1.ruler", Value::Bool(true)), per_led.clone()] {
            for (first, steps, lit) in [
                (20, vec![effect.clone(), count(60), count(20)], 64),
                (100, vec![per_led.clone(), effect.clone(), count(20)], 256),
            ] {
                let (mut d, sim) = sim_board(first, &steps);
                d.set(last.0, &last.1).unwrap();
                let s = sim.lock().unwrap();
                let past = &s.frames[0][20 * 3..lit * 3];
                assert!(past.iter().all(|b| *b == 0), "{first} LEDs, {last:?}");
                assert_eq!(s.lengths, [0, 0, 0]);
            }
        }
    }

    /// A part of a longer frame may be on the strip when its change fails: the old, shorter
    /// count again still darkens what lies past it.
    #[test]
    fn after_a_failed_longer_count_the_old_one_leaves_nothing_lit_past_it() {
        for (few, many) in [(10, 200), (100, 300)] {
            let start = || sim_board(few, &[("d_led1.ruler", Value::Bool(true))]);
            let longer = Value::LedCount(many);
            let (mut d, sim) = start();
            d.set("d_led1.leds", &longer).unwrap();
            let frames = sim.lock().unwrap().sent;
            assert!(frames > 3, "{frames}");
            for k in 0..frames {
                let (mut d, sim) = start();
                sim.lock().unwrap().fail_at = Some(k);
                d.set("d_led1.leds", &longer).unwrap_err();
                d.attach(Box::new(Sim(sim.clone())), Settings::new).unwrap();
                d.set("d_led1.leds", &Value::LedCount(few)).unwrap();
                // 0xaa: never written
                let past = &sim.lock().unwrap().frames[0][few * 3..];
                let lit = past.iter().filter(|b| ![0, 0xaa].contains(*b)).count();
                assert_eq!(lit, 0, "{few} to {many} LEDs, failed at frame {k}");
            }
        }
    }

    /// The same for a scene: the page shows the changes before the failed one, and the scene
    /// again or the one before it is sent in full.
    #[test]
    fn after_a_scene_failed_at_any_frame_both_scenes_are_sent_again() {
        scene_failing_at_any_frame(false);
    }

    #[test]
    fn after_a_scene_with_the_accents_reset_failed_at_any_frame_both_are_sent_again() {
        scene_failing_at_any_frame(true);
    }

    fn scene_failing_at_any_frame(reset: bool) {
        let old = Scene::Static([1, 2, 3]);
        let start = || {
            let (mut d, sim) = sim_board(100, &[("d_led1.ruler", Value::Bool(true))]);
            d.apply_scene(&d.scene(&old).changes).unwrap();
            d.set("d_led2.mode", &mode_index(Zone::DLed2, Mode::Direct))
                .unwrap();
            sim.lock().unwrap().sent = 0;
            if reset {
                d.freed = None;
            }
            (d, sim)
        };
        let new = Scene::TwoColour([255, 0, 0], [0, 0, 255]);
        let (mut d, sim) = start();
        let changes = d.scene(&new).changes;
        d.apply_scene(&changes).unwrap();
        let frames = sim.lock().unwrap().sent;
        assert!(frames > if reset { 17 + 9 } else { 10 }, "{frames}");
        for (k, next) in (0..frames).flat_map(|k| [(k, new), (k, old)]) {
            let (mut want, want_sim) = start();
            want.apply_scene(&want.scene(&next).changes).unwrap();
            let (mut d, sim) = start();
            sim.lock().unwrap().fail_at = Some(k);
            let (i, _) = d.apply_scene(&changes).unwrap_err();
            let (mut one, _) = start();
            for (id, v) in &changes[..i] {
                one.set(id, v).unwrap();
            }
            assert_eq!(page(&d), page(&one), "frame {k}, change {i}");
            d.attach(Box::new(Sim(sim.clone())), Settings::new).unwrap();
            d.apply_scene(&d.scene(&next).changes).unwrap();
            let s = sim.lock().unwrap();
            assert_eq!(
                lights(&s, 100),
                lights(&want_sim.lock().unwrap(), 100),
                "frame {k}, then {next:?}"
            );
        }
    }

    /// #343: a part of a failed change may have reached the board, so the same change again and
    /// the old look again are both really sent, whichever frame of the change failed.
    #[test]
    fn after_a_failure_at_any_frame_the_change_and_the_old_look_are_sent_again() {
        const LEDS: usize = 100;
        let effect = |z, k| mode_index(z, Mode::Effect(k));
        let accent = |k| ("accent.mode", effect(Zone::ChipsetAccent, k));
        let d1 = |k| ("d_led1.mode", effect(Zone::DLed1, k));
        let d2 = |k| ("d_led2.mode", effect(Zone::DLed2, k));
        let per_led1 = ("d_led1.mode", mode_index(Zone::DLed1, Mode::Direct));
        let per_led2 = ("d_led2.mode", mode_index(Zone::DLed2, Mode::Direct));
        let on = |id| (id, Value::Bool(true));
        let off = |id| (id, Value::Bool(false));
        use EffectKind::{Off, Pulse, Static};
        type Change = (&'static str, Value);
        // what is set first, the change that fails, and what chooses the old look again
        let cases: Vec<(Vec<Change>, Change, Option<Change>)> = vec![
            (vec![accent(Static)], accent(Off), Some(accent(Static))),
            (vec![accent(Static)], accent(Pulse), Some(accent(Static))),
            (
                vec![accent(Static), ("accent.color", Value::Color([1, 2, 3]))],
                ("accent.color", Value::Color([9, 9, 9])),
                Some(("accent.color", Value::Color([1, 2, 3]))),
            ),
            (
                vec![accent(Static)],
                ("accent.white_balance", Value::Index(3)),
                Some(("accent.white_balance", Value::Index(0))),
            ),
            (vec![d2(Static)], per_led2.clone(), Some(d2(Static))),
            (vec![per_led2.clone()], d2(Static), Some(per_led2.clone())),
            (
                vec![per_led1.clone(), per_led2.clone()],
                d2(Static),
                Some(per_led2.clone()),
            ),
            (
                vec![d1(Static), d2(Static)],
                per_led2.clone(),
                Some(d2(Static)),
            ),
            (
                vec![per_led2.clone(), ("d_led2.order", Value::Index(0))],
                ("d_led2.order", Value::Index(1)),
                Some(("d_led2.order", Value::Index(0))),
            ),
            (
                vec![per_led2.clone()],
                ("d_led2.leds", Value::LedCount(300)),
                Some(("d_led2.leds", Value::LedCount(LEDS))),
            ),
            // a header that has no effect chosen
            (vec![], on("d_led1.ruler"), Some(off("d_led1.ruler"))),
            (
                vec![on("d_led1.ruler")],
                off("d_led1.ruler"),
                Some(on("d_led1.ruler")),
            ),
            (
                vec![],
                on("d_led2.order_test"),
                Some(off("d_led2.order_test")),
            ),
            (
                vec![on("d_led2.order_test")],
                off("d_led2.order_test"),
                Some(on("d_led2.order_test")),
            ),
            (
                vec![accent(Static), per_led1],
                ("reset", Value::Trigger),
                None,
            ),
        ];
        for (n, (setup, change, old)) in cases.into_iter().enumerate() {
            let start = || sim_board(LEDS, &setup);
            let (mut d, sim) = start();
            let old_look = lights(&sim.lock().unwrap(), LEDS);
            d.set(change.0, &change.1).unwrap();
            let new_look = lights(&sim.lock().unwrap(), LEDS);
            let frames = sim.lock().unwrap().sent;
            assert!(frames > 0, "case {n} sends something");
            let again = [(Some(&change), &new_look), (old.as_ref(), &old_look)];
            for (k, (next, look)) in (0..frames).flat_map(|k| again.map(|a| (k, a))) {
                let Some((id, value)) = next else { continue };
                let (mut d, sim) = start();
                let before = page(&d);
                sim.lock().unwrap().fail_at = Some(k);
                d.set(change.0, &change.1).unwrap_err();
                let at = format!(
                    "case {n}, {} failed at frame {k}, then {id} {value:?}",
                    change.0
                );
                match change.0 {
                    "reset" => assert!(d.zones.iter().all(|z| z.mode == Mode::Unchanged), "{at}"),
                    _ => assert_eq!(page(&d), before, "{at}"),
                }
                d.attach(Box::new(Sim(sim.clone())), Settings::new).unwrap();
                sim.lock().unwrap().log.clear();
                d.set(id, value).unwrap();
                let s = sim.lock().unwrap();
                assert!(!s.log.is_empty(), "{at}: nothing sent");
                assert_eq!(lights(&s, LEDS), *look, "{at}");
                for z in Zone::ALL {
                    shows(&d, &s, z).unwrap_or_else(|e| panic!("{at}: {e}"));
                }
            }
        }
    }

    /// #341: a refresh sends nothing, so it has to ask whether the controller is still there.
    #[test]
    fn a_refresh_notices_a_lost_controller_and_forgets_what_it_showed() {
        let (mut d, _) = logged_driver();
        let stat = mode_index(Zone::LedC1, Mode::Effect(EffectKind::Static));
        d.set("led_c1.mode", &stat).unwrap();
        d.controls().unwrap();
        d.dev = Some(Box::new(FakeIo {
            gone: true,
            ..*FakeIo::ok()
        }));
        assert_eq!(d.controls().unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(d.dev.is_none(), "closed");
        assert!(
            d.zones.iter().all(|z| z.sent.is_none()),
            "sent again next time"
        );
    }

    #[test]
    fn failed_send_forgets_state_but_keeps_painted_colours() {
        let mut d = driver();
        d.calibration_loaded = true;
        d.plan("d_led2.leds", &Value::LedCount(2)).unwrap();
        d.plan("d_led2.mode", &mode_index(Zone::DLed2, Mode::Direct))
            .unwrap();
        d.plan("d_led2.leds", &Value::LedColor(0, [10, 20, 30]))
            .unwrap();
        assert_eq!(d.direct, [Some(false), Some(true)]);
        d.dev = Some(Box::new(FakeIo {
            fail_cmd: Some(0x59),
            ..*FakeIo::ok()
        }));
        assert!(
            d.set("d_led2.leds", &Value::LedColor(1, [1, 2, 3]))
                .is_err()
        );
        assert!(
            d.dev.is_none(),
            "a failure drops the node so 0x60 is re-read"
        );
        assert_eq!(d.direct, [None; 2]);
        assert!(d.headers[1].last_frame.is_none());
        // Re-opening must not re-apply the saved calibration (here a different count), or the
        // painting would be reset to unknown LEDs.
        let saved: Settings = [("d_led2.leds.count".to_string(), "5".to_string())].into();
        d.attach(FakeIo::ok(), || saved).unwrap();
        assert_eq!(d.headers[1].leds, vec![Some([10, 20, 30]), Some([1, 2, 3])]);
    }

    #[test]
    fn failed_order_writes_forget_state_and_drop_the_node() {
        for (case, io) in [
            ("read-back mismatch", FakeIo::ok()),
            (
                "failing 0x33",
                Box::new(FakeIo {
                    fail_cmd: Some(0x33),
                    ..*FakeIo::ok()
                }),
            ),
            (
                "short 0x60",
                Box::new(FakeIo {
                    reply_len: 40,
                    ..*FakeIo::ok()
                }),
            ),
        ] {
            let mut d = driver();
            d.calibration_loaded = true;
            d.plan("d_led2.mode", &mode_index(Zone::DLed2, Mode::Direct))
                .unwrap();
            d.plan("d_led2.order", &Value::Index(0)).unwrap(); // RGB, differs from the stored GRB
            assert_eq!(d.direct, [Some(false), Some(true)]);
            d.dev = Some(io);
            assert!(
                d.set("d_led2.order_write", &Value::Trigger).is_err(),
                "{case}"
            );
            assert!(d.dev.is_none(), "{case}: node dropped");
            assert_eq!(d.direct, [None; 2], "{case}: state forgotten");
        }
    }

    #[test]
    fn an_edit_on_one_header_keeps_the_other_in_per_led_mode() {
        for (field, value) in [
            ("mode", mode_index(Zone::DLed1, Mode::Direct)),
            ("ruler", Value::Bool(true)),
            ("order_test", Value::Bool(true)),
        ] {
            let mut d = driver();
            d.plan("d_led1.leds", &Value::LedCount(3)).unwrap();
            d.plan(&format!("d_led1.{field}"), &value).unwrap();
            d.forget_hardware_state(); // as after a failed send
            let stat = mode_index(Zone::DLed2, Mode::Effect(EffectKind::Static));
            let p = d.plan("d_led2.mode", &stat).unwrap();
            assert_eq!(
                p[0],
                direct_mode(true, false),
                "{field}: D_LED1 stays per-LED"
            );
            let frame: Vec<_> = p.iter().filter(|p| p[1] == 0x58).collect();
            // Blanked up to the 32-LED length class, like entering per-LED mode: 19 + 13 LEDs.
            assert_eq!(
                frame.len(),
                2,
                "{field}: D_LED1's frame is re-sent, blanked"
            );
            assert_eq!((frame[0][4], frame[1][4]), (57, 39), "{field}");
            assert!(
                p.iter().any(|p| p[1] == 0x26),
                "{field}: D_LED2's effect is written"
            );
        }
    }

    #[test]
    fn sibling_resend_restores_its_length_class() {
        // D_LED1 calibrated at 100 LEDs while the controller holds the 32 class.
        let mut d = Fusion2::new(None);
        d.apply_settings(&[("d_led1.leds.count".to_string(), "100".to_string())].into());
        d.set_info(Info::decode(&hex(LIVE_INFO)).unwrap());
        d.zones[3].mode = Mode::Direct;
        let stat = mode_index(Zone::DLed2, Mode::Effect(EffectKind::Static));
        let p = d.plan("d_led2.mode", &stat).unwrap();
        let lengths = p.iter().position(|p| p[1] == 0x34).expect("cc 34 sent");
        let frame = p
            .iter()
            .position(|p| p[1] == 0x58)
            .expect("D_LED1 frame sent");
        let mask = p.iter().position(|p| p[1] == 0x32).expect("cc 32 sent");
        assert!(
            lengths < mask && mask < frame,
            "cc 34, then cc 32, then the frame"
        );
        expect(&p[lengths], "cc 34 02 00 00");
    }

    #[test]
    fn leaving_per_led_after_a_failure_rewrites_the_other_effect() {
        // D_LED1 leaves per-LED mode for Static, but that send fails (state forgotten).
        let mut d = driver();
        d.plan("d_led1.mode", &mode_index(Zone::DLed1, Mode::Direct))
            .unwrap();
        let stat1 = mode_index(Zone::DLed1, Mode::Effect(EffectKind::Static));
        d.plan("d_led1.mode", &stat1).unwrap();
        d.forget_hardware_state();
        // The next D_LED2 edit sends cc 32 00, which puts D_LED1 on its slot: rewrite it.
        let stat2 = mode_index(Zone::DLed2, Mode::Effect(EffectKind::Static));
        let p = d.plan("d_led2.mode", &stat2).unwrap();
        assert_eq!(p[0], direct_mode(false, false));
        let static1 = encode_effect(
            Zone::DLed1,
            &Effect {
                kind: EffectKind::Static,
                ..d.zones[3].e
            },
        );
        let at = p
            .iter()
            .position(|q| *q == static1)
            .expect("D_LED1's Static is rewritten");
        assert_eq!(p[at + 1], apply(0x20), "and applied right after");
        assert!(p.contains(&apply(0x40)));
    }

    #[test]
    fn sibling_effect_resend_restores_its_length_class() {
        // Saved D_LED1 at 100 LEDs; Static on D_LED1 fails on its 0x34, and the re-read 0x60
        // shows the 32 class again. The next D_LED2 edit must restore D_LED1's class too.
        let mut d = Fusion2::new(None);
        d.apply_settings(&[("d_led1.leds.count".to_string(), "100".to_string())].into());
        let fresh = Info::decode(&hex(LIVE_INFO)).unwrap();
        d.set_info(fresh.clone());
        let stat1 = mode_index(Zone::DLed1, Mode::Effect(EffectKind::Static));
        let p = d.plan("d_led1.mode", &stat1).unwrap();
        expect(&p[0], "cc 34 02 00 00");
        d.forget_hardware_state(); // the send failed…
        d.set_info(fresh); // …and the re-attach read the 32 class back
        let stat2 = mode_index(Zone::DLed2, Mode::Effect(EffectKind::Static));
        let p = d.plan("d_led2.mode", &stat2).unwrap();
        let lengths = p
            .iter()
            .position(|q| q[1] == 0x34)
            .expect("D_LED1's class restored");
        let mask = p.iter().position(|q| q[1] == 0x32).unwrap();
        let effect = p
            .iter()
            .position(|q| q[1] == 0x25)
            .expect("D_LED1's effect rewritten");
        expect(&p[lengths], "cc 34 02 00 00");
        assert!(lengths < mask && mask < effect);
    }

    #[test]
    fn both_headers_restore_their_length_class_in_one_plan() {
        // D_LED1 saved at 100 (per-LED), D_LED2 at 300; the controller holds 32 for both.
        let mut d = Fusion2::new(None);
        let saved: Settings = [("d_led1.leds.count", "100"), ("d_led2.leds.count", "300")]
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .into();
        d.apply_settings(&saved);
        d.set_info(Info::decode(&hex(LIVE_INFO)).unwrap());
        d.zones[3].mode = Mode::Direct;
        let stat = mode_index(Zone::DLed2, Mode::Effect(EffectKind::Static));
        let p = d.plan("d_led2.mode", &stat).unwrap();
        let lengths: Vec<_> = p.iter().filter(|p| p[1] == 0x34).collect();
        assert_eq!(lengths.len(), 2);
        let mask = p.iter().position(|p| p[1] == 0x32).unwrap();
        assert!(
            p[..mask].iter().filter(|p| p[1] == 0x34).count() == 2,
            "both before cc 32"
        );
        // The last 0x34 written leaves D_LED1 at 256 (2) and D_LED2 at 512 (3).
        expect(lengths[1], "cc 34 32 00 00");
    }

    /// A simulated controller: applies what the driver sends, and can fail one send.
    struct SimState {
        mask: u8,
        lengths: [u8; 3],
        staged: [Option<Packet>; 8],
        applied: [Option<Packet>; 8],
        frames: [Vec<u8>; 2],
        fail_at: Option<usize>,
        sent: usize,
        log: Vec<Packet>,
    }

    struct Sim(std::sync::Arc<std::sync::Mutex<SimState>>);

    impl FeatureIo for Sim {
        fn send_feature(&self, report: &[u8]) -> io::Result<()> {
            let mut s = self.0.lock().unwrap();
            let p: Packet = report.try_into().unwrap();
            if p[1] == 0x60 {
                return Ok(());
            }
            if s.fail_at == Some(s.sent) {
                s.fail_at = None;
                return Err(io::Error::new(io::ErrorKind::NotFound, "unplugged"));
            }
            s.sent += 1;
            match p[1] {
                0x20..=0x27 => s.staged[(p[1] - 0x20) as usize] = Some(p),
                0x28 => {
                    let mask = u32::from_le_bytes(p[2..6].try_into().unwrap());
                    for i in 0..8 {
                        if mask & (1 << i) != 0 {
                            s.applied[i] = s.staged[i];
                        }
                    }
                }
                0x32 => {
                    // A header entering per-LED mode shows nothing known until a frame
                    // arrives: model its strip as garbage.
                    for h in 0..2 {
                        if p[2] & !s.mask & (1 << h) != 0 {
                            s.frames[h].fill(0xaa);
                        }
                    }
                    s.mask = p[2];
                }
                0x34 => s.lengths.copy_from_slice(&p[2..5]),
                0x58 | 0x59 => {
                    let (off, n) = (u16::from_le_bytes([p[2], p[3]]) as usize, p[4] as usize);
                    s.frames[(p[1] - 0x58) as usize][off..off + n].copy_from_slice(&p[5..5 + n]);
                }
                other => panic!("unexpected command {other:#04x}"),
            }
            s.log.push(p);
            Ok(())
        }
        fn get_feature(&self, buf: &mut [u8]) -> io::Result<usize> {
            let mut info = hex(LIVE_INFO);
            info[8..11].copy_from_slice(&self.0.lock().unwrap().lengths);
            buf[..64].copy_from_slice(&info);
            Ok(64)
        }
    }

    /// Does the controller show what the driver's controls say for `zone`? `Unchanged`
    /// claims nothing.
    fn shows(d: &Fusion2, s: &SimState, zone: Zone) -> Result<(), String> {
        let z = &d.zones[zone_index(zone)];
        if let Some(h) = header_of(zone) {
            let hi = h as usize;
            let hs = &d.headers[hi];
            let shown = hs.ruler || hs.order_test || z.mode != Mode::Unchanged;
            let class = (s.lengths[0] >> (4 * hi)) & 0x0f;
            if shown && !hs.leds.is_empty() && class != LengthClass::for_count(hs.leds.len()) as u8
            {
                return Err(format!(
                    "{h:?}: length class {class} for {} LEDs",
                    hs.leds.len()
                ));
            }
            let direct = s.mask & (1 << hi) != 0;
            if d.wants_direct(h) {
                if !direct {
                    return Err(format!("{h:?}: not in per-LED mode"));
                }
                let n = hs.leds.len();
                let (frame, order) = if hs.ruler {
                    (ruler_frame(n, 0), hs.order.unwrap_or(ColorOrder::Grb))
                } else if hs.order_test {
                    (vec![[255, 0, 0], [0, 255, 0]], ColorOrder::Rgb)
                } else {
                    (
                        hs.leds
                            .iter()
                            .map(|c| z.wb.scale(c.unwrap_or_default()))
                            .collect(),
                        hs.order.unwrap_or(ColorOrder::Grb),
                    )
                };
                let want: Vec<u8> = frame.iter().flat_map(|c| order.pack(*c)).collect();
                let got = &s.frames[hi];
                if got[..want.len()] != want[..] {
                    return Err(format!("{h:?}: frame differs"));
                }
                // The calibrated strip past a shorter frame (the colour test lights two LEDs)
                // must be dark; LEDs past the count don't exist.
                if got[want.len()..(n * 3).max(want.len())]
                    .iter()
                    .any(|&b| b != 0)
                {
                    return Err(format!("{h:?}: stale LEDs past the frame"));
                }
                return Ok(());
            }
            if matches!(z.mode, Mode::Effect(_)) && direct {
                return Err(format!("{h:?}: still in per-LED mode"));
            }
        }
        if let Mode::Effect(kind) = z.mode {
            let color = z.wb.scale(z.e.color);
            let want = encode_effect(zone, &Effect { kind, color, ..z.e });
            if s.applied[zone.slot() as usize] != Some(want) {
                return Err(format!("{zone:?}: effect not applied"));
            }
        }
        Ok(())
    }

    /// What the page shows, without the painted colours, which outlive a failed send.
    fn page(d: &Fusion2) -> Vec<(String, Kind)> {
        let mut c: Vec<_> = d
            .build_controls()
            .into_iter()
            .map(|c| (c.id, c.kind))
            .collect();
        for (_, k) in &mut c {
            if let Kind::Strip { colors, .. } = k {
                colors.clear();
            }
        }
        c
    }

    #[test]
    fn model_check_against_a_simulated_controller() {
        use std::sync::{Arc, Mutex};
        let sim = Arc::new(Mutex::new(SimState {
            mask: 0,
            lengths: [0; 3],
            staged: [None; 8],
            applied: [None; 8],
            frames: [vec![0xaa; 3072], vec![0xaa; 3072]], // garbage, to catch missing blanking
            fail_at: None,
            sent: 0,
            log: Vec::new(),
        }));
        let mut d = Fusion2::new(None);
        d.calibration_loaded = true;
        // Only here: no waits and no calibration file, for thousands of simulated sends.
        d.effect_interval = Duration::ZERO;
        d.switch_wait = Duration::ZERO;
        d.save_calibration = false;
        d.attach(Box::new(Sim(sim.clone())), Settings::new).unwrap();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rand = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let mut dirty = [false; 5];
        let (mut ok, mut failed) = (0, 0);
        let (mut power_cycles, mut checked_after_failure) = (0, 0);
        // A power cycle the driver hasn't noticed yet (no send has failed since): until then
        // it can't know, so the edited zone isn't required to match either.
        let mut unnoticed = false;
        for step in 0..12000 {
            if rand(200) == 0 {
                // A power cycle under the running app: class and mask back to defaults, the
                // slots emptied. The driver only notices through its next failed send.
                let mut s = sim.lock().unwrap();
                s.lengths = [0; 3];
                s.mask = 0;
                s.staged = [None; 8];
                s.applied = [None; 8];
                for f in &mut s.frames {
                    f.fill(0xaa);
                }
                s.fail_at = Some(0);
                power_cycles += 1;
                unnoticed = true;
                dirty = [true; 5]; // nothing the driver showed is on the controller any more
            }
            let zone = Zone::ALL[rand(5)];
            let key = ZONE_KEYS[zone_index(zone)];
            let (id, value) = match (header_of(zone), rand(10)) {
                (_, 0) if rand(8) == 0 => ("reset".to_string(), Value::Trigger),
                (Some(_), 1) => (format!("{key}.ruler"), Value::Bool(rand(2) == 0)),
                (Some(_), 2) => (format!("{key}.order_test"), Value::Bool(rand(3) == 0)),
                (Some(_), 3) => (
                    format!("{key}.leds"),
                    Value::LedCount([0, 2, 24, 40, 100, 300, 600][rand(7)]),
                ),
                (Some(h), 4) => {
                    let n = d.headers[h as usize].leds.len().max(1);
                    (
                        format!("{key}.leds"),
                        Value::LedColor(rand(n), [rand(256) as u8, 7, 9]),
                    )
                }
                (Some(_), 5) => (format!("{key}.order"), Value::Index(rand(6))),
                (_, 6) => (
                    format!("{key}.color"),
                    Value::Color([rand(256) as u8, 1, 2]),
                ),
                (_, 7) => (format!("{key}.brightness"), Value::Number(rand(256) as f32)),
                (_, 8) => (format!("{key}.white_balance"), Value::Index(rand(4))),
                _ => (format!("{key}.mode"), Value::Index(rand(modes(zone).len()))),
            };
            {
                let mut s = sim.lock().unwrap();
                s.log.clear();
                s.sent = 0;
                if s.fail_at.is_none() {
                    s.fail_at = (rand(6) == 0).then(|| rand(4));
                }
            }
            let mask_before = sim.lock().unwrap().mask;
            let before = page(&d);
            match d.set(&id, &value) {
                Ok(()) => {
                    ok += 1;
                    let s = sim.lock().unwrap();
                    for (zi, z) in Zone::ALL.into_iter().enumerate() {
                        // Written to, or moved by the shared 0x32: either way it must now match.
                        let written = s.log.iter().any(|p| {
                            p[1] == 0x20 + z.slot()
                                || header_of(z).is_some_and(|h| p[1] == 0x58 + h as u8)
                        }) || header_of(z)
                            .is_some_and(|h| (mask_before ^ s.mask) & (1 << h as u8) != 0);
                        if written && dirty[zi] {
                            checked_after_failure += 1;
                        }
                        let result = shows(&d, &s, z);
                        // The zone this change edited must match too: the driver had every
                        // reason to bring it up to date (unless a power cycle is unnoticed).
                        let edited = !unnoticed && id.starts_with(&format!("{}.", ZONE_KEYS[zi]));
                        if (written || edited || !dirty[zi])
                            && let Err(e) = &result
                        {
                            panic!("step {step}, after {id} = {value:?}: {e}");
                        }
                        if result.is_ok() {
                            dirty[zi] = false;
                        }
                    }
                }
                Err(_) if d.dev.is_none() => {
                    // An injected send failure: re-open (re-reads 0x60), and nothing is known.
                    failed += 1;
                    if id != "reset" {
                        assert_eq!(page(&d), before, "step {step}, after a failed {id}");
                    }
                    d.attach(Box::new(Sim(sim.clone())), Settings::new).unwrap();
                    dirty = [true; 5];
                    unnoticed = false;
                }
                Err(_) => {} // a value the controls refused: nothing was sent
            }
        }
        assert!(
            ok > 6000 && failed > 500 && power_cycles > 20 && checked_after_failure > 500,
            "exercised: {ok} ok, {failed} failed, {power_cycles} power cycles, \
             {checked_after_failure} checks of rewritten zones after a failure"
        );
    }

    #[test]
    fn a_default_driver_keeps_the_real_waits() {
        // The live harness is a #[test] too: only the model test may zero these.
        let d = Fusion2::new(None);
        assert_eq!(d.effect_interval, Duration::from_millis(100));
        assert_eq!(d.switch_wait, Duration::from_millis(50));
        assert!(d.save_calibration);
    }

    #[test]
    fn led_count_on_an_untouched_header_leaves_the_class_alone() {
        let mut d = driver();
        let p = d.plan("d_led1.leds", &Value::LedCount(100)).unwrap();
        assert_eq!(p, Vec::<Packet>::new(), "Unchanged: nothing sent");
        // Once shown, the class follows the count.
        let p = d.plan("d_led1.ruler", &Value::Bool(true)).unwrap();
        expect(&p[0], "cc 34 02 00 00");
    }

    thread_local! {
        static SLEEPS: std::cell::RefCell<Vec<Duration>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn record_sleep(d: Duration) {
        SLEEPS.with(|s| s.borrow_mut().push(d));
    }

    /// Records every report sent, for comparing what reaches the board.
    #[derive(Clone, Default)]
    struct Log(std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>);

    impl FeatureIo for Log {
        fn send_feature(&self, report: &[u8]) -> io::Result<()> {
            self.0.lock().unwrap().push(report.to_vec());
            Ok(())
        }
        fn get_feature(&self, buf: &mut [u8]) -> io::Result<usize> {
            FakeIo::ok().get_feature(buf)
        }
    }

    fn logged_driver() -> (Fusion2, Log) {
        let mut d = driver();
        d.calibration_loaded = true;
        d.save_calibration = false;
        d.sleep = |_| {};
        let log = Log::default();
        d.dev = Some(Box::new(log.clone()));
        (d, log)
    }

    /// (packets, effect writes) per scene, and each slot's last effect at the end.
    type SceneRun = (Vec<(usize, usize)>, std::collections::BTreeMap<u8, Vec<u8>>);
    fn run_scenes(batched: bool) -> SceneRun {
        let (mut d, log) = logged_driver();
        let mut counts = Vec::new();
        for scene in [
            Scene::Static([255, 255, 255]),
            Scene::Static([255, 0, 0]),
            Scene::Off,
            Scene::Static([255, 255, 255]),
        ] {
            log.0.lock().unwrap().clear();
            let plan = d.scene(&scene);
            if batched {
                d.apply_scene(&plan.changes).unwrap();
            } else {
                for (id, v) in &plan.changes {
                    d.set(id, v).unwrap();
                }
            }
            let sent = log.0.lock().unwrap().clone();
            let effects = sent
                .iter()
                .filter(|p| (CMD_EFFECT_BASE..CMD_APPLY).contains(&p[1]) && p[11] != 0);
            counts.push((sent.len(), effects.count()));
        }
        let mut last = std::collections::BTreeMap::new();
        for p in log.0.lock().unwrap().iter() {
            if (CMD_EFFECT_BASE..CMD_APPLY).contains(&p[1]) {
                last.insert(p[1], p.clone());
            }
        }
        (counts, last)
    }

    #[test]
    fn a_batched_scene_writes_each_zone_once_and_ends_in_the_same_state() {
        let (one_by_one, end_one) = run_scenes(false);
        let (batched, end_batched) = run_scenes(true);
        // The per-change path writes a zone twice when mode and colour both change.
        assert_eq!(one_by_one[3].1, 10, "white after off, one change at a time");
        for (i, &(packets, effects)) in batched.iter().enumerate() {
            assert!(
                effects <= Zone::ALL.len(),
                "scene {i}: {effects} effect writes"
            );
            assert_eq!(
                packets,
                effects * 2 + if i == 0 { RESET.len() } else { 0 },
                "scene {i}: an apply each, plus the reset for the accent once"
            );
        }
        assert_eq!(end_batched, end_one, "the board ends up the same");
    }

    #[test]
    fn a_batched_scene_never_shows_a_zones_old_colour() {
        let (mut d, log) = logged_driver();
        for scene in [
            Scene::Static([255, 0, 0]),
            Scene::Off,
            Scene::Static([0, 0, 255]),
        ] {
            log.0.lock().unwrap().clear();
            d.apply_scene(&d.scene(&scene).changes).unwrap();
        }
        let sent = log.0.lock().unwrap().clone();
        for p in sent
            .iter()
            .filter(|p| (CMD_EFFECT_BASE..CMD_APPLY).contains(&p[1]))
        {
            assert_eq!(
                (p[11], &p[14..17]),
                (1, &[0xff, 0, 0][..]),
                "only blue (BGR ff 00 00): {:02x?}",
                &p[..17]
            );
        }
    }

    /// Each slot's last effect write in `log`.
    fn last_effects(log: &Log) -> std::collections::BTreeMap<u8, Vec<u8>> {
        let mut last = std::collections::BTreeMap::new();
        for p in log.0.lock().unwrap().iter() {
            if (CMD_EFFECT_BASE..CMD_APPLY).contains(&p[1]) {
                last.insert(p[1], p.clone());
            }
        }
        last
    }

    #[test]
    fn a_batched_scene_applies_the_white_balance_exactly_once() {
        let (mut d, log) = logged_driver();
        d.plan("accent.white_balance", &Value::Index(3)).unwrap(); // Strong
        d.apply_scene(&d.scene(&Scene::Static([255, 255, 255])).changes)
            .unwrap();
        let p = last_effects(&log)[&0x22].clone();
        // BGR: blue ff, green 96 (150), red 6e (110): the Strong gains, once.
        assert_eq!(&p[11..17], &[1, 0xff, 0, 0xff, 0x96, 0x6e]);
        assert_eq!(
            last_effects(&log)[&0x26][14..17],
            [0xff, 0xff, 0xff],
            "cooler: None"
        );
    }

    #[test]
    fn static_white_after_a_two_colour_scene_still_goes_out_at_full_brightness() {
        // #219 review: a pulse scene stored 100 as each zone's brightness, so a later Static
        // white went out at 0x64, the orange #200 fixes.
        let (mut d, log) = logged_driver();
        d.apply_scene(&d.scene(&Scene::TwoColour([255, 0, 0], [0, 0, 255])).changes)
            .unwrap();
        let pulse = last_effects(&log)[&0x22].clone();
        assert_eq!(
            (pulse[11], pulse[12]),
            (2, 0x64),
            "pulse still capped at 100 on the wire"
        );
        let stat = mode_index(Zone::ChipsetAccent, Mode::Effect(EffectKind::Static));
        d.set("accent.mode", &stat).unwrap();
        d.set("accent.color", &Value::Color([255, 255, 255]))
            .unwrap();
        let p = last_effects(&log)[&0x22].clone();
        assert_eq!((p[11], p[12]), (1, 0xff));
    }

    #[test]
    fn a_failed_apply_in_a_batch_names_the_first_change_it_stands_for() {
        // #247: LED_C1's mode and colour writes are merged into one effect; its apply stands in
        // for both, so a failing apply means change 0 never fully reached the board.
        let changes = driver().scene(&Scene::Static([9, 9, 9])).changes;
        let failing = || {
            Box::new(FakeIo {
                reply_len: 64,
                fail_cmd: Some(CMD_APPLY),
                gone: false,
            })
        };
        let (mut d, _) = logged_driver();
        d.freed = Some((d.asleep)()); // no reset due
        d.dev = Some(failing());
        let (i, _) = d.apply_scene(&changes).unwrap_err();
        let (mut one, _) = logged_driver();
        one.freed = Some((one.asleep)());
        one.dev = Some(failing());
        let j = changes
            .iter()
            .position(|(id, v)| one.set(id, v).is_err())
            .unwrap();
        assert_eq!((i, j), (0, 0), "the same as one set at a time");
    }

    #[test]
    fn a_batch_saves_the_calibration_even_when_a_change_is_refused() {
        // An LED count edit whose own send failed wasn't saved; the next scene saves it, on
        // success and on a refusal alike (#247). cfg(test) keeps the store in a private dir.
        for refuse in [false, true] {
            let (mut d, _) = logged_driver();
            d.save_calibration = true;
            d.headers[1].leds = vec![None; 7];
            assert_ne!(d.settings(), d.saved, "an unsaved edit");
            let mut changes = d.scene(&Scene::Static([1, 2, 3])).changes;
            if refuse {
                let bad = changes
                    .iter()
                    .position(|(id, _)| id == "accent.brightness")
                    .unwrap();
                changes[bad].1 = Value::Number(999.0);
                assert!(d.apply_scene(&changes).is_err());
            } else {
                d.apply_scene(&changes).unwrap();
            }
            assert_eq!(
                d.saved.get("d_led2.leds.count").map(String::as_str),
                Some("7"),
                "refused: {refuse}"
            );
        }

        // After a start without calibration.conf, the orders the controller told are nothing to
        // save: a scene must not replace a file put in place since (#482). In this test because
        // it's the only one that writes this section.
        let mut d = Fusion2::new(None);
        d.sleep = |_| {};
        let id = d.id();
        config::save(&id, &Settings::new()).unwrap();
        d.attach(FakeIo::ok(), || config::load(&id)).unwrap();
        assert!(d.headers.iter().all(|h| h.order.is_some()), "told");
        let mine: Settings = [
            ("accent.white_balance.value", "Strong"),
            ("d_led2.leds.count", "24"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        config::save(&id, &mine).unwrap();
        let changes = d.scene(&Scene::Static([1, 2, 3])).changes;
        d.apply_scene(&changes).unwrap();
        assert_eq!(config::load(&id), mine);
        // a change that couldn't be saved is still due after a reopen
        d.headers[1].leds = vec![None; 7];
        d.dev = None;
        d.attach(FakeIo::ok(), || unreachable!("loaded once"))
            .unwrap();
        d.apply_scene(&changes).unwrap();
        assert_eq!(config::load(&id)["d_led2.leds.count"], "7");
        config::save(&id, &Settings::new()).unwrap();
    }

    /// A simulated board just powered on: nothing shown, default length classes.
    fn powered_on() -> std::sync::Arc<std::sync::Mutex<SimState>> {
        std::sync::Arc::new(std::sync::Mutex::new(SimState {
            mask: 0,
            lengths: [0; 3],
            staged: [None; 8],
            applied: [None; 8],
            frames: [vec![0; 3072], vec![0; 3072]],
            fail_at: None,
            sent: 0,
            log: Vec::new(),
        }))
    }

    thread_local! {
        /// How long the PC of this test has slept, in seconds.
        static SLEPT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    /// This test's marker file for the freed accent, gone as after a boot.
    fn no_marker() -> PathBuf {
        let (pid, thread) = (std::process::id(), std::thread::current().id());
        let file = std::env::temp_dir().join(format!("rgbgui-test-marker-{pid}-{thread:?}"));
        let _ = fs::remove_file(&file);
        file
    }

    /// Runs the app's worker over `commands` on a fresh driver for `sim`, with the
    /// calibration verified on this PC: accent Strong, D_LED2 24 LEDs in GRB order.
    fn run_worker(
        sim: &std::sync::Arc<std::sync::Mutex<SimState>>,
        commands: Vec<crate::worker::Command>,
    ) {
        let mut d = Fusion2::new(None);
        d.save_calibration = false;
        d.sleep = |_| {};
        d.freed_file = Some(no_marker());
        let calibration = [
            ("accent.white_balance.value", "Strong"),
            ("d_led2.leds.count", "24"),
            ("d_led2.order.value", "GRB"),
        ];
        let calibration = calibration.map(|(k, v)| (k.into(), v.into())).into();
        d.attach(Box::new(Sim(sim.clone())), || calibration)
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        commands.into_iter().for_each(|c| tx.send(c).unwrap());
        drop(tx);
        crate::worker::run(vec![Box::new(d)], rx, |_| {});
        no_marker();
    }

    /// The driver on `sim` under an id of its own, so each test has its saved section. It opens
    /// the board again after a failed send, as the real node is. D_LED2 has 100 LEDs.
    struct Board {
        d: Fusion2,
        sim: std::sync::Arc<std::sync::Mutex<SimState>>,
        id: &'static str,
    }

    impl Board {
        fn open(&mut self) -> &mut Fusion2 {
            if self.d.dev.is_none() {
                let leds = || [("d_led2.leds.count".into(), "100".into())].into();
                let sim = Box::new(Sim(self.sim.clone()));
                self.d.attach(sim, leds).unwrap();
            }
            &mut self.d
        }
    }

    impl Device for Board {
        fn id(&self) -> String {
            self.id.into()
        }
        fn name(&self) -> String {
            self.d.name()
        }
        fn kind(&self) -> DeviceKind {
            self.d.kind()
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            self.open().controls()
        }
        fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
            self.open().set(control, value)
        }
        fn apply_scene(&mut self, c: &[(String, Value)]) -> Result<(), (usize, io::Error)> {
            self.open().apply_scene(c)
        }
        fn volatile_controls(&self) -> &'static [&'static str] {
            self.d.volatile_controls()
        }
        fn write_only(&self) -> bool {
            self.d.write_only()
        }
        /// Called when the board may have lost power, so here it has.
        fn forget_shown(&mut self) {
            {
                let mut s = self.sim.lock().unwrap();
                (s.mask, s.lengths, s.applied) = (0, [0; 3], [None; 8]);
            }
            SLEPT.set(SLEPT.get() + 60);
            self.d.forget_shown();
        }
        fn take_reconnected(&mut self) -> Option<Reconnect> {
            self.d.take_reconnected()
        }
    }

    /// Runs the worker over `changes` on a `Board` just powered on, whose send number `fail_at`
    /// fails, with a wake before change number `wake`: the board, and what is saved then.
    fn run_board(
        id: &'static str,
        changes: &[(&str, Value)],
        fail_at: Option<usize>,
        wake: Option<usize>,
    ) -> (std::sync::Arc<std::sync::Mutex<SimState>>, Settings) {
        use crate::worker::Command;
        let sim = powered_on();
        sim.lock().unwrap().fail_at = fail_at;
        let mut d = Fusion2::new(None);
        d.save_calibration = false;
        d.sleep = |_| {};
        d.asleep = || Duration::from_secs(SLEPT.get());
        d.freed_file = Some(no_marker());
        let (tx, rx) = std::sync::mpsc::channel();
        for (i, (control, value)) in changes.iter().enumerate() {
            if wake == Some(i) {
                tx.send(Command::Woke).unwrap();
            }
            let set = Command::Set {
                device: id.into(),
                control: control.to_string(),
                value: value.clone(),
                seen: 0,
            };
            tx.send(set).unwrap();
        }
        if wake == Some(changes.len()) {
            tx.send(Command::Woke).unwrap();
        }
        drop(tx);
        let board = Board {
            d,
            sim: sim.clone(),
            id,
        };
        crate::worker::run(vec![Box::new(board)], rx, |_| {});
        no_marker();
        (sim, config::load_in(config::SETTINGS, id))
    }

    fn save_board(id: &str, saved: &[(&str, &str)]) {
        let saved = saved.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        config::save_in(config::SETTINGS, id, &saved.collect()).unwrap();
    }

    const RED_LED_C1: [(&str, &str); 4] = [
        (crate::restore::TOGGLE, "on"),
        ("led_c1.mode", "choice:Static"),
        ("led_c1.color", "color:ff0000"),
        ("led_c1.brightness", "number:60"),
    ];

    /// The accent's effect and apply, set to Static on a fresh driver.
    fn white_accent() -> Vec<Packet> {
        let zone = Zone::ChipsetAccent;
        vec![encode_effect(zone, &Effect::default()), apply(zone.mask())]
    }

    fn static_mode(zone: Zone) -> Value {
        mode_index(zone, Mode::Effect(EffectKind::Static))
    }

    #[test]
    fn a_failed_start_restore_doesnt_replace_the_saved_look() {
        let id = "test:board-failed-start";
        let red = |sim: &std::sync::Mutex<SimState>| {
            let slot = sim.lock().unwrap().applied[Zone::LedC1.slot() as usize];
            let look = Effect {
                color: [255, 0, 0],
                brightness: 60,
                ..Effect::default()
            };
            slot == Some(encode_effect(Zone::LedC1, &look))
        };
        save_board(id, &RED_LED_C1);
        // its first send fails, then the user sets another zone
        let accent = [("accent.mode", static_mode(Zone::ChipsetAccent))];
        let (sim, saved) = run_board(id, &accent, Some(0), None);
        assert!(!red(&sim));
        for (key, text) in RED_LED_C1 {
            assert_eq!(saved[key], text);
        }
        assert_eq!(saved["accent.mode"], "choice:Static");
        let (sim, _) = run_board(id, &[], None, None);
        assert!(red(&sim), "the next start, with no command");
        // the page shows the zone as unknown, so its brightness can't be changed (#343)
        let dim = [("led_c1.brightness", Value::Number(40.0))];
        let (_, saved) = run_board(id, &dim, Some(0), None);
        for (key, text) in RED_LED_C1 {
            assert_eq!(saved[key], text);
        }
        save_board(id, &[]);
    }

    #[test]
    fn a_failed_board_write_saves_and_deletes_nothing() {
        let id = "test:board-failed-write";
        let cycle = mode_index(Zone::LedC1, Mode::Effect(EffectKind::ColorCycle));
        let look = |s: &Settings| -> Settings {
            let zone = s.iter().filter(|(k, _)| k.starts_with("led_c1."));
            zone.map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        for change in [
            ("led_c1.color", Value::Color([0, 0, 255])),
            ("led_c1.mode", cycle.clone()),
        ] {
            save_board(id, &RED_LED_C1);
            let (sim, before) = run_board(id, &[], None, None);
            let sent = sim.lock().unwrap().sent;
            // the change fails; then a write to another zone works
            let accent = ("accent.mode", static_mode(Zone::ChipsetAccent));
            let changes = [change.clone(), accent, change.clone()];
            let (_, saved) = run_board(id, &changes[..1], Some(sent), None);
            assert_eq!(saved, before, "{}", change.0);
            save_board(id, &RED_LED_C1);
            let (_, saved) = run_board(id, &changes[..2], Some(sent), None);
            assert_eq!(look(&saved), look(&before), "{}", change.0);
            // and once it works, its whole look is saved
            save_board(id, &RED_LED_C1);
            let (_, saved) = run_board(id, &changes, Some(sent), None);
            save_board(id, &RED_LED_C1);
            let (_, at_once) = run_board(id, &changes[1..], None, None);
            assert_eq!(saved, at_once, "{}", change.0);
        }
        // a reset that fails part-way leaves every mode unknown; the white balance stays on the page
        save_board(id, &RED_LED_C1);
        let (sim, before) = run_board(id, &[], None, None);
        let changes = [
            ("reset", Value::Trigger),
            ("led_c1.white_balance", Value::Index(1)),
        ];
        let sent = sim.lock().unwrap().sent;
        let (_, saved) = run_board(id, &changes, Some(sent + 3), None);
        assert_eq!(saved, before, "reset");
        save_board(id, &[]);
    }

    #[test]
    fn a_zone_that_cant_be_read_in_full_isnt_restored() {
        let id = "test:board-damaged";
        let mut saved = [RED_LED_C1.as_slice(), &[("accent.mode", "choice:Static")]].concat();
        saved[2].1 = "color:ff00";
        save_board(id, &saved);
        let (sim, _) = run_board(id, &[], None, None);
        let applied = sim.lock().unwrap().applied;
        let emptied = Some(packet(0x21)); // by the reset for the accent
        assert_eq!(applied[Zone::LedC1.slot() as usize], emptied, "not white");
        assert!(applied[Zone::ChipsetAccent.slot() as usize].is_some());
        save_board(id, &[]);
    }

    #[test]
    fn a_wake_right_after_the_start_restores_a_board_that_lost_power() {
        let id = "test:board-wake";
        let saved = [
            (crate::restore::TOGGLE, "on"),
            ("d_led2.mode", "choice:Static"),
            ("d_led2.color", "color:ff0000"),
        ];
        save_board(id, &saved);
        let (start, _) = run_board(id, &[], None, None);
        let (woke, _) = run_board(id, &[], None, Some(0));
        let (start, woke) = (start.lock().unwrap(), woke.lock().unwrap());
        assert_ne!(start.lengths, [0; 3], "100 LEDs need their length class");
        assert_eq!(woke.log, [start.log.clone(), start.log.clone()].concat());
        assert_eq!((woke.lengths, woke.applied), (start.lengths, start.applied));
        save_board(id, &[]);
    }

    /// The first start and a wake restore the board after the whole reset (#292), the app's next
    /// start without it: a zone the app doesn't know keeps its look then.
    #[test]
    fn a_restore_frees_the_accent_once_per_start_or_sleep_of_the_pc() {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        static SLEPT: AtomicU64 = AtomicU64::new(0);
        let id = "test:board-freed";
        let dir = std::env::temp_dir().join(format!("rgbgui-test-freed-{}", std::process::id()));
        let saved = [
            (crate::restore::TOGGLE, "on"),
            ("led_c1.mode", "choice:Static"),
            ("accent.mode", "choice:Static"),
            ("accent.color", "color:00ff00"),
            ("d_led2.mode", "choice:Static"),
            ("d_led2.color", "color:ff0000"),
        ];
        save_board(id, &saved);
        // what an app's start sends, and then a wake
        let start = |wake: bool| {
            let sim = powered_on();
            let mut d = Fusion2::new(None);
            d.save_calibration = false;
            d.sleep = |_| {};
            d.freed_file = Some(dir.join("rgbgui/accent-freed"));
            d.asleep = || Duration::from_secs(SLEPT.load(Relaxed));
            let take = || std::mem::take(&mut sim.lock().unwrap().log);
            let (tx, rx) = std::sync::mpsc::channel();
            let tx = std::cell::Cell::new(wake.then_some(tx));
            let sent = std::cell::RefCell::new(Vec::new());
            let device = Board {
                d,
                sim: sim.clone(),
                id,
            };
            crate::worker::run(vec![Box::new(device)], rx, |_| {
                sent.borrow_mut().extend(take());
                if !sent.borrow().is_empty()
                    && let Some(tx) = tx.take()
                {
                    SLEPT.fetch_add(60, Relaxed);
                    tx.send(crate::worker::Command::Woke).unwrap();
                }
            });
            sent.into_inner()
        };
        let sent = start(true);
        let (first, woke) = sent.split_at(sent.len() / 2);
        assert!(freed_accent(first));
        assert_eq!(first, woke);
        let effects = |sent: &[Packet]| -> std::collections::BTreeSet<Packet> {
            let effect = |p: &&Packet| (0x20..0x28).contains(&p[1]) && p[11] != 0;
            sent.iter().filter(effect).copied().collect()
        };
        assert_eq!(effects(woke).len(), 3, "every saved zone");
        let next = start(false);
        assert!(!freed_accent(&next), "the app's next start");
        assert_eq!(effects(&next), effects(first));
        fs::remove_dir_all(&dir).unwrap();
        save_board(id, &[]);
    }

    /// The app's next start on `sim`, in the same boot if `file` is there.
    fn start_app(
        id: &'static str,
        sim: &std::sync::Arc<std::sync::Mutex<SimState>>,
        file: &std::path::Path,
    ) -> Vec<Packet> {
        let mut d = Fusion2::new(None);
        d.save_calibration = false;
        d.sleep = |_| {};
        d.asleep = || Duration::ZERO;
        d.freed_file = Some(file.into());
        let sim_ = sim.clone();
        let board = Board { d, sim: sim_, id };
        let (_, rx) = std::sync::mpsc::channel();
        crate::worker::run(vec![Box::new(board)], rx, |_| {});
        std::mem::take(&mut sim.lock().unwrap().log)
    }

    #[test]
    fn a_restore_that_fails_at_any_frame_keeps_the_saved_look_and_resets_again() {
        let id = "test:board-restore-fails";
        let saved = [
            (crate::restore::TOGGLE, "on"),
            ("led_c1.mode", "choice:Static"),
            ("accent.mode", "choice:Static"),
            ("accent.color", "color:00ff00"),
            ("d_led2.mode", "choice:Static"),
            ("d_led2.color", "color:ff0000"),
        ];
        save_board(id, &saved);
        let section = || config::load_in(config::SETTINGS, id);
        let whole = powered_on();
        let file = no_marker();
        let want = start_app(id, &whole, &file);
        assert!(freed_accent(&want) && file.exists());
        let before = section();
        for k in 0..want.len() {
            let (sim, file) = (powered_on(), no_marker());
            sim.lock().unwrap().fail_at = Some(k);
            start_app(id, &sim, &file);
            assert_eq!(section(), before, "frame {k}");
            assert!(!file.exists(), "frame {k}");
            assert_eq!(start_app(id, &sim, &file), want, "frame {k}");
            assert_eq!(sim.lock().unwrap().applied, whole.lock().unwrap().applied);
        }
        no_marker();
        save_board(id, &[]);
    }

    /// The reset for the accent had emptied the cooler's slot when the change failed.
    #[test]
    fn an_accent_change_that_fails_at_any_frame_brings_the_saved_zones_back() {
        let id = "test:board-accent-fails";
        let changes = [
            (crate::restore::TOGGLE, Value::Bool(true)),
            ("d_led2.mode", static_mode(Zone::DLed2)),
            ("accent.mode", static_mode(Zone::ChipsetAccent)),
        ];
        let run = |n: usize, fail_at| {
            save_board(id, &[]);
            let (sim, _) = run_board(id, &changes[..n], fail_at, None);
            let sim = sim.lock().unwrap();
            (sim.sent, sim.applied[Zone::DLed2.slot() as usize])
        };
        let ((first, cooler), (all, _)) = (run(2, None), run(3, None));
        assert!(cooler.is_some() && all > first + 17);
        for k in first..all {
            assert_eq!(run(3, Some(k)).1, cooler, "frame {}", k - first);
        }
        save_board(id, &[]);
    }

    /// Reads 1 to 3 are the start's: the list, and two around its restore.
    #[test]
    fn a_board_that_comes_back_late_after_a_wake_is_restored_once_it_can_be_read() {
        use crate::worker::{Away, Command, run};
        let id = "test:board-late";
        let late = |after: Vec<Command>| {
            save_board(id, &RED_LED_C1);
            let sim = powered_on();
            let mut d = Fusion2::new(None);
            d.save_calibration = false;
            d.sleep = |_| {};
            let device = Box::new(Board {
                d,
                sim: sim.clone(),
                id,
            });
            let (tx, rx) = std::sync::mpsc::channel();
            let wake = [Command::Woke, Command::Refresh];
            wake.into_iter()
                .chain(after)
                .for_each(|c| tx.send(c).unwrap());
            drop(tx);
            let (away, reads) = (4..6, 0);
            run(
                vec![Box::new(Away {
                    device,
                    away,
                    reads,
                })],
                rx,
                |_| {},
            );
            (sim, config::load_in(config::SETTINGS, id))
        };
        // a set between two refreshes, or the worker would merge them
        let on = || Command::Set {
            device: id.into(),
            control: crate::restore::TOGGLE.into(),
            value: Value::Bool(true),
            seen: 0,
        };
        save_board(id, &RED_LED_C1);
        let (start, _) = run_board(id, &[], None, None);
        let once = start.lock().unwrap().log.clone();
        let (sim, _) = late(vec![]);
        assert_eq!(sim.lock().unwrap().log, once, "still away");
        let (sim, _) = late(vec![on(), Command::Refresh]);
        assert_eq!(sim.lock().unwrap().log, [once.clone(), once].concat());
        // the user sets the zone before a refresh found it: its red isn't lost to a default white
        let mode = Command::Set {
            device: id.into(),
            control: "led_c1.mode".into(),
            value: static_mode(Zone::LedC1),
            seen: 0,
        };
        let (sim, saved) = late(vec![mode]);
        assert_eq!(saved["led_c1.color"], "color:ff0000");
        let slot = sim.lock().unwrap().applied[Zone::LedC1.slot() as usize];
        assert_eq!(
            slot,
            start.lock().unwrap().applied[Zone::LedC1.slot() as usize]
        );
        save_board(id, &[]);
    }

    #[test]
    fn a_new_look_replaces_a_damaged_one() {
        let id = "test:board-damaged-new";
        let mut saved = RED_LED_C1;
        saved[2].1 = "color:ff00";
        for kind in [EffectKind::Pulse, EffectKind::ColorCycle] {
            save_board(id, &saved);
            let mode = [("led_c1.mode", mode_index(Zone::LedC1, Mode::Effect(kind)))];
            let (hand, _) = run_board(id, &mode, None, None);
            let (next, _) = run_board(id, &[], None, None);
            let (hand, next) = (hand.lock().unwrap(), next.lock().unwrap());
            assert!(!next.log.is_empty());
            assert_eq!(next.applied, hand.applied);
        }
        save_board(id, &[]);
    }

    #[test]
    fn a_reset_leaves_nothing_saved_and_a_wake_after_it_frees_the_accent_again() {
        let id = "test:board-reset";
        let accent = ("accent.mode", static_mode(Zone::ChipsetAccent));
        let changes = [
            (crate::restore::TOGGLE, Value::Bool(true)),
            accent.clone(),
            ("reset", Value::Trigger),
        ];
        let (_, saved) = run_board(id, &changes, None, None);
        assert_eq!(saved.keys().collect::<Vec<_>>(), [crate::restore::TOGGLE]);
        // nothing saved, so nothing is restored; the board still lost what the reset wrote
        let changes = [&changes[..], &[accent]].concat();
        let (sim, _) = run_board(id, &changes, None, Some(3));
        let log = &sim.lock().unwrap().log;
        assert!(log.ends_with(&[lighting_reset(), white_accent()].concat()));
        save_board(id, &[]);
    }

    /// One test for every look: the driver has one id, so one saved section.
    #[test]
    fn a_restore_brings_back_the_last_look_with_one_effect_write_per_zone() {
        use crate::config::{SETTINGS, load_in, save_in};
        use crate::worker::Command;
        let id = Fusion2::new(None).id();
        let set = |control: &str, value| Command::Set {
            device: id.clone(),
            control: control.into(),
            value,
            seen: 0,
        };
        let mode = |zone: Zone, k| {
            let id = format!("{}.mode", ZONE_KEYS[zone_index(zone)]);
            set(&id, mode_index(zone, Mode::Effect(k)))
        };
        use EffectKind::*;
        use Zone::{ChipsetAccent as Accent, DLed2};
        let red = Value::Color([255, 0, 0]);
        let speed = |s| Value::Index(SPEEDS.iter().position(|x| x.0 == s).unwrap());
        // slots given an effect, or emptied (type 0)
        let slots = |log: &[Packet], emptied: bool| {
            let slot = |p: &&Packet| {
                (CMD_EFFECT_BASE..CMD_APPLY).contains(&p[1]) && (p[11] == 0) == emptied
            };
            log.iter().filter(slot).count()
        };
        // (look, what the user does, effect writes a restore takes)
        let looks = [
            (
                "accent static red",
                vec![mode(Accent, Static), set("accent.color", red.clone())],
                1,
            ),
            (
                "D_LED2 static red",
                vec![mode(DLed2, Static), set("d_led2.color", red.clone())],
                1,
            ),
            (
                "D_LED2 per LED",
                vec![
                    set("d_led2.mode", mode_index(DLed2, Mode::Direct)),
                    set("d_led2.leds", Value::LedColor(0, [255, 0, 0])),
                    set("d_led2.leds", Value::LedColor(2, [0, 0, 255])),
                    set("d_led2.leds", Value::LedColor(23, [0, 255, 0])),
                ],
                0,
            ),
            // Flash's palette count and the colour must not follow into the cycle. The speed is
            // resolved by its label once the mode is set, which takes a second write.
            (
                "a fast colour cycle over a flash",
                vec![
                    mode(DLed2, Flash),
                    set("d_led2.color", red.clone()),
                    set("d_led2.colors", Value::Number(3.0)),
                    mode(DLed2, ColorCycle),
                    set("d_led2.speed", speed(Speed::Ludicrous)),
                ],
                2,
            ),
            (
                "D_LED2 fast red pulse",
                vec![
                    mode(DLed2, Pulse),
                    set("d_led2.color", red.clone()),
                    set("d_led2.speed", speed(Speed::Fastest)),
                ],
                2,
            ),
            (
                "a scene over static red",
                vec![
                    mode(DLed2, Static),
                    set("d_led2.color", red.clone()),
                    Command::Scene(Scene::TwoColour([255, 0, 0], [0, 0, 255])),
                ],
                5,
            ),
        ];
        for (look, commands, writes) in looks {
            let hand = powered_on();
            let on = set(crate::restore::TOGGLE, Value::Bool(true));
            run_worker(&hand, [vec![on], commands].concat());
            // the next app start after a power-off, on its own and however often it is asked
            let restored = powered_on();
            run_worker(&restored, vec![Command::Refresh]);
            let asked = powered_on();
            let again = vec![Command::Refresh, Command::Restore, Command::Refresh];
            run_worker(&asked, again);
            assert_eq!(asked.lock().unwrap().log, restored.lock().unwrap().log);
            let (h, r) = (hand.lock().unwrap(), restored.lock().unwrap());
            println!("Z790, {look}");
            for (who, log) in [("by hand", &h.log), ("restored", &r.log)] {
                for p in log {
                    let end = match p[1] {
                        0x58 | 0x59 => 5 + usize::from(p[4]), // LED data in full
                        _ => p.iter().rposition(|&b| b != 0).unwrap() + 1,
                    };
                    println!(" {who}: {:02x?}", &p[..end]);
                }
            }
            assert_eq!(r.applied, h.applied, "{look}: effects");
            assert_eq!((r.mask, &r.lengths), (h.mask, &h.lengths), "{look}");
            assert_eq!(r.frames, h.frames, "{look}: per-LED frames");
            assert_eq!(slots(&r.log, false), writes, "{look}: effect writes");
            // the accent is freed first, once (#292); without it no slot is emptied
            let accent = r.applied[2].map_or(0, |_| 8);
            assert_eq!(slots(&r.log, true), accent, "{look}: slots emptied");
            // every packet but LED data is one the look set by hand sends too
            let is_leds = |p: &&Packet| matches!(p[1], 0x58 | 0x59);
            let mut rest = r.log.iter().filter(|p| !is_leds(p));
            assert!(rest.all(|p| h.log.contains(p)), "{look}");
            // LED data: by hand the strip goes dark in one full write and then gets each colour;
            // a restore sends the same full write (command, offset, length) with the colours in
            let leds = |s: &SimState| s.log.iter().filter(is_leds).copied().collect::<Vec<_>>();
            let (by_hand, sent) = (leds(&h), leds(&r));
            assert!(
                sent.len() <= by_hand.len()
                    && sent.iter().zip(&by_hand).all(|(a, b)| a[..5] == b[..5]),
                "{look}: the full-strip write"
            );
            if look == "D_LED2 per LED" {
                let data: Vec<u8> = sent
                    .iter()
                    .flat_map(|p| p[5..5 + usize::from(p[4])].to_vec())
                    .collect();
                let mut want = vec![0; 24 * 3];
                want[..3].copy_from_slice(&[0, 255, 0]); // red, in the saved GRB order
                want[6..9].copy_from_slice(&[0, 0, 255]); // blue
                want[69..].copy_from_slice(&[255, 0, 0]); // green, the last LED
                let (strip, past) = data.split_at(want.len());
                assert_eq!(strip, want);
                assert!(past.iter().all(|&b| b == 0), "dark past the saved count");
            } else {
                assert!(sent.is_empty(), "{look}");
            }
            save_in(SETTINGS, &id, &Default::default()).unwrap();
        }

        // asked while running (a resume, --apply): written again though nothing changed here
        let sim = powered_on();
        run_worker(
            &sim,
            vec![
                set(crate::restore::TOGGLE, Value::Bool(true)),
                mode(Accent, Static),
                mode(DLed2, Static),
                Command::Refresh,
                Command::Restore,
            ],
        );
        // by hand the reset for the accent (#292), its effect and the header's; restored without a
        // sleep in between, the effects again but no reset, so nothing the app sent before the suspend counts as still there
        let log = std::mem::take(&mut sim.lock().unwrap().log);
        let mut once = lighting_reset();
        let white = |zone| encode_effect(zone, &Effect::default());
        let strong = WhiteBalance::Strong.scale([255; 3]);
        let accent = Effect {
            color: strong,
            ..Effect::default()
        };
        once.extend([encode_effect(Accent, &accent), apply(Accent.mask())]);
        once.extend([white(DLed2), apply(DLed2.mask())]);
        let mut again = once[17..19].to_vec();
        again.push(direct_mode(false, false));
        again.extend(&once[19..]);
        assert_eq!(log, [once, again].concat());

        // a reset leaves nothing to restore
        let sim = powered_on();
        run_worker(
            &sim,
            vec![mode(DLed2, Static), set("reset", Value::Trigger)],
        );
        let saved = load_in(SETTINGS, &id);
        assert_eq!(
            saved.into_keys().collect::<Vec<_>>(),
            [crate::restore::TOGGLE]
        );
        save_in(SETTINGS, &id, &Default::default()).unwrap();
    }

    #[test]
    fn writing_back_a_capped_pulse_keeps_the_brighter_value_under_it() {
        let (mut d, log) = logged_driver();
        let mode = |k| mode_index(Zone::ChipsetAccent, Mode::Effect(k));
        d.set("accent.mode", &mode(EffectKind::Pulse)).unwrap();
        d.set("accent.brightness", &Value::Number(100.0)).unwrap();
        d.set("accent.mode", &mode(EffectKind::Static)).unwrap();
        assert_eq!(last_effects(&log)[&0x22][12], 0xff);
        d.set("accent.mode", &mode(EffectKind::Pulse)).unwrap();
        d.set("accent.brightness", &Value::Number(40.0)).unwrap();
        d.set("accent.mode", &mode(EffectKind::Static)).unwrap();
        assert_eq!(last_effects(&log)[&0x22][12], 40);
    }

    #[test]
    fn a_failed_send_in_a_batch_shows_only_what_one_set_at_a_time_would() {
        let (mut d, _) = logged_driver();
        d.freed = Some((d.asleep)()); // no reset due
        d.dev = Some(Box::new(FailAfter {
            log: Log::default(),
            ok: 1,
        }));
        let changes = d.scene(&Scene::Static([9, 9, 9])).changes;
        let (i, _) = d.apply_scene(&changes).unwrap_err();
        let stat = |z| Mode::Effect(EffectKind::Static) == d.zones[zone_index(z)].mode;
        assert_eq!(changes[i].0, "accent.mode");
        assert!(stat(Zone::LedC1), "up to the failed change");
        for z in [Zone::ChipsetAccent, Zone::LedC2, Zone::DLed1, Zone::DLed2] {
            assert_eq!(
                d.zones[zone_index(z)].mode,
                Mode::Unchanged,
                "{z:?} never written"
            );
        }
    }

    #[test]
    fn a_refused_change_in_a_batch_leaves_exactly_the_ones_before_it_shown() {
        // The trait's contract: on Err((i, _)) exactly changes[..i] reached the board.
        let (mut d, log) = logged_driver();
        let mut changes = d.scene(&Scene::Static([1, 2, 3])).changes;
        let bad = changes
            .iter()
            .position(|(id, _)| id == "accent.brightness")
            .unwrap();
        changes[bad].1 = Value::Number(999.0);
        let (i, _) = d.apply_scene(&changes).unwrap_err();
        assert_eq!(i, bad);
        let (mut one, one_log) = logged_driver();
        for (id, v) in &changes[..bad] {
            one.set(id, v).unwrap();
        }
        assert_eq!(
            last_effects(&log),
            last_effects(&one_log),
            "the same as one set at a time"
        );
    }

    /// Fails every send after the first `ok` effect writes, like an unplug mid-scene.
    struct FailAfter {
        log: Log,
        ok: usize,
    }

    impl FeatureIo for FailAfter {
        fn send_feature(&self, report: &[u8]) -> io::Result<()> {
            let mut l = self.log.0.lock().unwrap();
            let effects = l
                .iter()
                .filter(|p| (CMD_EFFECT_BASE..CMD_APPLY).contains(&p[1]))
                .count();
            if effects >= self.ok && (CMD_EFFECT_BASE..CMD_APPLY).contains(&report[1]) {
                return Err(io::Error::new(io::ErrorKind::NotFound, "unplugged"));
            }
            l.push(report.to_vec());
            Ok(())
        }
        fn get_feature(&self, buf: &mut [u8]) -> io::Result<usize> {
            FakeIo::ok().get_feature(buf)
        }
    }

    #[test]
    fn a_failed_send_in_a_batch_names_the_first_change_that_didnt_reach_the_board() {
        let (mut d, _) = logged_driver();
        d.freed = Some((d.asleep)()); // no reset due
        let log = Log::default();
        d.dev = Some(Box::new(FailAfter {
            log: log.clone(),
            ok: 1,
        }));
        let changes = d.scene(&Scene::Static([9, 9, 9])).changes;
        let (i, e) = d.apply_scene(&changes).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "the device's own error");
        // The first zone (LED_C1) was written whole; the accent's write failed.
        let accent = changes
            .iter()
            .position(|(id, _)| id.starts_with("accent."))
            .unwrap();
        assert_eq!(i, accent);
        let (mut one, one_log) = logged_driver();
        for (id, v) in &changes[..i] {
            one.set(id, v).unwrap();
        }
        assert_eq!(
            last_effects(&log),
            last_effects(&one_log),
            "exactly changes[..i] shown"
        );
        assert!(d.dev.is_none(), "dropped, like a failed set");
    }

    #[test]
    fn sends_keep_the_switch_wait_and_effect_pacing() {
        let mut d = driver();
        d.calibration_loaded = true;
        d.save_calibration = false;
        d.sleep = record_sleep;
        d.dev = Some(FakeIo::ok());
        let stat = mode_index(Zone::DLed1, Mode::Effect(EffectKind::Static));
        d.set("d_led1.mode", &stat).unwrap(); // cc 32 00, effect, apply
        d.set("d_led1.color", &Value::Color([1, 2, 3])).unwrap(); // a second effect at once
        let sleeps = SLEEPS.with(|s| s.borrow().clone());
        assert!(
            sleeps.contains(&Duration::from_millis(50)),
            "the wait after cc 32: {sleeps:?}"
        );
        assert!(
            sleeps.iter().any(|w| *w > Duration::ZERO
                && *w <= Duration::from_millis(100)
                && *w != Duration::from_millis(50)),
            "the second effect write waits out the 100 ms limit: {sleeps:?}"
        );
    }

    #[test]
    fn leaving_per_led_restores_the_effect_slot() {
        let mut d = driver();
        d.plan("d_led1.mode", &mode_index(Zone::DLed1, Mode::Direct))
            .unwrap();
        let p = d
            .plan(
                "d_led1.mode",
                &mode_index(Zone::DLed1, Mode::Effect(EffectKind::Random)),
            )
            .unwrap();
        assert_eq!(p[0], direct_mode(false, false));
        assert_eq!((p[1][1], p[1][11]), (0x25, 8));
        assert_eq!(p[2], apply(0x20));
    }

    /// Live, read-only: sends only `cc 60` and a get-feature.
    /// `cargo test --lib live_info -- --ignored --nocapture` (check `pgrep -a openrgb` first).
    #[test]
    #[ignore]
    fn live_info() {
        let mut devices = probe().unwrap();
        assert_eq!(devices.len(), 1, "expected one 048d:5702 controller");
        for c in devices[0].controls().unwrap() {
            println!("{} = {:?}", c.id, c.kind);
        }
    }

    fn parse_value(v: &str) -> Value {
        let rgb = |h: &str| {
            let n = u32::from_str_radix(h, 16).unwrap();
            [(n >> 16) as u8, (n >> 8) as u8, n as u8]
        };
        let (kind, arg) = v.split_once(':').unwrap();
        match kind {
            "i" => Value::Index(arg.parse().unwrap()),
            "n" => Value::Number(arg.parse().unwrap()),
            "b" => Value::Bool(arg == "1"),
            "c" => Value::Color(rgb(arg)),
            "count" => Value::LedCount(arg.parse().unwrap()),
            "led" => {
                let (i, c) = arg.split_once(':').unwrap();
                Value::LedColor(i.parse().unwrap(), rgb(c))
            }
            _ => panic!("unknown value {v}"),
        }
    }

    /// Visual session with the user: writes to the board, one step per run.
    /// `RGBGUI_LIVE_WRITE=devices::gigabyte_fusion2::tests::fusion2_session FUSION2_SET='led_c1.mode=i:1;led_c1.color=c:ff0000' cargo test --lib fusion2_session -- --ignored --nocapture`
    /// Without the opt-in it opens nothing, so a bare `cargo test -- --ignored` stays read-only (#35).
    /// Raw steps: `raw_slot=<s>:on|off`, `raw_static=<zone key>:<rrggbb>:<0..255>`, `cal_dled2=<ORDER>`.
    /// Add `FUSION2_DRY=1` to print the packets instead of sending them.
    /// As a unit-test build it loads no saved calibration and saves only to the private test
    /// store (#50), so counts set here don't reach the user's calibration file.
    #[test]
    #[ignore]
    fn fusion2_session() {
        // FUSION2_DRY=1 prints the packets the steps would send and opens nothing (no opt-in
        // needed): what `set` sends to a board with the live 0x60 block recorded above, whose
        // accent isn't freed yet.
        let dry = std::env::var_os("FUSION2_DRY").is_some();
        if !dry
            && !crate::devices::live_write_opt_in(
                "devices::gigabyte_fusion2::tests::fusion2_session",
            )
        {
            return;
        }
        let (mut d, log) = if dry {
            logged_driver()
        } else {
            let node = hidraw::find(VENDOR_ID, PRODUCT_ID)
                .into_iter()
                .next()
                .expect("no 048d:5702");
            let mut d = Fusion2::real(node);
            d.open().unwrap();
            (d, Log::default())
        };
        let show = |p: &[u8]| {
            let n = PACKET_LEN - p.iter().rev().take_while(|&&b| b == 0).count();
            let bytes: Vec<String> = p[..n.max(2)].iter().map(|b| format!("{b:02x}")).collect();
            println!("dry: {} (rest zero)", bytes.join(" "));
        };
        for step in std::env::var("FUSION2_SET")
            .unwrap_or_default()
            .split(';')
            .filter(|s| !s.is_empty())
        {
            let (id, v) = step.split_once('=').unwrap();
            // Raw steps go through send_all, so they keep the effect pacing and 0x32 wait.
            if id == "raw_slot" {
                // `<slot>:on` lights an unmapped slot (0, 3, 7) white; `<slot>:off` clears any slot (type 0).
                let (slot, on) = v.split_once(':').unwrap();
                let slot: u8 = slot.parse().unwrap();
                assert!(
                    slot < 8 && (on == "off" || [0, 3, 7].contains(&slot)),
                    "raw_slot {v} not allowed"
                );
                let mut p = packet(CMD_EFFECT_BASE + slot);
                if on == "on" {
                    put_u32(&mut p, 2, 1 << slot);
                    p[11] = 1;
                    p[12] = MAX_BRIGHTNESS;
                    p[14..17].copy_from_slice(&[255, 255, 255]);
                }
                d.send_all(&[p, apply(1 << slot)]).unwrap();
            } else if id == "raw_static" {
                // `<zone key>:<rrggbb>:<brightness byte>`: static colour with a raw brightness byte, for the
                // brightness-scale check and restoring OpenRGB's 255.
                let mut it = v.split(':');
                let (key, rgb, b) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
                let zone = Zone::ALL[ZONE_KEYS.iter().position(|k| *k == key).unwrap()];
                let Value::Color(color) = parse_value(&format!("c:{rgb}")) else {
                    unreachable!()
                };
                let mut p = encode_effect(
                    zone,
                    &Effect {
                        color,
                        brightness: 100,
                        ..Default::default()
                    },
                );
                p[12] = b.parse().unwrap();
                d.send_all(&[p, apply(zone.mask())]).unwrap();
            } else if id == "cal_dled2" {
                // `0x33` field-order check: change only D_LED2's word, then compare `0x60` bytes 40..64.
                let dump = |d: &Fusion2| {
                    let i = read_info(d.dev.as_deref().unwrap()).unwrap();
                    let c = i.calibration;
                    println!(
                        "0x60 cal: spare0 {:08x} dled1 {:08x} dled2 {:08x} main {:08x} spare1 {:08x}",
                        c.spare0, c.d_led1, c.d_led2, c.mainboard, c.spare1
                    );
                };
                let order = ColorOrder::ALL
                    .into_iter()
                    .find(|o| format!("{o:?}").eq_ignore_ascii_case(v))
                    .expect("cal_dled2=<ORDER>");
                if dry {
                    let info = d.info.as_ref().unwrap();
                    show(&encode_calibration_change(info, CalWord::DLed2, order).unwrap());
                } else {
                    dump(&d);
                    d.headers[1].order = Some(order);
                    d.write_order_unchecked(Header::DLed2).unwrap();
                    dump(&d);
                }
            } else {
                d.set(id, &parse_value(v)).unwrap();
            }
            log.0.lock().unwrap().drain(..).for_each(|p| show(&p));
            println!("{} {step}", if dry { "dry" } else { "sent" });
        }
    }
}
