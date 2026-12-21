//! Gigabyte GeForce RTX 4060 Ti Gaming OC 16G (PCI subsystem 1458:4112).
//!
//! RGB Fusion GPU controller at I2C 0x71 on "NVIDIA i2c adapter 1 at 1:00.0".
//! Framing follows Gigabyte Control Center's own captures on this card
//! (OpenRGB issue #4047): every command is one 4-byte plain I2C write;
//! identify is an 8-byte write followed by a 4-byte read.
//! Nothing but the identify reply can be read back, so every control starts unknown.

use crate::model::{Control, Device, DeviceKind, Kind, Value, apply as apply_value};
use crate::transport::i2c::{self, Adapter, I2c};
use std::io;

pub const PCI_DEVICE: (u16, u16) = (0x10de, 0x2805);
pub const SUBSYSTEM: (u16, u16) = (0x1458, 0x4112);
pub const ADAPTER_NAME: &str = "NVIDIA i2c adapter 1 at 1:00.0";
pub const ADDRESS: u8 = 0x71;

pub const IDENTIFY: [u8; 8] = [0xAB, 0, 0, 0, 0, 0, 0, 0];
/// Sent by GCC before every mode/colour change; meaning unknown.
pub const PREPARE: [u8; 4] = [0xAC, 0x01, 0x00, 0x00];
/// Writes the current state to the controller's flash. Only on explicit user action.
pub const SAVE: [u8; 4] = [0xAA, 0x00, 0x00, 0x00];

pub const SPEED_MAX: u8 = 9;
pub const BRIGHTNESS_MAX: u8 = 0x63;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mode {
    Static = 0x01,
    Breathing = 0x02,
    Flashing = 0x04,
    DualFlashing = 0x08,
    ColorCycle = 0x10,
    SpectrumCycle = 0x11,
}

impl Mode {
    pub fn uses_color(self) -> bool {
        !matches!(self, Mode::ColorCycle | Mode::SpectrumCycle)
    }
}

/// Bytes 1..4 of the identify reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity(pub [u8; 3]);

/// GCC's capture on this card (OpenRGB #4047). Any other accepted identity is
/// different firmware: stop and review before sending mode or colour commands.
pub const REFERENCE: Identity = Identity([0x10, 0x52, 0x03]);

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    BadIdentify([u8; 4]),
    SpeedOutOfRange(u8),
    BrightnessOutOfRange(u8),
}

pub fn parse_identify(reply: [u8; 4]) -> Result<Identity, Error> {
    // A DDC-style bus can echo the command byte for every read: all-0xAB is a mirror, not a controller.
    let mirror = reply == [0xAB; 4];
    if reply[0] != 0xAB || mirror || !matches!(reply[1], 0x10 | 0x11 | 0x12 | 0x14) {
        return Err(Error::BadIdentify(reply));
    }
    Ok(Identity([reply[1], reply[2], reply[3]]))
}

pub fn mode_cmd(mode: Mode, speed: u8, brightness: u8) -> Result<[u8; 4], Error> {
    if speed > SPEED_MAX {
        return Err(Error::SpeedOutOfRange(speed));
    }
    if brightness > BRIGHTNESS_MAX {
        return Err(Error::BrightnessOutOfRange(brightness));
    }
    Ok([0x88, mode as u8, speed, brightness])
}

pub fn color_cmd(r: u8, g: u8, b: u8) -> [u8; 4] {
    [0x40, r, g, b]
}

/// The write sequence GCC sends for one change. Cycle modes skip the colour
/// write, which can interrupt a hardware cycle.
pub fn apply(mode: Mode, speed: u8, brightness: u8, rgb: [u8; 3]) -> Result<Vec<[u8; 4]>, Error> {
    let mut cmds = vec![PREPARE, mode_cmd(mode, speed, brightness)?];
    if mode.uses_color() {
        cmds.push(color_cmd(rgb[0], rgb[1], rgb[2]));
    }
    Ok(cmds)
}

/// GCC's "Off": static mode with black, as seen in its capture. Speed/brightness match GCC's bytes.
pub fn off() -> Vec<[u8; 4]> {
    apply(Mode::Static, 6, BRIGHTNESS_MAX, [0, 0, 0]).expect("constants in range")
}

