//! Kingston HyperX Fury and FURY Beast DDR4 RGB (legacy 0x27 protocol) driver (#8).
//!
//! All DIMMs share one controller address, 0x27, on the chipset SMBus. Every access is an
//! SMBus write-byte-data `(0x27, register, value)`, wrapped in a frame:
//! `E1←01` (start), payload, `E1←02` (end), `E1←03` (apply).
//! Register numbers here are command bytes sent to 0x27, never bus addresses.
//!
//! Safety: `encode` only emits registers on the allowlist (`writable`), and the driver refuses
//! to send anything else. Readback isn't known to work, so the state lives on the host.

use crate::model::{
    Control, Device, DeviceKind, Kind, Reconnect, Scene, ScenePlan, Value, apply, refusal,
};
use crate::transport::i2c::{self, Adapter, I2c};
use std::{fs, io, thread, time::Duration};

/// The controller's SMBus address.
pub const ADDR: u8 = 0x27;
/// Colour blocks; the SPD slot index (`spd_addr - 0x50`) selects one.
pub const BLOCKS: u8 = 4;
pub const LEDS_PER_BLOCK: u8 = 5;
/// Brightness registers take 0–100.
pub const MAX_BRIGHTNESS: u8 = 100;

const REG_APPLY: u8 = 0xE1;
const REG_MODE1: u8 = 0xE3;
const REG_MODE2: u8 = 0xE4;
const REG_MODE3: u8 = 0xE5;
const REG_TIMER: u8 = 0xD1;
const REG_ON: u8 = 0xD3;
const REG_CHANGE: u8 = 0xD5;
const REG_FADE_IN: u8 = 0xD7;
const REG_FADE_OUT: u8 = 0xD9;
const REG_OFF: u8 = 0xDB;
const REG_EFFECT_BRIGHTNESS: u8 = 0xDD;
const REG_DELAY: u8 = 0xEA;
const REG_EFFECT_RGB: u8 = 0xEC;

/// One SMBus write-byte-data to [`ADDR`]: `(register, value)`.
pub type Write = (u8, u8);
pub type Rgb = [u8; 3];

/// A colour and its 0–100 brightness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Led {
    pub color: Rgb,
    pub brightness: u8,
}

/// Global effects. Times are in the controller's 16-bit units, probably milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Wiki only (E3←01); no implementation has sent it yet.
    Off,
    Static {
        color: Rgb,
        brightness: u8,
    },
    Bounce {
        color: Rgb,
        brightness: u8,
        timer: u16,
    },
    Breathing {
        color: Rgb,
        brightness: u8,
        fade_in: u16,
        fade_out: u16,
        off: u16,
    },
    Blink {
        color: Rgb,
        brightness: u8,
        on: u16,
        off: u16,
    },
    Heartbeat {
        color: Rgb,
        brightness: u8,
        on: u16,
        off: u16,
        delay: u16,
    },
    Comet {
        color: Rgb,
        brightness: u8,
        timer: u16,
    },
    /// Comet's E4 value written to E3: the comet takes a new colour on each pass (#44 live).
    RandomComet {
        brightness: u8,
        timer: u16,
    },
    /// Blink in the next rainbow colour each time, lit and dark for `timer` each (#71 live).
    RandomBlink {
        brightness: u8,
        timer: u16,
    },
    /// Bounce that takes a new colour at each end (#71 live).
    RandomBounce {
        brightness: u8,
        timer: u16,
    },
    Cycle {
        brightness: u8,
        on: u16,
        change: u16,
    },
    Rainbow {
        brightness: u8,
        timer: u16,
    },
}

impl Effect {
    /// Slow and fast ends of each effect's time range, from the OpenRGB wiki: `(slow, fast)`.
    pub const BOUNCE_TIMER: (u16, u16) = (2000, 100);
    pub const BREATHING_FADE: (u16, u16) = (2000, 500);
    pub const BLINK_OFF: (u16, u16) = (2000, 500);
    pub const BLINK_ON: u16 = 2000;
    pub const HEARTBEAT_ON_OFF: (u16, u16) = (2000, 500);
    pub const HEARTBEAT_DELAY: u16 = 1000;
    pub const COMET_TIMER: (u16, u16) = (2000, 100);
    pub const CYCLE_ON_CHANGE: (u16, u16) = (1500, 250);
    pub const RAINBOW_TIMER: (u16, u16) = (2000, 100);
}

/// Per-LED modes, written to Mode Control 3 (E5). Breathing stays dark on the DIMMs (#71), and
/// Heartbeat was never sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Independent {
    Static = 0x21,
    /// The LED colours move down the DIMM, towards LED 5 (#71 live).
    ChaseDown = 0x22,
    /// The same, up towards LED 1.
    ChaseUp = 0x23,
    Breathing = 0x24,
    Blink = 0x25,
    Heartbeat = 0x26,
}

/// Whether the driver may write `reg`: the documented registers only.
/// E2 (Mode Control 0) is left out until its values are known.
pub const fn writable(reg: u8) -> bool {
    let colour = matches!(reg, 0x11..=0x1F | 0x41..=0x4F | 0x71..=0x7F | 0xA1..=0xAF);
    // brightness: 0x21 + 0x30·block + 3·led
    let brightness = matches!(reg, 0x21..=0x2D | 0x51..=0x5D | 0x81..=0x8D | 0xB1..=0xBD)
        && (reg & 0x0F) % 3 == 1; // 0x?1, 0x?4, 0x?7, 0x?A, 0x?D
    let global = matches!(reg, 0xD1..=0xDD | 0xE1 | 0xE3..=0xE5 | 0xEA..=0xEE);
    colour || brightness || global
}

/// The colour (R, G, B) and brightness registers of one LED.
/// `None` when the block or LED is out of range.
pub fn led_regs(block: u8, led: u8) -> Option<[u8; 4]> {
    if block >= BLOCKS || led >= LEDS_PER_BLOCK {
        return None;
    }
    let r = 0x11 + 0x30 * block + 3 * led;
    Some([r, r + 1, r + 2, 0x21 + 0x30 * block + 3 * led])
}

fn frame(payload: Vec<Write>) -> Vec<Write> {
    let mut w = vec![(REG_APPLY, 0x01)];
    w.extend(payload);
    w.extend([(REG_APPLY, 0x02), (REG_APPLY, 0x03)]);
    debug_assert!(w.iter().all(|&(r, _)| writable(r)));
    w
}

fn time(reg: u8, t: u16) -> [Write; 2] {
    let [msb, lsb] = t.to_be_bytes();
    [(reg, msb), (reg + 1, lsb)]
}

/// Every timer pair at `t`, with no delay: the shape the effects of #71 were seen in. Which pair
/// drives which of them is unknown, so all get the same time.
fn all_timers(t: u16) -> Vec<Write> {
    [
        time(REG_TIMER, t),
        time(REG_ON, t),
        time(REG_CHANGE, t),
        time(REG_FADE_IN, t),
        time(REG_FADE_OUT, t),
        time(REG_OFF, t),
        time(REG_DELAY, 0),
    ]
    .concat()
}

fn colour(c: Rgb, brightness: u8) -> [Write; 4] {
    [
        (REG_EFFECT_RGB, c[0]),
        (REG_EFFECT_RGB + 1, c[1]),
        (REG_EFFECT_RGB + 2, c[2]),
        (REG_EFFECT_BRIGHTNESS, brightness.min(MAX_BRIGHTNESS)),
    ]
}

/// The framed writes that switch every DIMM to `effect`. Like OpenRGB and enaix, two frames:
/// the mode and its timers, then the colour and brightness.
// shortcut: a single combined frame is untested on hardware; merge the frames once checked by eye.
pub fn encode(effect: Effect) -> Vec<Write> {
    use Effect::*;
    let (mut m, mut c) = (Vec::new(), Vec::new());
    match effect {
        Off => m.push((REG_MODE1, 0x01)),
        Static { color, brightness } => {
            m.push((REG_MODE2, 0x09));
            c.extend(colour(color, brightness));
        }
        Bounce {
            color,
            brightness,
            timer,
        } => {
            m.push((REG_MODE2, 0x02));
            m.extend(time(REG_TIMER, timer));
            c.extend(colour(color, brightness));
        }
        Breathing {
            color,
            brightness,
            fade_in,
            fade_out,
            off,
        } => {
            m.push((REG_MODE2, 0x03));
            m.extend(time(REG_FADE_IN, fade_in));
            m.extend(time(REG_FADE_OUT, fade_out));
            m.extend(time(REG_OFF, off));
            c.extend(colour(color, brightness));
        }
        Blink {
            color,
            brightness,
            on,
            off,
        } => {
            m.push((REG_MODE2, 0x06));
            m.extend(time(REG_OFF, off));
            m.extend(time(REG_ON, on));
            c.extend(colour(color, brightness));
        }
        Heartbeat {
            color,
            brightness,
            on,
            off,
            delay,
        } => {
            m.push((REG_MODE2, 0x07));
            m.extend(time(REG_OFF, off));
            m.extend(time(REG_ON, on));
            m.extend(time(REG_DELAY, delay));
            c.extend(colour(color, brightness));
        }
        Comet {
            color,
            brightness,
            timer,
        } => {
            m.push((REG_MODE2, 0x08));
            m.extend(time(REG_TIMER, timer));
            c.extend(colour(color, brightness));
        }
        RandomComet { brightness, timer } => {
            m.push((REG_MODE1, 0x08));
            m.extend(time(REG_TIMER, timer));
            c.push((REG_EFFECT_BRIGHTNESS, brightness.min(MAX_BRIGHTNESS)));
        }
        RandomBlink { brightness, timer } => {
            m.push((REG_MODE1, 0x06));
            m.extend(all_timers(timer));
            c.push((REG_EFFECT_BRIGHTNESS, brightness.min(MAX_BRIGHTNESS)));
        }
        RandomBounce { brightness, timer } => {
            m.push((REG_MODE1, 0x02));
            m.extend(all_timers(timer));
            c.push((REG_EFFECT_BRIGHTNESS, brightness.min(MAX_BRIGHTNESS)));
        }
        // DD on the E3 modes is in the wiki ("speed, brightness") but no implementation sends it.
        Cycle {
            brightness,
            on,
            change,
        } => {
            m.push((REG_MODE1, 0x04));
            m.extend(time(REG_ON, on));
            m.extend(time(REG_CHANGE, change));
            c.push((REG_EFFECT_BRIGHTNESS, brightness.min(MAX_BRIGHTNESS)));
        }
        Rainbow { brightness, timer } => {
            m.push((REG_MODE1, 0x05));
            m.extend(time(REG_TIMER, timer));
            c.push((REG_EFFECT_BRIGHTNESS, brightness.min(MAX_BRIGHTNESS)));
        }
    }
    let mut w = frame(m);
    if !c.is_empty() {
        w.extend(frame(c));
    }
    w
}

/// The factory default: Rainbow at its documented timer, then full brightness. DD carries over
/// between modes, so without the brightness frame a reset after brightness 0 stays dark (seen
/// on the DIMMs, #8). "Reset to factory" and the restore baseline.
pub fn encode_factory() -> Vec<Write> {
    let mut w = frame(
        [
            &[(REG_MODE1, 0x05)][..],
            &time(REG_TIMER, Effect::RAINBOW_TIMER.0),
        ]
        .concat(),
    );
    w.extend(frame(vec![(REG_EFFECT_BRIGHTNESS, MAX_BRIGHTNESS)]));
    w
}

/// The framed writes for a per-LED mode (FURY CTRL's "Five Color"): the E5 mode frame, then
/// the LED frame. `blocks` pairs a block (SPD slot index 0–3) with its five LEDs; out-of-range
/// blocks are skipped. The moving modes also need their timers: `encode_per_led_blink`,
/// `encode_per_led_chase`.
pub fn encode_independent(mode: Independent, blocks: &[(u8, [Led; 5])]) -> Vec<Write> {
    let mut p = Vec::new();
    for &(block, leds) in blocks {
        for (n, led) in (0..).zip(leds) {
            let Some([r, g, b, bri]) = led_regs(block, n) else {
                break;
            };
            p.extend([
                (r, led.color[0]),
                (g, led.color[1]),
                (b, led.color[2]),
                (bri, led.brightness.min(MAX_BRIGHTNESS)),
            ]);
        }
    }
    let mut w = frame(vec![(REG_MODE3, mode as u8)]);
    w.extend(frame(p));
    w
}

