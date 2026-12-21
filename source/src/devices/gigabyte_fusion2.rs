//! Gigabyte RGB Fusion 2 USB (ITE IT5701/IT5702, `048d:5702`) on the Z790 AORUS ELITE DDR4.
//!
//! Pure protocol layer: every packet is a 64-byte feature report with ID `0xCC`.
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
/// Vendor scale (Gigabyte app, liquidctl and SignalRGB captures never exceed 100).
pub const MAX_BRIGHTNESS: u8 = 100;

pub type Packet = [u8; PACKET_LEN];

const CMD_EFFECT_BASE: u8 = 0x20; // 0x20..=0x27, one per slot
const CMD_APPLY: u8 = 0x28;
const CMD_BEAT: u8 = 0x31;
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
    CMD_BEAT,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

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

    /// Byte index of (r, g, b) inside a 3-byte LED triple.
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
        t[ri as usize] = c.r;
        t[gi as usize] = c.g;
        t[bi as usize] = c.b;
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

    pub fn firmware_version(&self) -> String {
        let [a, b, c, d] = self.firmware;
        format!("{a}.{b}.{c}.{d}")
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
    /// Addressable headers only. Parameters from OpenRGB; pending a visual check.
    Wave,
    /// Parameters from OpenRGB; pending a visual check.
    Random,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Effect {
    pub kind: EffectKind,
    pub color: Rgb,
    /// 0..=100, clamped.
    pub brightness: u8,
    pub speed: Speed,
}

/// Periods p0..p3 (ms) and params [30..34) per speed step, from captures of Gigabyte's app (liquidctl).
fn timing(kind: EffectKind, speed: Speed) -> ([u16; 4], [u8; 4]) {
    let s = speed as usize;
    match kind {
        EffectKind::Off | EffectKind::Static => ([0; 4], [0; 4]),
        EffectKind::Pulse => {
            let p0 = [1600, 1400, 1200, 1000, 900, 800][s];
            ([p0, p0, [800, 700, 500, 500, 450, 400][s], 0], [0, 1, 0, 0])
        }
        EffectKind::Flash => (
            [100, 100, [2400, 2192, 2000, 1800, 1600, 1400][s], 0],
            [0, 1, 1, 0],
        ),
        EffectKind::DoubleFlash => (
            [100, 100, [2600, 2400, 2192, 2000, 1800, 1600][s], 0],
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
        // OpenRGB formula floor(((k+1)^2 + (k+1) + 10) * 5 / 2) at k = 9, 7, 5, 3, 1, 0.
        EffectKind::Wave => ([[300, 205, 130, 75, 40, 30][s], 0, 0, 0], [7, 1, 0, 0]),
        EffectKind::Random => ([100, 0, 0, 0], [1, 5, 0, 0]),
    }
}

fn effect_type(kind: EffectKind) -> u8 {
    match kind {
        EffectKind::Off => 0,
        EffectKind::Static => 1,
        EffectKind::Pulse => 2,
        EffectKind::Flash | EffectKind::DoubleFlash => 3,
        EffectKind::ColorCycle => 4,
        EffectKind::Wave => 6,
        EffectKind::Random => 8,
    }
}

/// `cc 2i`: stage an effect on one zone. Takes effect on [`apply`].
pub fn encode_effect(zone: Zone, e: &Effect) -> Packet {
    let mut p = packet(CMD_EFFECT_BASE + zone.slot());
    if e.kind == EffectKind::Off {
        return p; // An all-zero body clears the slot (type 0).
    }
    put_u32(&mut p, 2, zone.mask());
    p[11] = effect_type(e.kind);
    p[12] = e.brightness.min(MAX_BRIGHTNESS);
    p[14..17].copy_from_slice(&[e.color.b, e.color.g, e.color.r]);
    let (periods, params) = timing(e.kind, e.speed);
    for (i, v) in periods.into_iter().enumerate() {
        put_u16(&mut p, 22 + 2 * i, v);
    }
    p[30..34].copy_from_slice(&params);
    p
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

/// `cc 31 00`: switch the firmware's audio-beat mode off. There's deliberately no "on".
pub fn beat_off() -> Packet {
    packet(CMD_BEAT)
}

/// `cc 33`: write all colour-order calibration words. Words not being changed must be
/// passed through from [`Info::calibration`] so nothing is erased.
pub fn encode_calibration(c: &Calibration) -> Packet {
    let mut p = packet(CMD_CALIBRATION);
    put_u32(&mut p, 2, c.d_led1);
    put_u32(&mut p, 6, c.d_led2);
    put_u32(&mut p, 10, c.mainboard);
    put_u32(&mut p, 14, c.spare0);
    put_u32(&mut p, 18, c.spare1);
    p
}

/// `cc 34`: set the length classes. The four registers this board doesn't use are kept
/// exactly as `current` read them.
pub fn encode_lengths(d_led1: LengthClass, d_led2: LengthClass, current: &Info) -> Packet {
    let mut n = current.length_nibbles;
    n[0] = d_led1 as u8;
    n[1] = d_led2 as u8;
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
            _ if i >= n => Rgb::default(),
            _ if i + 1 == n => Rgb::new(255, 0, 0),
            _ if (i + 1) % 10 == 0 => Rgb::new(0, 0, 255),
            _ => Rgb::new(24, 24, 24),
        })
        .collect()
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
        assert_eq!(i.firmware_version(), "3.5.2.0");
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
            color: Rgb::new(0xff, 0x21, 0x00),
            brightness: 90,
            speed: Speed::Normal,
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
            color: Rgb::new(1, 2, 3),
            brightness: 100,
            speed: Speed::Normal,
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
            color: Rgb::new(0, 0, 0xff),
            brightness: 100,
            speed: Speed::Slowest,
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
            color: Rgb::default(),
            brightness: 100,
            speed: Speed::Ludicrous,
        };
        expect(
            &encode_effect(Zone::ChipsetAccent, &e),
            "cc 22 04 00 00 00 00 00 00 00 00 04 64 00 00 00 00 00 00 00 00 00 \
             cc 01 68 01 00 00 00 00 07 00 00",
        );
    }

    #[test]
    fn brightness_is_clamped_to_vendor_scale() {
        let e = Effect {
            kind: EffectKind::Static,
            color: Rgb::default(),
            brightness: 255,
            speed: Speed::Normal,
        };
        assert_eq!(encode_effect(Zone::LedC1, &e)[12], 100);
    }

    #[test]
    fn off_clears_the_slot() {
        let e = Effect {
            kind: EffectKind::Off,
            color: Rgb::new(9, 9, 9),
            brightness: 50,
            speed: Speed::Normal,
        };
        expect(&encode_effect(Zone::DLed2, &e), "cc 26");
    }

    #[test]
    fn wave_and_random() {
        let e = Effect {
            kind: EffectKind::Wave,
            color: Rgb::default(),
            brightness: 100,
            speed: Speed::Slowest,
        };
        let p = encode_effect(Zone::DLed1, &e);
        assert_eq!(
            (p[11], &p[22..24], &p[30..34]),
            (6, &[0x2c, 0x01][..], &[7, 1, 0, 0][..])
        );
        let e = Effect {
            kind: EffectKind::Random,
            ..e
        };
        let p = encode_effect(Zone::DLed1, &e);
        assert_eq!(
            (p[11], &p[22..24], &p[30..34]),
            (8, &[100, 0][..], &[1, 5, 0, 0][..])
        );
    }

    #[test]
    fn apply_direct_and_beat() {
        let all = Zone::ALL.iter().fold(0, |m, z| m | z.mask());
        assert_eq!(all, 0x76);
        expect(&apply(all), "cc 28 76");
        expect(&apply(0xff), "cc 28 ff");
        expect(&direct_mode(true, true), "cc 32 03");
        expect(&direct_mode(false, true), "cc 32 02");
        expect(&beat_off(), "cc 31");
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
        b[9] = 0x31; // unused registers must survive the write
        let info = Info::decode(&b).unwrap();
        expect(
            &encode_lengths(LengthClass::Upto64, LengthClass::Upto1024, &info),
            "cc 34 41 31 00",
        );
    }

    #[test]
    fn frame_chunks_and_orders_bytes() {
        let leds: Vec<Rgb> = (0..20).map(|i| Rgb::new(i, 0x80, 0xf0)).collect();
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
        let f = encode_frame(Header::DLed1, &vec![Rgb::default(); 2000], ColorOrder::Grb);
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
        assert_eq!(f[0], Rgb::new(24, 24, 24));
        assert_eq!(f[9], Rgb::new(0, 0, 255));
        assert_eq!(f[11], Rgb::new(255, 0, 0));
        assert_eq!(f[12..], [Rgb::default(); 3]);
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
}