const MODES: [&str; 7] = [
    "Static",
    "Breathing",
    "Flashing",
    "Dual Flashing",
    "Color Cycle",
    "Spectrum Cycle",
    "Off",
];
const OFF: usize = 6;
const MODE_VALUES: [Mode; 6] = [
    Mode::Static,
    Mode::Breathing,
    Mode::Flashing,
    Mode::DualFlashing,
    Mode::ColorCycle,
    Mode::SpectrumCycle,
];

/// Finds the card's adapter through sysfs only; opens nothing.
pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    let mut found: Vec<_> = i2c::adapters().into_iter().filter(is_our_adapter).collect();
    if found.len() > 1 {
        return Err(io::Error::other(
            "more than one matching adapter, refusing to guess",
        ));
    }
    Ok(found
        .pop()
        .map(|adapter| Box::new(Gpu::new(adapter)) as Box<dyn Device>)
        .into_iter()
        .collect())
}

fn is_our_adapter(a: &Adapter) -> bool {
    a.name == ADAPTER_NAME
        && a.pci.is_some_and(|p| {
            (p.vendor, p.device) == PCI_DEVICE
                && (p.subsystem_vendor, p.subsystem_device) == SUBSYSTEM
        })
}

/// Sends the identify command and checks the reply against the reference card.
pub fn identify(bus: &I2c) -> io::Result<Identity> {
    bus.write(&IDENTIFY)?;
    let mut reply = [0; 4];
    bus.read(&mut reply)?;
    let id = parse_identify(reply).map_err(|e| io::Error::other(format!("{e:?}")))?;
    if id != REFERENCE {
        // shortcut: only the captured firmware is trusted, add others once a capture confirms them.
        return Err(io::Error::other(format!(
            "unrecognised controller firmware {id:?}, not writing"
        )));
    }
    Ok(id)
}

struct Gpu {
    adapter: Adapter,
    bus: Option<I2c>,
    /// What we last wrote; the device can't report it.
    state: Vec<Control>,
}

impl Gpu {
    fn new(adapter: Adapter) -> Self {
        let slider = |max: f32, unit: &str| Kind::Slider {
            value: f32::NAN,
            min: 0.0,
            max,
            step: 1.0,
            unit: unit.into(),
        };
        let state = vec![
            Control::new(
                "mode",
                "Effect",
                Kind::Choice {
                    options: MODES.iter().map(|m| m.to_string()).collect(),
                    index: None,
                },
            ),
            Control::new("color", "Colour", Kind::Color(None)),
            Control::new("speed", "Speed", slider(SPEED_MAX as f32, "")),
            Control::new(
                "brightness",
                "Brightness",
                slider(BRIGHTNESS_MAX as f32, ""),
            ),
            Control::new("save", "Save to card", Kind::Action),
        ];
        Self {
            adapter,
            bus: None,
            state,
        }
    }

    fn bus(&mut self) -> io::Result<&I2c> {
        if self.bus.is_none() {
            let bus = I2c::open(&self.adapter, ADDRESS)?;
            identify(&bus)?;
            self.bus = Some(bus);
        }
        Ok(self.bus.as_ref().expect("just opened"))
    }
}

/// Values used for fields still unknown when the first write needs them; they become known.
/// Colour has none: while it is unknown the colour write is skipped and the card keeps its own.
const DEFAULTS: [(&str, Value); 3] = [
    ("mode", Value::Index(0)),
    ("speed", Value::Number(5.0)),
    ("brightness", Value::Number(BRIGHTNESS_MAX as f32)),
];

fn kind<'a>(state: &'a [Control], id: &str) -> &'a Kind {
    &state
        .iter()
        .find(|c| c.id == id)
        .expect("fixed control list")
        .kind
}

fn mode_of(state: &[Control]) -> Option<usize> {
    match kind(state, "mode") {
        Kind::Choice { index, .. } => *index,
        _ => None,
    }
}