/// Per-LED Blink (E5←25), in the shape seen blinking on both DIMMs in #44: the mode frame with
/// every timer pair, the LED frame, then DD. The pairs other than on (D3/D4) and off (DB/DC)
/// keep the live step's values. `on` and `off` drive it, seen at 2 s and at 0.5 s (#69).
pub fn encode_per_led_blink(
    on: u16,
    off: u16,
    brightness: u8,
    blocks: &[(u8, [Led; 5])],
) -> Vec<Write> {
    let timers = [
        time(REG_TIMER, 0x01F4),
        time(REG_ON, on),
        time(REG_CHANGE, 0x03E8),
        time(REG_FADE_IN, 0),
        time(REG_FADE_OUT, 0),
        time(REG_OFF, off),
        time(REG_DELAY, 0),
    ]
    .concat();
    encode_per_led_timed(Independent::Blink, timers, brightness, blocks)
}

/// Per-LED chase, `ChaseDown` or `ChaseUp`, one LED per `timer`, in the shape seen moving on both
/// DIMMs in #71.
pub fn encode_per_led_chase(
    mode: Independent,
    timer: u16,
    brightness: u8,
    blocks: &[(u8, [Led; 5])],
) -> Vec<Write> {
    encode_per_led_timed(mode, all_timers(timer), brightness, blocks)
}

/// A moving per-LED mode: the mode frame with its `timers`, the LED frame, then DD.
fn encode_per_led_timed(
    mode: Independent,
    timers: Vec<Write>,
    brightness: u8,
    blocks: &[(u8, [Led; 5])],
) -> Vec<Write> {
    let mut w = encode_independent(mode, blocks);
    // The mode frame is E1←01, E5←mode, E1←02, E1←03: the timers go after the mode.
    w.splice(2..2, timers);
    w.extend(frame(vec![(
        REG_EFFECT_BRIGHTNESS,
        brightness.min(MAX_BRIGHTNESS),
    )]));
    w
}

/// `writes` without the registers `drop` picks, and without frames left empty by that. Leaves
/// values the host doesn't know unwritten instead of inventing them.
pub fn without(writes: &[Write], drop: impl Fn(u8) -> bool) -> Vec<Write> {
    let kept: Vec<Write> = writes
        .iter()
        .copied()
        .filter(|&(r, _)| r == REG_APPLY || !drop(r))
        .collect();
    let mut out = Vec::new();
    for f in kept.split_inclusive(|&w| w == (REG_APPLY, 0x03)) {
        if f.iter().any(|&(r, _)| r != REG_APPLY) {
            out.extend_from_slice(f);
        }
    }
    out
}

/// The chipset SMBus adapters the DIMMs sit on, by name and PCI id.
// shortcut: Intel 700-series (8086:7a23) only, the board this was verified on; add other chipsets' SMBus ids as they are tested.
pub fn adapters() -> Vec<Adapter> {
    i2c::adapters()
        .into_iter()
        .filter(|a| {
            a.name.starts_with("SMBus I801 adapter")
                && a.pci
                    .is_some_and(|p| (p.vendor, p.device) == (0x8086, 0x7a23))
        })
        .collect()
}

/// The adapter's bus number N, from `/dev/i2c-N`.
pub fn bus_number(adapter: &Adapter) -> Option<u32> {
    adapter
        .dev
        .file_name()?
        .to_str()?
        .strip_prefix("i2c-")?
        .parse()
        .ok()
}

/// The SPD of the DIMM at `spd_addr`, from the kernel's ee1004 sysfs file. Never touches the bus
/// directly: the kernel driver owns the SPD and its page select.
pub fn read_spd(bus: u32, spd_addr: u8) -> io::Result<Vec<u8>> {
    fs::read(format!("/sys/bus/i2c/devices/{bus}-{spd_addr:04x}/eeprom"))
}

/// Whether `reg` takes a 0–100 brightness.
fn is_brightness(reg: u8) -> bool {
    reg == REG_EFFECT_BRIGHTNESS
        || (writable(reg) && reg < 0xC0 && (reg & 0x0F) % 3 == 1 && (reg >> 4) % 3 == 2)
}

/// Checks a whole write list before any of it goes out: every register on the allowlist and
/// every brightness within 0–100.
pub fn check(writes: &[Write]) -> io::Result<()> {
    match writes
        .iter()
        .find(|&&(r, v)| !writable(r) || (is_brightness(r) && v > MAX_BRIGHTNESS))
    {
        Some(&(r, v)) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing write {r:#04x}={v:#04x}"),
        )),
        None => Ok(()),
    }
}

/// The SMBus access the driver needs: the real [`I2c`] handle, or a fake in tests.
pub trait Bus: Send {
    fn read_byte_data(&self, reg: u8) -> io::Result<u8>;
    fn write_byte_data(&self, reg: u8, value: u8) -> io::Result<()>;
}

impl Bus for I2c {
    fn read_byte_data(&self, reg: u8) -> io::Result<u8> {
        I2c::read_byte_data(self, reg)
    }
    fn write_byte_data(&self, reg: u8, value: u8) -> io::Result<()> {
        I2c::write_byte_data(self, reg, value)
    }
}

/// Sends `writes` to [`ADDR`] in order, after `check`. Stops at the first error, no retry.
pub fn send(bus: &dyn Bus, writes: &[Write]) -> io::Result<()> {
    check(writes)?;
    for &(r, v) in writes {
        bus.write_byte_data(r, v)?;
    }
    Ok(())
}

/// How many times `send_repeated` sends each change.
///
/// Workaround, not a fix: one DIMM sometimes misses part of a send (#44 live run: a colour
/// frame once, a burst of LED writes once), and the other DIMM's ACK on the shared address
/// hides it. Every write sets an absolute value, so a second pass is harmless, and a repeat
/// healed the loss. The cause was never found: it would save about 50 ms per change (#64).
pub const PASSES: usize = 2;
/// Sleep after each apply (`E1←03`) inside a pass.
pub const APPLY_PAUSE: Duration = Duration::from_millis(20);
/// Sleep between passes, so a loss that comes in bursts is unlikely to hit both.
pub const PASS_GAP: Duration = Duration::from_millis(50);

/// `writes` [`PASSES`] times over, each write with the sleep after it: [`APPLY_PAUSE`] after an
/// apply, [`PASS_GAP`] at the end of a pass, nothing after the last write.
pub fn schedule(writes: &[Write]) -> Vec<(Write, Duration)> {
    let mut out = Vec::with_capacity(writes.len() * PASSES);
    for pass in 0..PASSES {
        for (i, &w) in writes.iter().enumerate() {
            let sleep = match (i + 1 == writes.len(), pass + 1 == PASSES) {
                (true, true) => Duration::ZERO,
                (true, false) => PASS_GAP,
                _ if w == (REG_APPLY, 0x03) => APPLY_PAUSE,
                _ => Duration::ZERO,
            };
            out.push((w, sleep));
        }
    }
    out
}

/// Sends `writes` by [`schedule`] through `write`, sleeping with `sleep`. Stops at the first
/// error, no retry.
fn deliver(
    writes: &[Write],
    mut write: impl FnMut(Write) -> io::Result<()>,
    mut sleep: impl FnMut(Duration),
) -> io::Result<()> {
    for (w, d) in schedule(writes) {
        write(w)?;
        if !d.is_zero() {
            sleep(d);
        }
    }
    Ok(())
}

/// Sends `writes` to [`ADDR`] by [`schedule`], after `check`. Stops at the first error.
pub fn send_repeated(bus: &dyn Bus, writes: &[Write]) -> io::Result<()> {
    check(writes)?;
    deliver(writes, |(r, v)| bus.write_byte_data(r, v), thread::sleep)
}

/// The controller answers a register read with the register's own number (dossier §8). A
/// read-only fingerprint, checked on a data register before any write.
pub fn echoes(bus: &dyn Bus) -> io::Result<bool> {
    Ok(bus.read_byte_data(REG_EFFECT_RGB)? == REG_EFFECT_RGB)
}

/// What the SPD (read from the kernel's ee1004 `eeprom` file, never from the bus) says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dimm {
    pub part: String,
}

/// A Kingston DDR4 module with a HyperX/FURY part number and OpenRGB's flag for Fury
/// (manufacturer-specific byte 6, SPD byte 359, is 1), or `None`: Predator was never tried here.
/// Fury sticks without lights look the same in the SPD; only [`echoes`] tells them apart (#625).
pub fn identify(spd: &[u8]) -> Option<Dimm> {
    if spd.len() < 384 || spd[2] != 0x0C || spd[320..322] != [0x01, 0x98] {
        return None;
    }
    let part = String::from_utf8_lossy(&spd[329..349]).trim().to_string();
    let named = ["KF", "KHX", "HX"].iter().any(|p| part.starts_with(p));
    (named && spd[359] == 0x01).then_some(Dimm { part })
}

// ---- Device: one per adapter, covering every HyperX DIMM on it (they share 0x27). ----

// Breathing is left out: on these DIMMs it stays dark, even with every timer set (#44, #71). Both
// DIMMs run the animated colour effects and take a new colour and DD inside them: from dark to
// red to blue in Blink, Heartbeat, Comet and Bounce, live on 2026-12-22 (#69). The far DIMM's
// dark run in #8 (DD←64 ignored after an animated mode frame) didn't come back (#64).
const MODES: [&str; 15] = [
    "Static",
    "Blink",
    "Blink (random colours)",
    "Heartbeat",
    "Comet",
    "Comet (random colours)",
    "Bounce",
    "Bounce (random colours)",
    "Cycle",
    "Rainbow",
    "Per-LED",
    "Per-LED blink",
    "Per-LED chase down",
    "Per-LED chase up",
    "Off",
];
const STATIC: usize = 0;
const BLINK: usize = 1;
const RANDOM_BLINK: usize = 2;
const HEARTBEAT: usize = 3;
const COMET: usize = 4;
const RANDOM_COMET: usize = 5;
const BOUNCE: usize = 6;
const RANDOM_BOUNCE: usize = 7;
const CYCLE: usize = 8;
const RAINBOW: usize = 9;
const PER_LED: usize = 10;
const PER_LED_BLINK: usize = 11;
const CHASE_DOWN: usize = 12;
const CHASE_UP: usize = 13;
const OFF: usize = 14;

/// Whether `mode` shows the strips' LED colours.
fn per_led(mode: usize) -> bool {
    matches!(mode, PER_LED | PER_LED_BLINK | CHASE_DOWN | CHASE_UP)
}

/// Finds HyperX DIMMs through sysfs only: the adapter by name and PCI id, the DIMMs by their SPD
/// files. Opens nothing.
pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    let mut found: Vec<Box<dyn Device>> = Vec::new();
    for adapter in adapters() {
        let Some(bus) = bus_number(&adapter) else {
            continue;
        };
        let blocks: Vec<u8> = (0..BLOCKS)
            .filter(|i| read_spd(bus, 0x50 + i).is_ok_and(|s| identify(&s).is_some()))
            .collect();
        if blocks.is_empty() {
            continue;
        }
        if fs::exists(format!("/sys/bus/i2c/devices/{bus}-{ADDR:04x}"))? {
            eprintln!("hyperx_dram: a kernel driver owns {bus}-{ADDR:04x}, skipping");
            continue;
        }
        found.push(Box::new(HyperxDram::new(adapter, &blocks)));
    }
    Ok(found)
}

pub struct HyperxDram {
    adapter: Adapter,
    /// Colour blocks of the detected DIMMs: their SPD slot index.
    blocks: Vec<u8>,
    state: Vec<Control>,
    /// Nothing answered like the controller at the last read: these sticks have no lights.
    unlit: bool,
    bus: Option<Box<dyn Bus>>,
    /// The 0xEC echo was seen on this handle, so writes may go out.
    verified: bool,
    /// Not reported to `take_reconnected` yet: the DIMMs may have booted into their rainbow.
    fresh: bool,
}

impl HyperxDram {
    fn new(adapter: Adapter, blocks: &[u8]) -> Self {
        let ms = |id: &str, label: &str| {
            let kind = Kind::Slider {
                value: f32::NAN,
                min: 0.0,
                max: 5000.0,
                step: 50.0,
                unit: "ms".into(),
            };
            Control::new(id, label, kind).group("Timing")
        };
        let mut state = vec![
            Control::new(
                "mode",
                "Effect",
                Kind::Choice {
                    options: strings(&MODES),
                    index: None,
                },
            )
            .group("Lighting"),
            Control::new("color", "Colour", Kind::Color(None)).group("Lighting"),
            Control::new(
                "brightness",
                "Brightness",
                Kind::Slider {
                    value: f32::NAN,
                    min: 0.0,
                    max: 100.0,
                    step: 1.0,
                    unit: "%".into(),
                },
            )
            .group("Lighting"),
            ms("timer", "Speed timer"),
            ms("fade_in", "Fade in"),
            ms("fade_out", "Fade out"),
            ms("on_time", "On time"),
            ms("off_time", "Off time"),
            ms("delay", "Delay"),
            ms("change", "Change time"),
        ];
        for &b in blocks {
            let kind = Kind::Strip {
                led_count: 5,
                max_leds: 0, // always 5: the page shows no LED count
                colors: vec![None; 5],
            };
            // Checked by eye on this board: block = SPD index (SPD 0x51, slot 2 near the CPU, lit
            // block 0x41; SPD 0x53, slot 4, lit 0xA1), and LED 0 is the top end of the DIMM.
            state.push(
                Control::new(
                    &format!("slot{b}"),
                    &format!(
                        "DIMM slot {} (SPD {:#04x}), LED 1 at the top",
                        b + 1,
                        0x50 + b
                    ),
                    kind,
                )
                .group("Per-LED"),
            );
        }
        state.push(
            Control::new("reset", "Reset to factory", Kind::Action)
                .help("The sticks show the rainbow effect again."),
        );
        Self {
            adapter,
            blocks: blocks.to_vec(),
            state,
            unlit: false,
            bus: None,
            verified: false,
            fresh: true,
        }
    }