fn is_unknown(k: &Kind) -> bool {
    match k {
        Kind::Choice { index, .. } => index.is_none(),
        Kind::Color(c) => c.is_none(),
        Kind::Slider { value, .. } => value.is_nan(),
        _ => false,
    }
}

/// The writes that put the device into `state`, with unknown fields filled from `DEFAULTS`.
fn commands(state: &[Control]) -> io::Result<Vec<[u8; 4]>> {
    let mut s = state.to_vec();
    fill_defaults(&mut s);
    let mode = mode_of(&s).expect("filled");
    if mode == OFF {
        return Ok(off());
    }
    let (Kind::Color(rgb), Kind::Slider { value: speed, .. }, Kind::Slider { value: bright, .. }) =
        (kind(&s, "color"), kind(&s, "speed"), kind(&s, "brightness"))
    else {
        unreachable!("fixed control list")
    };
    let mut cmds = apply(
        MODE_VALUES[mode],
        *speed as u8,
        *bright as u8,
        rgb.unwrap_or_default(),
    )
    .map_err(|e| io::Error::other(format!("{e:?}")))?;
    if rgb.is_none() {
        cmds.retain(|c| c[0] != 0x40);
    }
    Ok(cmds)
}

fn fill_defaults(state: &mut [Control]) {
    for (id, v) in &DEFAULTS {
        let c = state
            .iter_mut()
            .find(|c| c.id == *id)
            .expect("fixed control list");
        if is_unknown(&c.kind) {
            c.apply(v).expect("defaults in range");
        }
    }
}

impl Device for Gpu {
    fn id(&self) -> String {
        format!("gigabyte_rtx4060ti:{}", self.adapter.dev.display())
    }
    fn name(&self) -> String {
        "Gigabyte RTX 4060 Ti Gaming OC 16G".into()
    }
    fn kind(&self) -> DeviceKind {
        DeviceKind::Gpu
    }

    fn controls(&mut self) -> io::Result<Vec<Control>> {
        let mode = mode_of(&self.state);
        let shown = |c: &&Control| match (&*c.id, mode) {
            (_, Some(OFF)) => matches!(&*c.id, "mode" | "save"),
            ("color", Some(m)) => MODE_VALUES[m].uses_color(),
            ("speed", Some(0)) => false,
            _ => true,
        };
        Ok(self.state.iter().filter(shown).cloned().collect())
    }

    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        if control == "save" {
            let bus = self.bus()?;
            return bus.write(&SAVE);
        }
        let mut next = self.state.clone();
        apply_value(&mut next, control, value)?;
        let cmds = commands(&next)?;
        let bus = self.bus()?;
        for cmd in cmds {
            bus.write(&cmd)?;
        }
        // Off writes Static + black without touching the stored colour, speed or brightness.
        if mode_of(&next) != Some(OFF) {
            fill_defaults(&mut next);
        }
        self.state = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::apply as set;
    use crate::transport::i2c::PciId;

    fn adapter(name: &str, sub: (u16, u16)) -> Adapter {
        Adapter {
            dev: "/dev/i2c-9".into(),
            name: name.into(),
            pci: Some(PciId {
                vendor: 0x10de,
                device: 0x2805,
                subsystem_vendor: sub.0,
                subsystem_device: sub.1,
            }),
        }
    }

    fn gpu() -> Gpu {
        Gpu::new(adapter(ADAPTER_NAME, SUBSYSTEM))
    }

    #[test]
    fn adapter_match_needs_exact_name_and_subsystem() {
        assert!(is_our_adapter(&adapter(ADAPTER_NAME, SUBSYSTEM)));
        assert!(!is_our_adapter(&adapter(
            "NVIDIA i2c adapter 3 at 1:00.0",
            SUBSYSTEM
        )));
        assert!(!is_our_adapter(&adapter(
            "NVIDIA i2c adapter 1 at 2:00.0",
            SUBSYSTEM
        )));
        assert!(!is_our_adapter(&adapter(ADAPTER_NAME, (0x1458, 0x4111))));
        let mut other_gpu = adapter(ADAPTER_NAME, SUBSYSTEM);
        other_gpu.pci.as_mut().unwrap().device = 0x2803;
        assert!(!is_our_adapter(&other_gpu));
        assert!(!is_our_adapter(&Adapter {
            pci: None,
            ..adapter(ADAPTER_NAME, SUBSYSTEM)
        }));
    }

    #[test]
    fn everything_starts_unknown() {
        let g = gpu();
        assert_eq!(mode_of(&g.state), None);
        assert!(
            ["color", "speed", "brightness"]
                .iter()
                .all(|id| is_unknown(kind(&g.state, id)))
        );
    }

    #[test]
    fn unknown_colour_is_not_overwritten() {
        let mut s = gpu().state;
        set(&mut s, "brightness", &Value::Number(50.0)).unwrap();
        assert_eq!(
            commands(&s).unwrap(),
            vec![[0xAC, 0x01, 0x00, 0x00], [0x88, 0x01, 0x05, 0x32]]
        );
        fill_defaults(&mut s);
        assert!(is_unknown(kind(&s, "color")));
    }

    #[test]
    fn first_colour_write_fills_defaults() {
        let mut s = gpu().state;
        set(&mut s, "color", &Value::Color([0x00, 0xFB, 0xFF])).unwrap();
        assert_eq!(
            commands(&s).unwrap(),
            vec![
                [0xAC, 0x01, 0x00, 0x00],
                [0x88, 0x01, 0x05, 0x63],
                [0x40, 0x00, 0xFB, 0xFF]
            ]
        );
    }

    #[test]
    fn breathing_uses_set_speed_and_brightness() {
        let mut s = gpu().state;
        set(&mut s, "mode", &Value::Index(1)).unwrap();
        set(&mut s, "speed", &Value::Number(9.0)).unwrap();
        set(&mut s, "brightness", &Value::Number(10.0)).unwrap();
        set(&mut s, "color", &Value::Color([1, 2, 3])).unwrap();
        assert_eq!(
            commands(&s).unwrap(),
            vec![
                [0xAC, 0x01, 0x00, 0x00],
                [0x88, 0x02, 0x09, 0x0A],
                [0x40, 1, 2, 3]
            ]
        );
        assert!(set(&mut s, "speed", &Value::Number(10.0)).is_err());
        assert!(set(&mut s, "brightness", &Value::Number(100.0)).is_err());
    }

    #[test]
    fn off_mode_sends_black_and_keeps_stored_values_unknown() {
        let mut g = gpu();
        set(&mut g.state, "mode", &Value::Index(OFF)).unwrap();
        assert_eq!(commands(&g.state).unwrap(), off());
        let shown: Vec<_> = g.controls().unwrap().into_iter().map(|c| c.id).collect();
        assert_eq!(shown, ["mode", "save"]);
        assert!(is_unknown(kind(&g.state, "color")));
    }

    #[test]
    fn controls_follow_mode() {
        let ids = |g: &mut Gpu| {
            g.controls()
                .unwrap()
                .into_iter()
                .map(|c| c.id)
                .collect::<Vec<_>>()
        };
        let mut g = gpu();
        assert_eq!(
            ids(&mut g),
            ["mode", "color", "speed", "brightness", "save"]
        );
        set(&mut g.state, "mode", &Value::Index(0)).unwrap();
        assert_eq!(ids(&mut g), ["mode", "color", "brightness", "save"]);
        set(&mut g.state, "mode", &Value::Index(5)).unwrap();
        assert_eq!(ids(&mut g), ["mode", "speed", "brightness", "save"]);
    }