    fn open(&mut self) -> io::Result<&dyn Bus> {
        if self.bus.is_none() {
            self.bus = Some(Box::new(I2c::open(&self.adapter, ADDR)?));
        }
        Ok(self.bus.as_deref().unwrap())
    }
}

fn strings(s: &[&str]) -> Vec<String> {
    s.iter().map(|s| s.to_string()).collect()
}

fn index(state: &[Control], id: &str) -> Option<usize> {
    state.iter().find_map(|c| match (&*c.id == id, &c.kind) {
        (true, Kind::Choice { index, .. }) => *index,
        _ => None,
    })
}

fn number(state: &[Control], id: &str) -> f32 {
    state
        .iter()
        .find_map(|c| match (&*c.id == id, &c.kind) {
            (true, Kind::Slider { value, .. }) => Some(*value),
            _ => None,
        })
        .unwrap_or(f32::NAN)
}

/// The controls each mode uses, besides "mode" and "reset".
fn params(mode: usize) -> &'static [&'static str] {
    match mode {
        STATIC => &["color", "brightness"],
        BLINK => &["color", "brightness", "on_time", "off_time"],
        HEARTBEAT => &["color", "brightness", "on_time", "off_time", "delay"],
        COMET | BOUNCE => &["color", "brightness", "timer"],
        RANDOM_COMET | RANDOM_BLINK | RANDOM_BOUNCE | CHASE_DOWN | CHASE_UP => {
            &["brightness", "timer"]
        }
        CYCLE => &["brightness", "on_time", "change"],
        RAINBOW => &["brightness", "timer"],
        PER_LED => &["brightness"],
        PER_LED_BLINK => &["brightness", "on_time", "off_time"],
        _ => &[],
    }
}

/// The default of a timing control in `mode`, used while it is unknown: the documented slow end,
/// except Rainbow, where the user found it far too slow (#44) and picked the fast end, and
/// the modes seen at one time only, which get that one (#44, #71).
fn default_ms(mode: usize, id: &str) -> f32 {
    let ms = match (mode, id) {
        (BLINK | PER_LED_BLINK, "on_time") => Effect::BLINK_ON,
        (BLINK | PER_LED_BLINK, "off_time") => Effect::BLINK_OFF.0,
        (HEARTBEAT, "on_time" | "off_time") => Effect::HEARTBEAT_ON_OFF.0,
        (HEARTBEAT, "delay") => Effect::HEARTBEAT_DELAY,
        (COMET, "timer") => Effect::COMET_TIMER.0,
        (RANDOM_COMET | RANDOM_BOUNCE, "timer") => 0x01F4,
        (RANDOM_BLINK, "timer") => 0x07D0,
        (CHASE_DOWN | CHASE_UP, "timer") => 0x03E8,
        (BOUNCE, "timer") => Effect::BOUNCE_TIMER.0,
        (CYCLE, "on_time" | "change") => Effect::CYCLE_ON_CHANGE.0,
        (RAINBOW, "timer") => Effect::RAINBOW_TIMER.1,
        _ => return f32::NAN,
    };
    ms as f32
}

/// Fills the unknown timers of the current mode with documented defaults: a mode's timers are
/// written with it, so they can't stay unknown. Colours and brightness are never filled in.
fn fill_defaults(state: &mut [Control]) {
    let Some(mode) = index(state, "mode") else {
        return;
    };
    for c in state.iter_mut() {
        if let Kind::Slider { value, .. } = &mut c.kind
            && c.group.as_deref() == Some("Timing")
            && params(mode).contains(&&*c.id)
            && value.is_nan()
        {
            *value = default_ms(mode, &c.id);
        }
    }
}

/// Forgets every timer, so one mode's timing never leaks into the next (they share controls).
fn forget_timers(state: &mut [Control]) {
    for c in state
        .iter_mut()
        .filter(|c| c.group.as_deref() == Some("Timing"))
    {
        if let Kind::Slider { value, .. } = &mut c.kind {
            *value = f32::NAN;
        }
    }
}

/// The writes that put the current state on the DIMMs, or `None` while no mode is known.
/// Unknown colours and brightness stay unwritten.
fn plan(state: &[Control], blocks: &[u8]) -> Option<Vec<Write>> {
    let mode = index(state, "mode")?;
    let color = state.iter().find_map(|c| match (&*c.id, &c.kind) {
        ("color", Kind::Color(v)) => *v,
        _ => None,
    });
    let n = |id| number(state, id);
    let t = |id| n(id) as u16;
    let known_brightness = !n("brightness").is_nan();
    let brightness = n("brightness") as u8;
    let unknown = |r: u8| {
        (!known_brightness && is_brightness(r))
            || (color.is_none() && (REG_EFFECT_RGB..REG_EFFECT_RGB + 3).contains(&r))
    };
    let c = color.unwrap_or_default();
    let effect = match mode {
        STATIC => Effect::Static {
            color: c,
            brightness,
        },
        BLINK => Effect::Blink {
            color: c,
            brightness,
            on: t("on_time"),
            off: t("off_time"),
        },
        HEARTBEAT => Effect::Heartbeat {
            color: c,
            brightness,
            on: t("on_time"),
            off: t("off_time"),
            delay: t("delay"),
        },
        COMET => Effect::Comet {
            color: c,
            brightness,
            timer: t("timer"),
        },
        RANDOM_COMET => Effect::RandomComet {
            brightness,
            timer: t("timer"),
        },
        BOUNCE => Effect::Bounce {
            color: c,
            brightness,
            timer: t("timer"),
        },
        RANDOM_BLINK => Effect::RandomBlink {
            brightness,
            timer: t("timer"),
        },
        RANDOM_BOUNCE => Effect::RandomBounce {
            brightness,
            timer: t("timer"),
        },
        CYCLE => Effect::Cycle {
            brightness,
            on: t("on_time"),
            change: t("change"),
        },
        RAINBOW => Effect::Rainbow {
            brightness,
            timer: t("timer"),
        },
        _ if per_led(mode) => {
            let mut unknown_leds = Vec::new();
            let leds: Vec<(u8, [Led; 5])> = blocks
                .iter()
                .filter_map(|&b| {
                    let colors = state.iter().find_map(|c| match &c.kind {
                        Kind::Strip { colors, .. } if c.id == format!("slot{b}") => Some(colors),
                        _ => None,
                    })?;
                    let leds = std::array::from_fn(|i| {
                        let color = colors.get(i).copied().flatten();
                        if color.is_none() {
                            let [r, g, b_, _] = led_regs(b, i as u8).unwrap();
                            unknown_leds.extend([r, g, b_]);
                        }
                        Led {
                            color: color.unwrap_or_default(),
                            brightness,
                        }
                    });
                    Some((b, leds))
                })
                .collect();
            let chase = |m| encode_per_led_chase(m, t("timer"), brightness, &leds);
            let w = match mode {
                CHASE_DOWN => chase(Independent::ChaseDown),
                CHASE_UP => chase(Independent::ChaseUp),
                PER_LED_BLINK => {
                    encode_per_led_blink(t("on_time"), t("off_time"), brightness, &leds)
                }
                _ => encode_independent(Independent::Static, &leds),
            };
            return Some(without(&w, |r| unknown(r) || unknown_leds.contains(&r)));
        }
        _ => Effect::Off,
    };
    Some(without(&encode(effect), unknown))
}

/// The state after one change, and the writes that put it on the DIMMs.
fn update(
    state: &[Control],
    blocks: &[u8],
    control: &str,
    value: &Value,
) -> io::Result<(Vec<Control>, Option<Vec<Write>>)> {
    if matches!(value, Value::LedCount(_)) {
        return Err(refusal(
            io::ErrorKind::InvalidInput,
            "each DIMM has exactly 5 LEDs",
        ));
    }
    let mut next = state.to_vec();
    apply(&mut next, control, value)?;
    if control == "reset" {
        apply(&mut next, "mode", &Value::Index(RAINBOW))?;
        forget_timers(&mut next);
        apply(
            &mut next,
            "timer",
            &Value::Number(Effect::RAINBOW_TIMER.0 as f32),
        )?;
        apply(
            &mut next,
            "brightness",
            &Value::Number(MAX_BRIGHTNESS as f32),
        )?;
        return Ok((next, Some(encode_factory())));
    }
    // from an unknown mode there is no other mode's timing to leak, only what a restore set
    // ahead of the mode (#287)
    if index(state, "mode").is_some_and(|mode| index(&next, "mode") != Some(mode)) {
        forget_timers(&mut next);
    }
    // A change to a control the current mode doesn't use (a strip's LED colours outside the
    // per-LED modes, a colour in Rainbow) is kept for later with nothing to send: a scene sets
    // these before it switches the mode, so the mode write carries them.
    if let Some(mode) = index(&next, "mode") {
        let used = control == "mode"
            || params(mode).contains(&control)
            || (control.starts_with("slot") && per_led(mode));
        if !used {
            return Ok((next, None));
        }
    }
    fill_defaults(&mut next);
    let writes = plan(&next, blocks);
    Ok((next, writes))
}

/// A scene on every detected DIMM, brightness first (a scene is meant to be seen) and the
/// mode last, so the final write carries the whole look. Off is the Off mode (E3←01, dark on
/// both DIMMs by eye in #8). Every change goes out twice (`send_repeated`), which its `cost` counts.
/// From a per-LED mode (`current`), the scene starts with Off: there every LED colour and the
/// brightness would each resend the whole per-LED frame, and in Off they're only kept.
fn scene_plan(scene: &Scene, blocks: &[u8], current: Option<usize>) -> ScenePlan {
    let set = |id: &str, v: Value| (id.to_string(), v);
    let bright = set("brightness", Value::Number(MAX_BRIGHTNESS as f32));
    let mode = |m: usize| set("mode", Value::Index(m));
    let mut plan = match *scene {
        Scene::Off => ScenePlan::exact(vec![mode(OFF)]),
        Scene::Static(c) => {
            ScenePlan::exact(vec![bright, set("color", Value::Color(c)), mode(STATIC)])
        }
        // The fast rainbow the user picked (#44). Switching into Rainbow gives it by default; over
        // a slower Rainbow the timer is set first (elsewhere it would resend Comet or Bounce).
        Scene::Rainbow if current == Some(RAINBOW) => ScenePlan::exact(vec![
            bright,
            set("timer", Value::Number(Effect::RAINBOW_TIMER.1 as f32)),
            mode(RAINBOW),
        ]),
        Scene::Rainbow => ScenePlan::exact(vec![bright, mode(RAINBOW)]),
        Scene::TwoColour(a, b) => {
            let mut changes = vec![bright];
            for &block in blocks {
                for i in 0..usize::from(LEDS_PER_BLOCK) {
                    let c = if i % 2 == 0 { a } else { b };
                    changes.push(set(&format!("slot{block}"), Value::LedColor(i, c)));
                }
            }
            changes.push(mode(PER_LED));
            ScenePlan::close(
                changes,
                "the LEDs alternate between the two colours, without moving",
            )
        }
    };
    if *scene != Scene::Off && current.is_some_and(per_led) {
        plan.changes.insert(0, mode(OFF));
    }
    // each sent change is a double send, about 100 ms on the bus (live, 2026-12-22); strip
    // colours are kept until the mode write, so they cost nothing
    let sent = plan
        .changes
        .iter()
        .filter(|(id, _)| !id.starts_with("slot"))
        .count();
    plan.cost = Duration::from_millis(100) * sent as u32;
    plan
}

/// What each `set` would send, without a bus, from the state a fresh probe starts with: the
/// smoke test's dry run (#63) prints these through [`schedule`].
#[cfg(test)]
pub(crate) struct Planner {
    state: Vec<Control>,
    blocks: Vec<u8>,
}

#[cfg(test)]
impl Planner {
    pub(crate) fn new(blocks: &[u8]) -> Self {
        let adapter = Adapter {
            dev: "/dev/null".into(),
            name: "dry run".into(),
            pci: None,
        };
        Planner {
            state: HyperxDram::new(adapter, blocks).state,
            blocks: blocks.to_vec(),
        }
    }

    /// Like `set` minus the bus: the checked writes this change sends, if any.
    pub(crate) fn set(&mut self, control: &str, value: &Value) -> io::Result<Option<Vec<Write>>> {
        let (next, writes) = update(&self.state, &self.blocks, control, value)?;
        if let Some(w) = &writes {
            check(w)?;
        }
        self.state = next;
        Ok(writes)
    }
}

/// How a send failed: before any write landed (opening the bus, the echo check, or the first
/// write itself), or once one had, so the DIMMs may show part of the change.
enum Failed {
    Untouched(io::Error),
    Partial(io::Error),
}

/// One change: the new state, its writes checked and handed to `send`. A send that failed
/// before any write keeps the old state. One that failed part-way may leave the DIMMs on the
/// old effect, the new one or a mix, so the mode and every control the writes touched become
/// unknown instead of keeping a value the hardware may not show.
fn change(
    state: &mut Vec<Control>,
    blocks: &[u8],
    control: &str,
    value: &Value,
    send: impl FnOnce(&[Write]) -> Result<(), Failed>,
) -> io::Result<()> {
    let (mut next, writes) = update(state, blocks, control, value)?;
    if let Some(writes) = writes {
        check(&writes)?;
        match send(&writes) {
            Ok(()) => {}
            Err(Failed::Untouched(e)) => return Err(e),
            Err(Failed::Partial(e)) => {
                forget_written(&mut next, blocks, &writes);
                *state = next;
                return Err(e);
            }
        }
    }
    *state = next;
    Ok(())
}