    /// Live: sends only the identify command. Needs the orchestrator's approval and a cold boot.
    /// `cargo test devices::gigabyte_rtx4060ti::tests::identify_live -- --exact --ignored --nocapture`
    #[test]
    #[ignore]
    fn identify_live() {
        assert!(
            std::process::Command::new("pgrep")
                .args(["-afi", "openrgb"])
                .output()
                .unwrap()
                .stdout
                .is_empty()
        );
        let adapter = i2c::adapters()
            .into_iter()
            .filter(is_our_adapter)
            .collect::<Vec<_>>();
        assert_eq!(adapter.len(), 1, "exactly one matching adapter");
        let holders = std::process::Command::new("fuser")
            .arg(&adapter[0].dev)
            .output()
            .unwrap();
        assert!(
            holders.stdout.is_empty(),
            "another process holds {:?}",
            adapter[0].dev
        );
        assert_eq!(IDENTIFY, [0xAB, 0, 0, 0, 0, 0, 0, 0]);
        println!(
            "{} addr {ADDRESS:#04x} write {IDENTIFY:02X?} then read 4",
            adapter[0].dev.display()
        );
        let bus = I2c::open(&adapter[0], ADDRESS).unwrap();
        let id = identify(&bus);
        println!("{id:?}");
        id.unwrap();
    }

    #[test]
    fn identify_matches_gcc_capture() {
        assert_eq!(IDENTIFY, [0xAB, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(parse_identify([0xAB, 0x10, 0x52, 0x03]), Ok(REFERENCE));
    }

    #[test]
    fn identify_other_firmware_is_not_reference() {
        for second in [0x10, 0x11, 0x12, 0x14] {
            let id = parse_identify([0xAB, second, 0x01, 0x07]).unwrap();
            assert_ne!(id, REFERENCE);
        }
    }

    #[test]
    fn identify_rejects_mirror_and_others() {
        assert!(parse_identify([0xAB; 4]).is_err());
        assert!(parse_identify([0xFF, 0x10, 0x52, 0x03]).is_err());
        assert!(parse_identify([0xAB, 0x13, 0x52, 0x03]).is_err());
        assert!(parse_identify([0x00; 4]).is_err());
    }

    #[test]
    fn gcc_static_white_sequence() {
        // GCC capture: AC 01 00 00 / 88 01 06 63 / 40 59 59 59
        assert_eq!(
            apply(Mode::Static, 6, 0x63, [0x59, 0x59, 0x59]).unwrap(),
            vec![
                [0xAC, 0x01, 0x00, 0x00],
                [0x88, 0x01, 0x06, 0x63],
                [0x40, 0x59, 0x59, 0x59]
            ]
        );
    }

    #[test]
    fn off_matches_gcc_capture() {
        assert_eq!(
            off(),
            vec![
                [0xAC, 0x01, 0x00, 0x00],
                [0x88, 0x01, 0x06, 0x63],
                [0x40, 0x00, 0x00, 0x00]
            ]
        );
    }

    #[test]
    fn mode_bytes_and_ranges() {
        assert_eq!(
            mode_cmd(Mode::Breathing, 0, 0),
            Ok([0x88, 0x02, 0x00, 0x00])
        );
        assert_eq!(
            mode_cmd(Mode::Flashing, 9, 0x63),
            Ok([0x88, 0x04, 0x09, 0x63])
        );
        assert_eq!(
            mode_cmd(Mode::DualFlashing, 5, 50),
            Ok([0x88, 0x08, 0x05, 0x32])
        );
        assert_eq!(
            mode_cmd(Mode::ColorCycle, 5, 50),
            Ok([0x88, 0x10, 0x05, 0x32])
        );
        assert_eq!(
            mode_cmd(Mode::SpectrumCycle, 5, 50),
            Ok([0x88, 0x11, 0x05, 0x32])
        );
        assert_eq!(
            mode_cmd(Mode::Static, 10, 0),
            Err(Error::SpeedOutOfRange(10))
        );
        assert_eq!(
            mode_cmd(Mode::Static, 0, 0x64),
            Err(Error::BrightnessOutOfRange(0x64))
        );
    }

    #[test]
    fn cycle_modes_skip_color() {
        assert_eq!(
            apply(Mode::SpectrumCycle, 3, 0x63, [1, 2, 3]).unwrap(),
            vec![[0xAC, 0x01, 0x00, 0x00], [0x88, 0x11, 0x03, 0x63]]
        );
    }

    #[test]
    fn color_and_save_bytes() {
        assert_eq!(color_cmd(0x12, 0x34, 0x56), [0x40, 0x12, 0x34, 0x56]);
        assert_eq!(SAVE, [0xAA, 0x00, 0x00, 0x00]);
    }
}