/// Marks unknown: the mode and its timers, the effect colour and brightness if written, and
/// each LED whose colour registers were written.
fn forget_written(state: &mut [Control], blocks: &[u8], writes: &[Write]) {
    let wrote = |r: u8| writes.iter().any(|&(w, _)| w == r);
    forget_timers(state);
    for c in state.iter_mut() {
        match &mut c.kind {
            Kind::Choice { index, .. } if c.id == "mode" => *index = None,
            Kind::Color(v) if (REG_EFFECT_RGB..REG_EFFECT_RGB + 3).any(wrote) => *v = None,
            Kind::Slider { value, .. }
                if c.id == "brightness" && writes.iter().any(|&(r, _)| is_brightness(r)) =>
            {
                *value = f32::NAN
            }
            Kind::Strip { colors, .. } => {
                for &b in blocks {
                    if c.id != format!("slot{b}") {
                        continue;
                    }
                    for (n, color) in (0..).zip(colors.iter_mut()) {
                        if led_regs(b, n).is_some_and(|regs| regs[..3].iter().any(|&r| wrote(r))) {
                            *color = None;
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

impl Device for HyperxDram {
    fn scene(&self, scene: &Scene) -> ScenePlan {
        if self.unlit {
            return ScenePlan::unsupported("no lights found on these sticks");
        }
        scene_plan(scene, &self.blocks, index(&self.state, "mode"))
    }
    fn id(&self) -> String {
        format!("hyperx_dram:{}", self.adapter.name)
    }
    fn name(&self) -> String {
        "HyperX / Kingston FURY DDR4 RGB".into()
    }
    fn kind(&self) -> DeviceKind {
        DeviceKind::Ram
    }

    /// The state the app last wrote: the controller can't be read back (dossier §8). Without an
    /// answer from it there is nothing to control; every read asks again until it answers.
    fn controls(&mut self) -> io::Result<Vec<Control>> {
        self.open()?;
        if !self.verified {
            let answer = echoes(self.open()?);
            self.verified = matches!(answer, Ok(true));
            if !self.verified {
                // an open bus would count as a start of the sticks, and one missed answer
                // would then use up their restore (#287)
                self.bus = None;
            }
            self.unlit = match answer {
                Err(e) if e.raw_os_error() != Some(libc::ENXIO) => return Err(e),
                _ => !self.verified,
            };
        }
        if self.unlit {
            let none = Kind::Readout("None found on these sticks".into());
            return Ok(vec![Control::new("lights", "Lights", none)]);
        }
        let mode = index(&self.state, "mode");
        Ok(self
            .state
            .iter()
            .filter(|c| match (mode, &*c.id) {
                (_, "mode" | "reset") => true,
                (Some(m), id) if per_led(m) && id.starts_with("slot") => true,
                (Some(m), id) => params(m).contains(&id),
                (None, _) => false,
            })
            .cloned()
            .collect())
    }

    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        let Self {
            adapter,
            blocks,
            state,
            bus,
            verified,
            ..
        } = self;
        change(state, blocks, control, value, |writes| {
            if bus.is_none() {
                *bus = Some(Box::new(
                    I2c::open(adapter, ADDR).map_err(Failed::Untouched)?,
                ));
            }
            let bus = bus.as_deref().unwrap();
            if !*verified && !echoes(bus).map_err(Failed::Untouched)? {
                return Err(Failed::Untouched(io::Error::other(
                    "no HyperX controller echo at 0x27, refusing to write",
                )));
            }
            *verified = true;
            // `change` has checked the writes. A failure before any write landed changed
            // nothing on the DIMMs, so the state stays.
            let mut landed = 0;
            let wrote = deliver(
                writes,
                |(r, v)| {
                    bus.write_byte_data(r, v)?;
                    landed += 1;
                    Ok(())
                },
                thread::sleep,
            );
            wrote.map_err(|e| match landed {
                0 => Failed::Untouched(e),
                _ => Failed::Partial(e),
            })
        })
    }

    /// The DIMMs boot into the factory rainbow (#43). The mode comes last: until it is known the
    /// others are only kept, so a restore is the one write that carries the whole look.
    fn volatile_controls(&self) -> &'static [&'static str] {
        &[
            "brightness",
            "color",
            "slot0",
            "slot1",
            "slot2",
            "slot3",
            "timer",
            "on_time",
            "off_time",
            "delay",
            "change",
            "mode",
        ]
    }
    fn write_only(&self) -> bool {
        true
    }
    fn forget_shown(&mut self) {
        forget_written(&mut self.state, &self.blocks, &[]);
    }
    /// Once, when the bus first opens: nothing says whether the DIMMs lost power since.
    fn take_reconnected(&mut self) -> Option<Reconnect> {
        (self.bus.is_some() && std::mem::take(&mut self.fresh)).then_some(Reconnect::PoweredOn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::Command;
    use std::sync::atomic::AtomicBool;

    const START: Write = (0xE1, 0x01);
    const END: [Write; 2] = [(0xE1, 0x02), (0xE1, 0x03)];
    const RED: Rgb = [0xFF, 0x00, 0x10];

    fn framed(p: &[Write]) -> Vec<Write> {
        [&[START][..], p, &END].concat()
    }

    /// The mode frame, then the colour frame.
    fn two(mode: &[Write], colour: &[Write]) -> Vec<Write> {
        [framed(mode), framed(colour)].concat()
    }

    #[test]
    fn writable_is_exactly_the_documented_registers() {
        let mut expected = vec![];
        for b in 0..4u8 {
            expected.extend((0..15).map(|i| 0x11 + 0x30 * b + i));
            expected.extend((0..5).map(|n| 0x21 + 0x30 * b + 3 * n));
        }
        expected.extend(
            (0xD1..=0xDD)
                .chain([0xE1, 0xE3, 0xE4, 0xE5])
                .chain(0xEA..=0xEE),
        );
        for reg in 0..=u8::MAX {
            assert_eq!(writable(reg), expected.contains(&reg), "{reg:#04x}");
        }
        for reg in [
            0x00, 0x10, 0x20, 0x22, 0x23, 0x2E, 0x30, 0x50, 0x80, 0xB0, 0xE2, 0xFF,
        ] {
            assert!(!writable(reg), "{reg:#04x}");
        }
    }

    #[test]
    fn led_registers() {
        assert_eq!(led_regs(0, 0), Some([0x11, 0x12, 0x13, 0x21]));
        assert_eq!(led_regs(0, 4), Some([0x1D, 0x1E, 0x1F, 0x2D]));
        assert_eq!(led_regs(1, 0), Some([0x41, 0x42, 0x43, 0x51]));
        assert_eq!(led_regs(2, 2), Some([0x77, 0x78, 0x79, 0x87]));
        assert_eq!(led_regs(3, 4), Some([0xAD, 0xAE, 0xAF, 0xBD]));
        assert_eq!(led_regs(4, 0), None);
        assert_eq!(led_regs(0, 5), None);
    }

    #[test]
    fn off_is_one_frame() {
        assert_eq!(encode(Effect::Off), framed(&[(0xE3, 0x01)]));
    }

    #[test]
    fn static_clamps_brightness() {
        let e = Effect::Static {
            color: RED,
            brightness: 200,
        };
        let colour = [(0xEC, 0xFF), (0xED, 0x00), (0xEE, 0x10), (0xDD, 0x64)];
        assert_eq!(encode(e), two(&[(0xE4, 0x09)], &colour));
    }

    #[test]
    fn bounce_and_comet() {
        let c = [(0xEC, 0xFF), (0xED, 0x00), (0xEE, 0x10), (0xDD, 0x32)];
        let e = Effect::Bounce {
            color: RED,
            brightness: 50,
            timer: 0x07D0,
        };
        assert_eq!(
            encode(e),
            two(&[(0xE4, 0x02), (0xD1, 0x07), (0xD2, 0xD0)], &c)
        );
        let e = Effect::Comet {
            color: RED,
            brightness: 50,
            timer: 0x0064,
        };
        assert_eq!(
            encode(e),
            two(&[(0xE4, 0x08), (0xD1, 0x00), (0xD2, 0x64)], &c)
        );
    }

    #[test]
    fn breathing() {
        let e = Effect::Breathing {
            color: [1, 2, 3],
            brightness: 100,
            fade_in: 0x07D0,
            fade_out: 0x01F4,
            off: 0,
        };
        let mode = [
            (0xE4, 0x03),
            (0xD7, 0x07),
            (0xD8, 0xD0),
            (0xD9, 0x01),
            (0xDA, 0xF4),
            (0xDB, 0x00),
            (0xDC, 0x00),
        ];
        assert_eq!(
            encode(e),
            two(&mode, &[(0xEC, 1), (0xED, 2), (0xEE, 3), (0xDD, 0x64)])
        );
    }

    #[test]
    fn blink_and_heartbeat() {
        let c = [(0xEC, 1), (0xED, 2), (0xEE, 3), (0xDD, 0x0A)];
        let e = Effect::Blink {
            color: [1, 2, 3],
            brightness: 10,
            on: 0x07D0,
            off: 0x01F4,
        };
        assert_eq!(
            encode(e),
            two(
                &[
                    (0xE4, 0x06),
                    (0xDB, 0x01),
                    (0xDC, 0xF4),
                    (0xD3, 0x07),
                    (0xD4, 0xD0)
                ],
                &c
            )
        );
        let e = Effect::Heartbeat {
            color: [1, 2, 3],
            brightness: 10,
            on: 0x0102,
            off: 0x0304,
            delay: 0x03E8,
        };
        let mode = [
            (0xE4, 0x07),
            (0xDB, 0x03),
            (0xDC, 0x04),
            (0xD3, 0x01),
            (0xD4, 0x02),
            (0xEA, 0x03),
            (0xEB, 0xE8),
        ];
        assert_eq!(encode(e), two(&mode, &c));
    }

    #[test]
    fn cycle_and_rainbow() {
        let e = Effect::Cycle {
            brightness: 100,
            on: 0x05DC,
            change: 0x00FA,
        };
        let mode = [
            (0xE3, 0x04),
            (0xD3, 0x05),
            (0xD4, 0xDC),
            (0xD5, 0x00),
            (0xD6, 0xFA),
        ];
        assert_eq!(encode(e), two(&mode, &[(0xDD, 0x64)]));
        let e = Effect::Rainbow {
            brightness: 0,
            timer: 0x07D0,
        };
        assert_eq!(
            encode(e),
            two(&[(0xE3, 0x05), (0xD1, 0x07), (0xD2, 0xD0)], &[(0xDD, 0x00)])
        );
    }

    #[test]
    fn factory_reset_is_rainbow_then_full_brightness() {
        let rainbow = [(0xE3, 0x05), (0xD1, 0x07), (0xD2, 0xD0)];
        assert_eq!(encode_factory(), two(&rainbow, &[(0xDD, 0x64)]));
    }

    #[test]
    fn independent_writes_each_led_of_each_block() {
        let led = |v| Led {
            color: [v, v + 1, v + 2],
            brightness: 101,
        };
        let leds = [led(0), led(10), led(20), led(30), led(40)];
        let w = encode_independent(Independent::Static, &[(1, leds), (3, leds), (7, leds)]);
        let mut p = vec![];
        for base in [0x41u8, 0xA1] {
            for n in 0..5u8 {
                let v = 10 * n;
                let r = base + 3 * n;
                p.extend([
                    (r, v),
                    (r + 1, v + 1),
                    (r + 2, v + 2),
                    (base + 0x10 + 3 * n, 0x64),
                ]);
            }
        }
        assert_eq!(w, two(&[(0xE5, 0x21)], &p)); // block 7 is skipped, brightness clamped to 100
        assert_eq!(
            encode_independent(Independent::Heartbeat, &[])[1],
            (0xE5, 0x26)
        );
    }

    #[test]
    fn random_comet_is_comet_on_mode_control_1_without_colour() {
        let e = Effect::RandomComet {
            brightness: 100,
            timer: 0x01F4,
        };
        // The bytes of #44's live `comet-random` step.
        assert_eq!(
            encode(e),
            two(&[(0xE3, 0x08), (0xD1, 0x01), (0xD2, 0xF4)], &[(0xDD, 0x64)])
        );
    }

    /// The mode frame of #44's live `e5-blink` step, with `on` and `off` in place.
    fn per_led_blink_mode(on: [u8; 2], off: [u8; 2]) -> Vec<Write> {
        vec![
            (0xE5, 0x25),
            (0xD1, 0x01),
            (0xD2, 0xF4),
            (0xD3, on[0]),
            (0xD4, on[1]),
            (0xD5, 0x03),
            (0xD6, 0xE8),
            (0xD7, 0x00),
            (0xD8, 0x00),
            (0xD9, 0x00),
            (0xDA, 0x00),
            (0xDB, off[0]),
            (0xDC, off[1]),
            (0xEA, 0x00),
            (0xEB, 0x00),
        ]
    }

    #[test]
    fn per_led_blink_matches_the_live_step() {
        let led = Led {
            color: [0xFF, 0, 0],
            brightness: 100,
        };
        let w = encode_per_led_blink(0x07D0, 0x07D0, 100, &[(1, [led; 5]), (3, [led; 5])]);
        let leds: Vec<Write> = [1u8, 3]
            .iter()
            .flat_map(|&b| (0..5).map(move |n| led_regs(b, n).unwrap()))
            .flat_map(|[r, g, b, bri]| [(r, 0xFF), (g, 0x00), (b, 0x00), (bri, 0x64)])
            .collect();
        // #44 step 8, without its EC/ED/EE (per-LED colours come from the LED frame).
        let want = [
            framed(&per_led_blink_mode([0x07, 0xD0], [0x07, 0xD0])),
            framed(&leds),
            framed(&[(0xDD, 0x64)]),
        ]
        .concat();
        assert_eq!(w, want);
    }

    #[test]
    fn schedule_sends_two_passes_with_pauses() {
        let w = encode(Effect::Static {
            color: RED,
            brightness: 100,
        });
        let ms = Duration::from_millis;
        let pass = |end: Duration| {
            vec![
                ((0xE1, 0x01), ms(0)),
                ((0xE4, 0x09), ms(0)),
                ((0xE1, 0x02), ms(0)),
                ((0xE1, 0x03), ms(20)),
                ((0xE1, 0x01), ms(0)),
                ((0xEC, 0xFF), ms(0)),
                ((0xED, 0x00), ms(0)),
                ((0xEE, 0x10), ms(0)),
                ((0xDD, 0x64), ms(0)),
                ((0xE1, 0x02), ms(0)),
                ((0xE1, 0x03), end),
            ]
        };
        assert_eq!(schedule(&w), [pass(ms(50)), pass(ms(0))].concat());
        // Added latency per two-frame change: 20 + 50 + 20 ms of sleep, plus the second pass.
        let slept: Duration = schedule(&w).iter().map(|&(_, d)| d).sum();
        assert_eq!(slept, ms(90));
        assert_eq!(PASSES, 2);
    }

    #[test]
    fn every_encoding_stays_on_the_allowlist() {
        let c = [9, 9, 9];
        let all = [
            Effect::Off,
            Effect::Static {
                color: c,
                brightness: 1,
            },
            Effect::Bounce {
                color: c,
                brightness: 1,
                timer: 1,
            },
            Effect::Breathing {
                color: c,
                brightness: 1,
                fade_in: 1,
                fade_out: 1,
                off: 1,
            },
            Effect::Blink {
                color: c,
                brightness: 1,
                on: 1,
                off: 1,
            },
            Effect::Heartbeat {
                color: c,
                brightness: 1,
                on: 1,
                off: 1,
                delay: 1,
            },
            Effect::Comet {
                color: c,
                brightness: 1,
                timer: 1,
            },
            Effect::Cycle {
                brightness: 1,
                on: 1,
                change: 1,
            },
            Effect::Rainbow {
                brightness: 1,
                timer: 1,
            },
            Effect::RandomComet {
                brightness: 1,
                timer: 1,
            },
            Effect::RandomBlink {
                brightness: 1,
                timer: 1,
            },
            Effect::RandomBounce {
                brightness: 1,
                timer: 1,
            },
        ];
        let leds = [Led {
            color: c,
            brightness: 1,
        }; 5];
        let blocks: Vec<_> = (0..4).map(|b| (b, leds)).collect();
        for w in all.into_iter().map(encode).chain([
            encode_per_led_chase(Independent::ChaseDown, 1, 1, &blocks),
            encode_per_led_blink(1, 1, 1, &blocks),
            encode_factory(),
        ]) {
            assert!(w.iter().all(|&(r, _)| writable(r)), "{w:x?}");
            assert_eq!(w[0], START);
            assert_eq!(w[w.len() - 2..], END);
        }
    }

    fn state() -> Vec<Control> {
        let adapter = Adapter {
            dev: "/dev/null".into(),
            name: "test".into(),
            pci: None,
        };
        HyperxDram::new(adapter, &[1, 3]).state
    }

    /// Applies `changes` in order like `set` does, returning the last change's writes.
    fn after(state: &mut Vec<Control>, changes: &[(&str, Value)]) -> Option<Vec<Write>> {
        let mut last = None;
        for (id, v) in changes {
            let (next, w) = update(state, &[1, 3], id, v).unwrap();
            *state = next;
            last = w;
        }
        last
    }

    #[test]
    fn without_drops_registers_and_empty_frames() {
        let w = encode(Effect::Static {
            color: RED,
            brightness: 50,
        });
        assert_eq!(
            without(&w, |r| (0xEC..=0xEE).contains(&r)),
            two(&[(0xE4, 0x09)], &[(0xDD, 0x32)])
        );
        assert_eq!(
            without(&w, |r| r >= 0xDD && r != 0xE4),
            framed(&[(0xE4, 0x09)])
        );
    }

    #[test]
    fn nothing_is_written_until_a_mode_is_chosen() {
        let mut s = state();
        assert_eq!(after(&mut s, &[("color", Value::Color(RED))]), None);
        assert_eq!(index(&s, "mode"), None);
    }

    #[test]
    fn unknown_colour_and_brightness_stay_unwritten() {
        let mut s = state();
        // Static with nothing known: only the mode frame
        assert_eq!(
            after(&mut s, &[("mode", Value::Index(STATIC))]),
            Some(framed(&[(0xE4, 0x09)]))
        );
        // brightness known, colour not: a DD-only second frame
        let w = after(&mut s, &[("brightness", Value::Number(40.0))]);
        assert_eq!(w, Some(two(&[(0xE4, 0x09)], &[(0xDD, 0x28)])));
        let w = after(&mut s, &[("color", Value::Color(RED))]);
        assert_eq!(
            w,
            Some(encode(Effect::Static {
                color: RED,
                brightness: 40
            }))
        );
    }

    #[test]
    fn choosing_a_mode_fills_only_timers_with_documented_defaults() {
        let mut s = state();
        let known = [
            ("color", Value::Color(RED)),
            ("brightness", Value::Number(100.0)),
        ];
        after(&mut s, &known);
        let w = after(&mut s, &[("mode", Value::Index(HEARTBEAT))]);
        let e = Effect::Heartbeat {
            color: RED,
            brightness: 100,
            on: 2000,
            off: 2000,
            delay: 1000,
        };
        assert_eq!(w, Some(encode(e)));
        let w = after(&mut s, &[("mode", Value::Index(CYCLE))]);
        assert_eq!(
            w,
            Some(encode(Effect::Cycle {
                brightness: 100,
                on: 1500,
                change: 1500
            }))
        );
    }

    #[test]
    fn timers_do_not_leak_between_modes() {
        let mut s = state();
        let known = [
            ("color", Value::Color(RED)),
            ("brightness", Value::Number(100.0)),
        ];
        after(&mut s, &known);
        after(
            &mut s,
            &[
                ("mode", Value::Index(HEARTBEAT)),
                ("off_time", Value::Number(300.0)),
            ],
        );
        // Blink after Heartbeat gets its own off time 0x07D0, not Heartbeat's 300
        let w = after(&mut s, &[("mode", Value::Index(BLINK))]).unwrap();
        assert_eq!(
            w,
            encode(Effect::Blink {
                color: RED,
                brightness: 100,
                on: 2000,
                off: 2000
            })
        );
        assert!(w.windows(2).any(|p| p == [(0xDB, 0x07), (0xDC, 0xD0)]));
    }

    #[test]
    fn every_mode_has_a_default_for_each_timer_it_uses() {
        for (mode, name) in MODES.iter().enumerate() {
            for id in params(mode)
                .iter()
                .filter(|id| !matches!(**id, "color" | "brightness"))
            {
                assert!(default_ms(mode, id).is_finite(), "{name} {id}");
            }
        }
    }

    #[test]
    fn rainbow_defaults_to_the_fast_timer_but_reset_stays_factory() {
        let mut s = state();
        let w = after(
            &mut s,
            &[
                ("brightness", Value::Number(100.0)),
                ("mode", Value::Index(RAINBOW)),
            ],
        );
        let e = Effect::Rainbow {
            brightness: 100,
            timer: 0x0064,
        };
        assert_eq!(w, Some(encode(e)));
        assert_eq!(encode_factory()[2..4], [(0xD1, 0x07), (0xD2, 0xD0)]);
    }

    #[test]
    fn mode_labels_carry_no_dimm_caveat_and_no_breathing() {
        assert!(!MODES.iter().any(|m| m.contains("DIMM") || m.contains('#')));
        assert!(!MODES.iter().any(|m| m.contains("Breathing")));
    }

    #[test]
    fn random_comet_defaults_to_its_live_checked_timer() {
        // #44 step 6's bytes, through the GUI's path
        assert_eq!(
            after(
                &mut state(),
                &[
                    ("brightness", Value::Number(100.0)),
                    ("mode", Value::Index(RANDOM_COMET))
                ]
            ),
            Some(two(
                &[(0xE3, 0x08), (0xD1, 0x01), (0xD2, 0xF4)],
                &[(0xDD, 0x64)]
            ))
        );
    }

    /// One pass of each effect, copied from the log of #71's live sitting, where both DIMMs
    /// showed it. Choosing the mode in the app sends exactly that, twice.
    #[test]
    fn the_effects_of_71_go_out_as_they_were_seen_on_the_dimms() {
        let seen = [
            (
                "Per-LED chase down",
                "E1=01 E5=22 D1=03 D2=E8 D3=03 D4=E8 D5=03 D6=E8 D7=03 D8=E8 D9=03 DA=E8 \
                 DB=03 DC=E8 EA=00 EB=00 E1=02 E1=03 \
                 E1=01 41=FF 42=00 43=00 51=64 44=00 45=00 46=00 54=64 47=00 48=00 49=00 \
                 57=64 4A=00 4B=00 4C=00 5A=64 4D=00 4E=00 4F=00 5D=64 A1=FF A2=00 A3=00 \
                 B1=64 A4=00 A5=00 A6=00 B4=64 A7=00 A8=00 A9=00 B7=64 AA=00 AB=00 AC=00 \
                 BA=64 AD=00 AE=00 AF=00 BD=64 E1=02 E1=03 \
                 E1=01 DD=64 E1=02 E1=03",
            ),
            (
                "Per-LED chase up",
                "E1=01 E5=23 D1=03 D2=E8 D3=03 D4=E8 D5=03 D6=E8 D7=03 D8=E8 D9=03 DA=E8 \
                 DB=03 DC=E8 EA=00 EB=00 E1=02 E1=03 \
                 E1=01 41=FF 42=00 43=00 51=64 44=00 45=00 46=00 54=64 47=00 48=00 49=00 \
                 57=64 4A=00 4B=00 4C=00 5A=64 4D=00 4E=00 4F=00 5D=64 A1=FF A2=00 A3=00 \
                 B1=64 A4=00 A5=00 A6=00 B4=64 A7=00 A8=00 A9=00 B7=64 AA=00 AB=00 AC=00 \
                 BA=64 AD=00 AE=00 AF=00 BD=64 E1=02 E1=03 \
                 E1=01 DD=64 E1=02 E1=03",
            ),
            (
                "Blink (random colours)",
                "E1=01 E3=06 D1=07 D2=D0 D3=07 D4=D0 D5=07 D6=D0 D7=07 D8=D0 D9=07 DA=D0 \
                 DB=07 DC=D0 EA=00 EB=00 E1=02 E1=03 \
                 E1=01 DD=64 E1=02 E1=03",
            ),
            (
                "Bounce (random colours)",
                "E1=01 E3=02 D1=01 D2=F4 D3=01 D4=F4 D5=01 D6=F4 D7=01 D8=F4 D9=01 DA=F4 \
                 DB=01 DC=F4 EA=00 EB=00 E1=02 E1=03 \
                 E1=01 DD=64 E1=02 E1=03",
            ),
        ];
        let hex = |s| u8::from_str_radix(s, 16).unwrap();
        for (name, log) in seen {
            let pass: Vec<Write> = log
                .split_whitespace()
                .map(|w| w.split_once('=').unwrap())
                .map(|(r, v)| (hex(r), hex(v)))
                .collect();
            let bus = FakeBus::default();
            let mut d = dram_on(&bus);
            d.set("brightness", &Value::Number(100.0)).unwrap();
            for slot in ["slot1", "slot3"] {
                for led in 0..5 {
                    let c = if led == 0 { [0xFF, 0, 0] } else { [0; 3] };
                    d.set(slot, &Value::LedColor(led, c)).unwrap();
                }
            }
            let mode = MODES.iter().position(|m| *m == name).unwrap();
            d.set("mode", &Value::Index(mode)).unwrap();
            let sent = bus.log.lock().unwrap().clone();
            assert_eq!(sent, [pass.clone(), pass].concat(), "{name}");
        }
    }

    #[test]
    fn a_chase_shows_the_strips_and_follows_a_new_colour_and_speed() {
        let bus = FakeBus::default();
        let mut d = dram_on(&bus);
        d.set("mode", &Value::Index(CHASE_UP)).unwrap();
        let shown = d.controls().unwrap();
        let ids: Vec<&str> = shown.iter().map(|c| &*c.id).collect();
        assert_eq!(
            ids,
            ["mode", "brightness", "timer", "slot1", "slot3", "reset"]
        );
        d.set("slot3", &Value::LedColor(0, RED)).unwrap();
        assert!(bus.log.lock().unwrap().contains(&(0xA1, 0xFF)));
        d.set("timer", &Value::Number(500.0)).unwrap();
        let log = bus.log.lock().unwrap().clone();
        let last = |r| log.iter().rfind(|w| w.0 == r).unwrap().1;
        for pair in [0xD1, 0xD3, 0xD5, 0xD7, 0xD9, 0xDB] {
            assert_eq!([last(pair), last(pair + 1)], [0x01, 0xF4], "{pair:#04x}");
        }
    }

    #[test]
    fn per_led_blink_writes_its_timers_and_only_known_leds() {
        let mut s = state();
        let w = after(
            &mut s,
            &[
                ("brightness", Value::Number(100.0)),
                ("mode", Value::Index(PER_LED_BLINK)),
                ("slot3", Value::LedColor(4, RED)),
            ],
        );
        // Brightness is known for every LED; only LED 5 of slot 4 has a colour.
        let leds: Vec<Write> = [1u8, 3]
            .iter()
            .flat_map(|&b| (0..5).map(move |n| (b, n)))
            .flat_map(|(b, n)| {
                let [r, g, bl, bri] = led_regs(b, n).unwrap();
                match (b, n) {
                    (3, 4) => vec![(r, 0xFF), (g, 0x00), (bl, 0x10), (bri, 0x64)],
                    _ => vec![(bri, 0x64)],
                }
            })
            .collect();
        let want = [
            framed(&per_led_blink_mode([0x07, 0xD0], [0x07, 0xD0])),
            framed(&leds),
            framed(&[(0xDD, 0x64)]),
        ]
        .concat();
        assert_eq!(w, Some(want));
    }

    /// `change` with a fake bus: the writes it sends, the sleeps, and its result. `fail_at`
    /// makes that write (0-based, across both passes) fail.
    fn change_on_fake_bus(
        s: &mut Vec<Control>,
        control: &str,
        value: Value,
        fail_at: Option<usize>,
    ) -> (Vec<Write>, Vec<Duration>, io::Result<()>) {
        let (mut sent, mut slept) = (Vec::new(), Vec::new());
        let r = change(s, &[1, 3], control, &value, |w| {
            deliver(
                w,
                |x| match fail_at {
                    Some(n) if sent.len() == n => Err(io::Error::other("nack")),
                    _ => {
                        sent.push(x);
                        Ok(())
                    }
                },
                |d| slept.push(d),
            )
            // as `set` does: nothing landed is Untouched
            .map_err(|e| match sent.len() {
                0 => Failed::Untouched(e),
                _ => Failed::Partial(e),
            })
        });
        (sent, slept, r)
    }

    /// A bus that records writes, echoes reads (like the DIMMs) unless `mute`, fails reads with
    /// the OS error `read_error`, and fails the write numbered `fail_at`.
    #[derive(Clone, Default)]
    struct FakeBus {
        log: std::sync::Arc<std::sync::Mutex<Vec<Write>>>,
        mute: bool,
        read_error: Option<i32>,
        fail_at: Option<usize>,
    }

    impl Bus for FakeBus {
        fn read_byte_data(&self, reg: u8) -> io::Result<u8> {
            if let Some(e) = self.read_error {
                return Err(io::Error::from_raw_os_error(e));
            }
            Ok(if self.mute { 0 } else { reg })
        }
        fn write_byte_data(&self, reg: u8, value: u8) -> io::Result<()> {
            let mut log = self.log.lock().unwrap();
            if self.fail_at == Some(log.len()) {
                return Err(io::Error::other("nack"));
            }
            log.push((reg, value));
            Ok(())
        }
    }

    fn dram_on(bus: &FakeBus) -> HyperxDram {
        let adapter = Adapter {
            dev: "/dev/null".into(),
            name: "test".into(),
            pci: None,
        };
        let mut d = HyperxDram::new(adapter, &[1, 3]);
        d.bus = Some(Box::new(bus.clone()));
        d
    }

    /// #625: FURY sticks without lights have the same SPD.
    #[test]
    fn sticks_without_lights_offer_nothing_until_a_controller_answers() {
        let ids = |d: &mut HyperxDram| -> Vec<String> {
            let c = d.controls().unwrap();
            c.into_iter().map(|c| c.id.to_string()).collect()
        };
        let nobody = FakeBus {
            read_error: Some(libc::ENXIO),
            ..FakeBus::default()
        };
        let other = FakeBus {
            mute: true,
            ..FakeBus::default()
        };
        for bus in [nobody, other] {
            let mut d = dram_on(&bus);
            assert_eq!(ids(&mut d), ["lights"]);
            assert!(d.bus.is_none(), "the sticks' start is still to come");
            let plan = d.scene(&Scene::Off);
            assert!(
                matches!(plan.fit, crate::model::Fit::Unsupported(_)) && plan.changes.is_empty()
            );
            assert!(d.set("mode", &Value::Index(STATIC)).is_err());
            assert!(bus.log.lock().unwrap().is_empty(), "nothing written");
            // one missed answer hides nothing for good
            d.bus = Some(Box::new(FakeBus::default()));
            assert_eq!(ids(&mut d), ["mode", "reset"]);
            assert!(!d.scene(&Scene::Off).changes.is_empty());
        }
        // a busy bus says nothing about the sticks
        let mut d = dram_on(&FakeBus {
            read_error: Some(libc::EAGAIN),
            ..FakeBus::default()
        });
        let e = d.controls().unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EAGAIN));
        assert!(d.bus.is_none());
        assert!(!d.scene(&Scene::Off).changes.is_empty());
    }

    #[test]
    fn set_sends_each_change_twice_on_the_bus() {
        let bus = FakeBus::default();
        let mut d = dram_on(&bus);
        d.set("color", &Value::Color(RED)).unwrap();
        d.set("brightness", &Value::Number(100.0)).unwrap();
        assert!(bus.log.lock().unwrap().is_empty()); // no mode yet: nothing to send
        d.set("mode", &Value::Index(STATIC)).unwrap();
        let w = encode(Effect::Static {
            color: RED,
            brightness: 100,
        });
        assert_eq!(*bus.log.lock().unwrap(), [w.clone(), w].concat());
        assert_eq!(index(&d.state, "mode"), Some(STATIC));
    }

    #[test]
    fn set_keeps_the_state_when_nothing_reached_the_bus() {
        let bus = FakeBus {
            mute: true,
            ..FakeBus::default()
        };
        let mut d = dram_on(&bus);
        d.set("color", &Value::Color(RED)).unwrap();
        d.set("brightness", &Value::Number(100.0)).unwrap();
        let before = d.state.clone();
        assert!(d.set("mode", &Value::Index(STATIC)).is_err());
        assert!(bus.log.lock().unwrap().is_empty());
        // Debug text, since the unknown timers are NaN and NaN != NaN.
        assert_eq!(format!("{:?}", d.state), format!("{before:?}"));
    }

    #[test]
    fn set_keeps_the_state_when_the_first_write_fails() {
        let bus = FakeBus::default();
        let mut d = dram_on(&bus);
        d.set("color", &Value::Color(RED)).unwrap();
        d.set("brightness", &Value::Number(100.0)).unwrap();
        d.set("mode", &Value::Index(STATIC)).unwrap();
        let before = format!("{:?}", d.state);
        let failing = FakeBus {
            fail_at: Some(bus.log.lock().unwrap().len()),
            ..bus.clone()
        };
        d.bus = Some(Box::new(failing));
        assert!(d.set("color", &Value::Color([0, 0, 255])).is_err());
        assert_eq!(format!("{:?}", d.state), before);
    }

    #[test]
    fn scene_plans_fit_the_controls() {
        assert_eq!(MODES[OFF], "Off");
        assert_eq!(
            scene_plan(&Scene::Off, &[1, 3], Some(PER_LED)).changes,
            [("mode".to_string(), Value::Index(OFF))]
        );
        for sc in [
            Scene::Off,
            Scene::Static([1, 2, 3]),
            Scene::Rainbow,
            Scene::TwoColour([255, 0, 0], [0, 0, 255]),
        ] {
            for current in std::iter::once(None).chain((0..MODES.len()).map(Some)) {
                let plan = scene_plan(&sc, &[1, 3], current);
                assert!(!plan.cost.is_zero(), "{sc:?}");
                // below the board's cheapest scene (0.5 s), so the RAM goes first (#198)
                assert!(
                    plan.cost < Duration::from_millis(500),
                    "{sc:?}: {:?}",
                    plan.cost
                );
                crate::scene::check_plan(&state(), &plan).unwrap_or_else(|e| panic!("{sc:?}: {e}"));
                assert_eq!(plan.changes.last().unwrap().0, "mode", "{sc:?}: mode last");
                let off_first = plan.changes[0] == ("mode".to_string(), Value::Index(OFF));
                let per_led = current.is_some_and(|m| MODES[m].starts_with("Per-LED"));
                assert_eq!(
                    off_first,
                    per_led || sc == Scene::Off,
                    "{sc:?} from {current:?}"
                );
            }
        }
    }

    /// What a two-colour scene sends, starting in `start`.
    fn two_colour_scene_from(start: usize) -> Vec<Write> {
        let bus = FakeBus::default();
        let mut d = dram_on(&bus);
        d.set("mode", &Value::Index(start)).unwrap(); // a known mode, as after any use
        bus.log.lock().unwrap().clear();
        let plan = d.scene(&Scene::TwoColour([255, 0, 0], [0, 0, 255]));
        for (id, v) in &plan.changes {
            d.set(id, v).unwrap();
        }
        bus.log.lock().unwrap().clone()
    }

    /// The final write of a two-colour scene: all ten LEDs, twice.
    fn two_colour_look() -> Vec<Write> {
        let led = |c: Rgb| Led {
            color: c,
            brightness: 100,
        };
        let (red, blue) = (led([255, 0, 0]), led([0, 0, 255]));
        let leds = [red, blue, red, blue, red];
        let w = encode_independent(Independent::Static, &[(1, leds), (3, leds)]);
        [w.clone(), w].concat()
    }

    #[test]
    fn a_scene_goes_out_as_one_final_write_of_the_whole_look() {
        // From Static: the brightness resends Static, the LED colours are kept, not sent, and
        // the mode write carries all ten LEDs.
        let b = without(
            &encode(Effect::Static {
                color: [0; 3],
                brightness: 100,
            }),
            |r| (0xEC..=0xEE).contains(&r),
        );
        assert_eq!(
            two_colour_scene_from(STATIC),
            [b.clone(), b, two_colour_look()].concat()
        );
        // From a per-LED mode: Off first, then nothing until the mode write.
        for start in [PER_LED, PER_LED_BLINK, CHASE_DOWN, CHASE_UP] {
            let off = encode(Effect::Off);
            assert_eq!(
                two_colour_scene_from(start),
                [off.clone(), off, two_colour_look()].concat(),
                "from {start}"
            );
        }
    }

    #[test]
    fn a_colour_rainbow_does_not_use_is_kept_not_sent() {
        let bus = FakeBus::default();
        let mut d = dram_on(&bus);
        d.set("mode", &Value::Index(RAINBOW)).unwrap();
        bus.log.lock().unwrap().clear();
        d.set("color", &Value::Color(RED)).unwrap();
        assert!(bus.log.lock().unwrap().is_empty());
        // and shows once a mode uses it
        d.set("mode", &Value::Index(STATIC)).unwrap();
        assert!(bus.log.lock().unwrap().contains(&(0xEC, 0xFF)));
    }

    #[test]
    fn the_rainbow_scene_from_a_comet_switches_once_to_the_fast_rainbow() {
        let bus = FakeBus::default();
        let mut d = dram_on(&bus);
        d.set("brightness", &Value::Number(100.0)).unwrap();
        d.set("mode", &Value::Index(COMET)).unwrap();
        let plan = d.scene(&Scene::Rainbow);
        assert!(!plan.changes.iter().any(|(id, _)| id == "timer"));
        bus.log.lock().unwrap().clear();
        for (id, v) in &plan.changes {
            d.set(id, v).unwrap();
        }
        // the brightness resends the Comet as it was, then the fast rainbow; no fast comet
        let fast = encode(Effect::Rainbow {
            brightness: 100,
            timer: Effect::RAINBOW_TIMER.1,
        });
        let log = bus.log.lock().unwrap().clone();
        assert!(log.ends_with(&[fast.clone(), fast].concat()));
        // a timer step would resend the Comet at 0x0064 too: two more D2←64
        assert_eq!(log.iter().filter(|&&w| w == (0xD2, 0x64)).count(), 2);
    }

    #[test]
    fn the_rainbow_scene_is_the_fast_rainbow_also_from_a_slow_one() {
        let bus = FakeBus::default();
        let mut d = dram_on(&bus);
        d.set("reset", &Value::Trigger).unwrap(); // Rainbow at its slow timer, 0x07D0
        let plan = d.scene(&Scene::Rainbow);
        bus.log.lock().unwrap().clear();
        for (id, v) in &plan.changes {
            d.set(id, v).unwrap();
        }
        let fast = encode(Effect::Rainbow {
            brightness: 100,
            timer: Effect::RAINBOW_TIMER.1,
        });
        assert!(
            bus.log
                .lock()
                .unwrap()
                .ends_with(&[fast.clone(), fast].concat())
        );
    }

    #[test]
    fn a_strip_colour_outside_the_per_led_modes_sends_nothing() {
        let mut s = state();
        after(&mut s, &[("mode", Value::Index(STATIC))]);
        assert_eq!(after(&mut s, &[("slot1", Value::LedColor(0, RED))]), None);
        // but it's kept, and shows once the mode is per-LED
        let w = after(&mut s, &[("mode", Value::Index(PER_LED))]).unwrap();
        assert!(w.contains(&(led_regs(1, 0).unwrap()[0], 0xFF)));
    }

    #[test]
    fn set_forgets_what_a_failed_second_pass_touched() {
        let bus = FakeBus {
            fail_at: Some(14),
            ..FakeBus::default()
        };
        let mut d = dram_on(&bus);
        d.set("color", &Value::Color(RED)).unwrap();
        d.set("brightness", &Value::Number(100.0)).unwrap();
        assert!(d.set("mode", &Value::Index(STATIC)).is_err());
        assert_eq!(bus.log.lock().unwrap().len(), 14);
        assert_eq!(index(&d.state, "mode"), None);
    }

    #[test]
    fn a_change_goes_out_twice() {
        let mut s = state();
        after(
            &mut s,
            &[
                ("color", Value::Color(RED)),
                ("brightness", Value::Number(100.0)),
            ],
        );
        let (sent, slept, r) = change_on_fake_bus(&mut s, "mode", Value::Index(STATIC), None);
        r.unwrap();
        let w = encode(Effect::Static {
            color: RED,
            brightness: 100,
        });
        assert_eq!(sent, [w.clone(), w].concat());
        let ms = Duration::from_millis;
        assert_eq!(slept, [ms(20), ms(50), ms(20)]);
        assert_eq!(index(&s, "mode"), Some(STATIC));
    }

    #[test]
    fn a_failed_second_pass_leaves_the_mode_and_touched_controls_unknown() {
        let mut s = state();
        after(
            &mut s,
            &[
                ("mode", Value::Index(PER_LED)),
                ("slot1", Value::LedColor(0, RED)),
                ("color", Value::Color(RED)),
                ("brightness", Value::Number(100.0)),
                ("mode", Value::Index(STATIC)),
            ],
        );
        // Static is 11 writes a pass: write 14 (0-based) is the second pass's mode-frame apply,
        // so the second pass's colour frame never goes out.
        let (sent, _, r) =
            change_on_fake_bus(&mut s, "color", Value::Color([0, 0, 0xFF]), Some(14));
        assert!(r.is_err());
        assert_eq!(sent.len(), 14);
        assert_eq!(index(&s, "mode"), None);
        assert!(number(&s, "brightness").is_nan());
        assert!(
            s.iter()
                .any(|c| c.id == "color" && c.kind == Kind::Color(None))
        );
        // Static wrote no LED register, so the per-LED colour stays known.
        assert!(s.iter().any(|c| c.id == "slot1"
            && matches!(&c.kind, Kind::Strip { colors, .. } if colors[0] == Some(RED))));
    }

    #[test]
    fn a_failed_per_led_send_forgets_the_leds_it_wrote() {
        let mut s = state();
        after(
            &mut s,
            &[
                ("mode", Value::Index(PER_LED)),
                ("slot1", Value::LedColor(0, RED)),
                ("slot3", Value::LedColor(2, RED)),
            ],
        );
        let (_, _, r) = change_on_fake_bus(&mut s, "slot1", Value::LedColor(1, RED), Some(5));
        assert!(r.is_err());
        let strip = |id: &str| {
            s.iter()
                .find_map(|c| match &c.kind {
                    Kind::Strip { colors, .. } if c.id == id => Some(colors.clone()),
                    _ => None,
                })
                .unwrap()
        };
        // Every known LED was in the send: all forgotten, the never-set ones stay unknown.
        assert!(strip("slot1").iter().all(Option::is_none));
        assert!(strip("slot3").iter().all(Option::is_none));
        assert_eq!(index(&s, "mode"), None);
    }

    #[test]
    fn per_led_writes_only_known_leds_of_detected_blocks() {
        let mut s = state();
        let w = after(
            &mut s,
            &[
                ("mode", Value::Index(PER_LED)),
                ("slot1", Value::LedColor(0, RED)),
            ],
        );
        let [r, g, b, _] = led_regs(1, 0).unwrap();
        assert_eq!(
            w,
            Some(two(&[(0xE5, 0x21)], &[(r, 0xFF), (g, 0x00), (b, 0x10)]))
        );
        let w = after(&mut s, &[("brightness", Value::Number(40.0))]).unwrap();
        let bri: Vec<Write> = [1u8, 3]
            .iter()
            .flat_map(|&b| (0..5).map(move |n| (led_regs(b, n).unwrap()[3], 0x28)))
            .collect();
        assert!(bri.iter().all(|x| w.contains(x)) && w.contains(&(r, 0xFF)));
        assert!(!w.contains(&(led_regs(1, 1).unwrap()[0], 0))); // unknown LED colours unwritten
    }

    #[test]
    fn plan_survives_a_short_strip() {
        let mut s = state();
        after(
            &mut s,
            &[
                ("mode", Value::Index(PER_LED)),
                ("slot1", Value::LedColor(0, RED)),
            ],
        );
        for c in s.iter_mut() {
            if let Kind::Strip { colors, .. } = &mut c.kind {
                colors.truncate(2);
            }
        }
        let w = plan(&s, &[1, 3]).unwrap();
        assert!(w.contains(&(0x41, 0xFF)) && check(&w).is_ok());
    }

    #[test]
    fn resending_the_same_mode_keeps_its_timers() {
        let mut s = state();
        after(
            &mut s,
            &[
                ("mode", Value::Index(COMET)),
                ("timer", Value::Number(300.0)),
            ],
        );
        after(&mut s, &[("mode", Value::Index(COMET))]);
        assert_eq!(number(&s, "timer"), 300.0);
    }

    #[test]
    fn led_count_is_refused_on_the_fixed_strips() {
        let mut s = state();
        after(&mut s, &[("mode", Value::Index(PER_LED))]);
        for n in [0, 4, 5] {
            assert_eq!(
                update(&s, &[1, 3], "slot1", &Value::LedCount(n))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        // so the page shows no LED count (#498)
        let strips = s.iter().filter_map(|c| match c.kind {
            Kind::Strip { max_leds, .. } => Some(max_leds),
            _ => None,
        });
        assert_eq!(strips.collect::<Vec<_>>(), [0, 0]);
    }

    #[test]
    fn reset_writes_factory_rainbow_at_full_brightness_and_forgets_timers() {
        let mut s = state();
        after(
            &mut s,
            &[
                ("mode", Value::Index(BLINK)),
                ("brightness", Value::Number(0.0)),
            ],
        );
        let w = after(&mut s, &[("reset", Value::Trigger)]);
        assert_eq!(w, Some(encode_factory()));
        assert_eq!(index(&s, "mode"), Some(RAINBOW));
        assert_eq!(number(&s, "brightness"), 100.0);
        assert!(number(&s, "on_time").is_nan());
        assert_eq!(number(&s, "timer"), 2000.0);
    }

    #[test]
    fn every_mode_plans_onto_the_allowlist() {
        for (mode, name) in MODES.iter().enumerate() {
            let mut s = state();
            let changes = [
                ("color", Value::Color(RED)),
                ("brightness", Value::Number(1.0)),
                ("mode", Value::Index(mode)),
            ];
            let w = after(&mut s, &changes).unwrap();
            assert!(check(&w).is_ok(), "{name}");
        }
        assert_eq!(
            after(&mut state(), &[("mode", Value::Index(MODES.len() - 1))]),
            Some(encode(Effect::Off))
        );
    }

    /// SPD bytes as read on this PC from /sys/bus/i2c/devices/21-0051/eeprom.
    fn spd() -> Vec<u8> {
        let mut s = vec![0; 512];
        s[2] = 0x0C;
        s[320..322].copy_from_slice(&[0x01, 0x98]);
        s[329..349].copy_from_slice(b"KF3600C18D4/16GX    ");
        s[359] = 0x01;
        s
    }

    #[test]
    fn brightness_registers_are_exactly_dd_and_the_per_led_ones() {
        let mut expected = vec![0xDD];
        for b in 0..4 {
            for n in 0..5 {
                expected.push(led_regs(b, n).unwrap()[3]);
            }
        }
        for reg in 0..=u8::MAX {
            assert_eq!(is_brightness(reg), expected.contains(&reg), "{reg:#04x}");
        }
    }

    #[test]
    fn check_refuses_the_whole_list_on_one_bad_write() {
        assert!(check(&encode(Effect::Off)).is_ok());
        assert!(check(&[(0xE1, 0x01), (0xE2, 0x00)]).is_err());
        assert!(check(&[(0x21, 0x65)]).is_err());
        assert!(check(&[(0xDD, 0x65)]).is_err());
        assert!(check(&[(0x11, 0xFF), (0x21, 0x64)]).is_ok());
    }

    #[test]
    fn identifies_kingston_fury_ddr4() {
        assert_eq!(
            identify(&spd()),
            Some(Dimm {
                part: "KF3600C18D4/16GX".into(),
            })
        );
    }

    #[test]
    fn rejects_other_modules() {
        let mut ddr5 = spd();
        ddr5[2] = 0x12;
        let mut other_vendor = spd();
        other_vendor[321] = 0x2C;
        let mut other_part = spd();
        other_part[329..331].copy_from_slice(b"CM");
        let mut predator = spd();
        predator[359] = 0;
        for s in [ddr5, other_vendor, other_part, predator, vec![0; 100]] {
            assert_eq!(identify(&s), None);
        }
    }

    /// The commands of a user who turns the restore switch on, then sets `changes`.
    fn by_hand(id: &str, changes: &[(&str, Value)]) -> Vec<Command> {
        let on = [(crate::restore::TOGGLE, Value::Bool(true))];
        let set = |(control, value): &(&str, Value)| Command::Set {
            device: id.into(),
            control: control.to_string(),
            value: value.clone(),
            seen: 0,
        };
        on.iter().chain(changes).map(set).collect()
    }

    /// Runs the app's worker over `commands` on sticks named `name`: what went on the bus.
    fn run_worker(name: &str, bus: &FakeBus, commands: Vec<Command>) -> Vec<Write> {
        let mut d = dram_on(bus);
        d.adapter.name = name.into();
        let (tx, rx) = std::sync::mpsc::channel();
        commands.into_iter().for_each(|c| tx.send(c).unwrap());
        drop(tx);
        crate::worker::run(vec![Box::new(d)], rx, |_| {});
        std::mem::take(&mut *bus.log.lock().unwrap())
    }

    #[test]
    fn the_restore_switch_says_when_it_restores() {
        let d = dram_on(&FakeBus::default());
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Command::Refresh).unwrap();
        drop(tx);
        let labels = std::sync::Mutex::new(Vec::new());
        crate::worker::run(vec![Box::new(d)], rx, |u| {
            if let crate::worker::Update::Device(state) = u {
                let toggle = |c: &&Control| c.id == crate::restore::TOGGLE;
                let label = state.controls.iter().find(toggle);
                let label = label.map(|c| (c.label.clone(), c.help.clone().unwrap()));
                labels.lock().unwrap().extend(label);
            }
        });
        let want = "Restore at start and after sleep";
        let labels = labels.into_inner().unwrap();
        let (label, help) = labels.last().unwrap();
        assert_eq!(label, want);
        assert!(
            help.contains("when RGB GUI starts and after sleep"),
            "{help}"
        );
    }

    /// The saved section of the sticks named `name`, which it removes.
    fn take_saved(name: &str) -> crate::config::Settings {
        use crate::config::{SETTINGS, load_in, save_in};
        let id = format!("hyperx_dram:{name}");
        let saved = load_in(SETTINGS, &id);
        save_in(SETTINGS, &id, &Default::default()).unwrap();
        saved
    }

    #[test]
    fn a_restore_sends_the_last_look_in_one_double_write() {
        let mode = |m| ("mode", Value::Index(m));
        let bright = ("brightness", Value::Number(100.0));
        let red = ("color", Value::Color([0xFF, 0, 0]));
        let two = Scene::TwoColour([0xFF, 0, 0], [0, 0, 0xFF]);
        // (look, what the user sets, then a scene)
        let looks = [
            (
                "static red",
                vec![mode(STATIC), red.clone(), bright.clone()],
                None,
            ),
            ("two colours", vec![], Some(two)),
            (
                "blink with a time of its own",
                vec![
                    mode(BLINK),
                    red.clone(),
                    bright.clone(),
                    ("on_time", Value::Number(500.0)),
                ],
                None,
            ),
            (
                "a chase with its own colours and speed",
                vec![
                    mode(CHASE_UP),
                    bright.clone(),
                    ("slot1", Value::LedColor(0, [0xFF, 0, 0])),
                    ("slot3", Value::LedColor(4, [0, 0, 0xFF])),
                    ("timer", Value::Number(700.0)),
                ],
                None,
            ),
            (
                "a blink in random colours at its own speed",
                vec![
                    mode(RANDOM_BLINK),
                    bright.clone(),
                    ("timer", Value::Number(700.0)),
                ],
                None,
            ),
            // the Comet's timer must not end up in the Rainbow, nor the Two colours' LEDs
            (
                "a scene over a comet",
                vec![
                    mode(COMET),
                    red.clone(),
                    bright.clone(),
                    ("timer", Value::Number(700.0)),
                ],
                Some(Scene::Rainbow),
            ),
            (
                "off",
                vec![mode(STATIC), red.clone(), bright.clone(), mode(OFF)],
                None,
            ),
        ];
        for (look, changes, scene) in looks {
            let name = format!("restore {look}");
            let bus = FakeBus::default();
            let mut commands = by_hand(&format!("hyperx_dram:{name}"), &changes);
            commands.extend(scene.map(Command::Scene));
            let hand = run_worker(&name, &bus, commands);
            // the next app start, on its own and however often it is asked again
            let restored = run_worker(&name, &bus, vec![Command::Refresh]);
            let asked = vec![Command::Refresh, Command::Restore, Command::Refresh];
            assert_eq!(run_worker(&name, &bus, asked), restored, "{look}");
            println!("RAM, {look}\n by hand:  {hand:02x?}\n restored: {restored:02x?}");
            assert!(!restored.is_empty(), "{look}");
            assert!(hand.ends_with(&restored), "{look}");
            let (first, second) = restored.split_at(restored.len() / PASSES);
            assert_eq!(first, second, "{look}: one write, sent twice");
            assert!(
                first.iter().filter(|w| **w == (REG_APPLY, 0x01)).count() <= 3,
                "{look}: one change"
            );
            // and `rgbgui --apply` the same
            let mut d = dram_on(&bus);
            d.adapter.name = name.clone();
            crate::worker::apply(vec![Box::new(d)], &AtomicBool::new(false));
            assert_eq!(*bus.log.lock().unwrap(), restored, "{look}");
            take_saved(&name);
        }
    }

    #[test]
    fn a_reset_replaces_the_saved_look() {
        let name = "restore reset";
        let bus = FakeBus::default();
        let changes = [
            ("mode", Value::Index(STATIC)),
            ("color", Value::Color(RED)),
            ("reset", Value::Trigger),
        ];
        run_worker(
            name,
            &bus,
            by_hand(&format!("hyperx_dram:{name}"), &changes),
        );
        let saved = take_saved(name);
        assert_eq!(saved["mode"], "choice:Rainbow");
        assert_eq!(saved["timer"], "number:2000");
        assert_eq!(saved["brightness"], "number:100");
        assert!(!saved.contains_key("color"));
    }

    #[test]
    fn a_failed_write_keeps_the_saved_look_until_a_new_one_is_written() {
        let name = "restore partial";
        let id = format!("hyperx_dram:{name}");
        let changes = [
            ("mode", Value::Index(STATIC)),
            ("color", Value::Color(RED)),
            ("mode", Value::Index(COMET)),
            // waits behind it, and then only for a mode: nothing is sent
            ("color", Value::Color([0, 0, 0xFF])),
        ];
        let bus = FakeBus::default();
        let sent = run_worker(name, &bus, by_hand(&id, &changes[..2])).len();
        let look = take_saved(name);
        assert_eq!(look["mode"], "choice:Static");
        // the bus fails inside the switch to Comet: the page shows "—", the file the last look
        for n in [3, 4] {
            let bus = FakeBus {
                fail_at: Some(sent + 2),
                ..FakeBus::default()
            };
            run_worker(name, &bus, by_hand(&id, &changes[..n]));
            assert_eq!(take_saved(name), look, "{n} changes");
        }
    }

    #[test]
    fn a_wake_right_after_a_restore_sends_the_look_once_more() {
        let name = "restore wake";
        let changes = [
            ("mode", Value::Index(STATIC)),
            ("color", Value::Color(RED)),
            ("brightness", Value::Number(100.0)),
        ];
        let bus = FakeBus::default();
        run_worker(
            name,
            &bus,
            by_hand(&format!("hyperx_dram:{name}"), &changes),
        );
        let once = run_worker(name, &bus, vec![]);
        assert!(!once.is_empty(), "the start restores with no command");
        let woke = run_worker(name, &bus, vec![Command::Woke]);
        assert_eq!(woke, [once.clone(), once].concat());
        take_saved(name);
        // with the switch off nothing is sent, and the page stops claiming the old look
        let mut d = dram_on(&bus);
        d.adapter.name = name.into();
        let (tx, rx) = std::sync::mpsc::channel();
        for (control, value) in changes {
            let (device, control) = (d.id(), control.into());
            let set = Command::Set {
                device,
                control,
                value,
                seen: 0,
            };
            tx.send(set).unwrap();
        }
        tx.send(Command::Woke).unwrap();
        drop(tx);
        let mode = std::sync::Mutex::new(None);
        crate::worker::run(vec![Box::new(d)], rx, |u| {
            if let crate::worker::Update::Device(s) = u {
                *mode.lock().unwrap() = Some((s.seq, index(&s.controls, "mode")));
            }
        });
        assert_eq!(mode.into_inner().unwrap(), Some((4, None)));
    }

    #[test]
    fn a_look_that_cant_be_read_in_full_isnt_sent() {
        use crate::config::{SETTINGS, save_in};
        let name = "restore damaged";
        let good = [
            (crate::restore::TOGGLE, "on"),
            ("mode", "choice:Static"),
            ("color", "color:ff0000"),
        ];
        for (id, text) in [("mode", "choice:Breathing"), ("color", "color:ff00")] {
            let mut saved: crate::config::Settings = good.map(|(k, v)| (k.into(), v.into())).into();
            saved.insert(id.into(), text.into());
            save_in(SETTINGS, &format!("hyperx_dram:{name}"), &saved).unwrap();
            assert_eq!(run_worker(name, &FakeBus::default(), vec![]), [], "{id}");
            assert_eq!(take_saved(name), saved, "{id}: kept");
        }
    }

    #[test]
    fn a_new_look_replaces_a_damaged_one() {
        use crate::config::{SETTINGS, save_in};
        let name = "restore damaged new";
        let id = format!("hyperx_dram:{name}");
        for new in [RAINBOW, BLINK] {
            let saved = [("mode", "choice:Static"), ("color", "color:ff00")];
            let saved = saved.map(|(k, v)| (k.into(), v.into())).into();
            save_in(SETTINGS, &id, &saved).unwrap();
            let mode = [("mode", Value::Index(new))];
            let hand = run_worker(name, &FakeBus::default(), by_hand(&id, &mode));
            let next = run_worker(name, &FakeBus::default(), vec![]);
            assert!(!next.is_empty() && next.iter().all(|w| hand.contains(w)));
            take_saved(name);
        }
    }

    /// Reads 1 to 3 are the start's: the list, and two around its restore.
    #[test]
    fn a_ram_bus_that_comes_back_late_after_a_wake_gets_its_look() {
        let name = "restore late";
        let changes = [("mode", Value::Index(STATIC)), ("color", Value::Color(RED))];
        let id = format!("hyperx_dram:{name}");
        run_worker(name, &FakeBus::default(), by_hand(&id, &changes));
        let once = run_worker(name, &FakeBus::default(), vec![]);
        let bus = FakeBus::default();
        let mut d = dram_on(&bus);
        d.adapter.name = name.into();
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Command::Woke).unwrap();
        tx.send(Command::Refresh).unwrap();
        drop(tx);
        let d = crate::worker::Away {
            device: Box::new(d),
            away: 4..5,
            reads: 0,
        };
        crate::worker::run(vec![Box::new(d)], rx, |_| {});
        let log = bus.log.lock().unwrap().clone();
        assert_eq!(log, [once.clone(), once].concat());
        take_saved(name);
    }

    #[test]
    fn a_start_counts_only_once_the_sticks_have_answered() {
        let mute = FakeBus {
            mute: true,
            ..FakeBus::default()
        };
        let mut d = dram_on(&mute);
        assert_eq!(d.controls().unwrap()[0].id, "lights");
        assert_eq!(d.take_reconnected(), None);
        d.bus = Some(Box::new(FakeBus::default()));
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), Some(Reconnect::PoweredOn));
        assert_eq!(d.take_reconnected(), None);
    }

    #[test]
    fn a_mute_controller_gets_no_restore() {
        let name = "restore mute";
        let id = format!("hyperx_dram:{name}");
        let changes = [("mode", Value::Index(STATIC)), ("color", Value::Color(RED))];
        run_worker(name, &FakeBus::default(), by_hand(&id, &changes));
        let mute = FakeBus {
            mute: true,
            ..FakeBus::default()
        };
        assert_eq!(run_worker(name, &mute, vec![Command::Restore]), []);
        assert_eq!(
            take_saved(name)["mode"],
            "choice:Static",
            "kept for the next try"
        );
    }

    #[test]
    fn nothing_is_saved_or_restored_with_the_switch_off() {
        let name = "restore off";
        let bus = FakeBus::default();
        run_worker(name, &bus, vec![Command::Scene(Scene::Rainbow)]);
        assert_eq!(run_worker(name, &bus, vec![Command::Restore]), []);
        assert!(take_saved(name).is_empty(), "off by default");
    }
}
