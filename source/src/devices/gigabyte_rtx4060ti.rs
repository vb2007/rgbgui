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
    /// GCC's "Cycle".
    ColorCycle = 0x10,
    /// OpenRGB only, not in GCC. Not offered until a visual test shows it differs from Cycle.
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
/// write, which stops a hardware cycle.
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

/// GCC scales every colour on the host to keep the LEDs inside its drive range:
/// ×0.35 when all channels are above 150, else ×0.6, truncated (GvLedLib, per the #7 verifier).
/// White becomes `59 59 59`, as in GCC's capture.
pub fn gcc_scale(rgb: [u8; 3]) -> [u8; 3] {
    let k = if rgb.iter().all(|&c| c > 150) {
        0.35
    } else {
        0.6
    };
    rgb.map(|c| (c as f32 * k) as u8)
}

/// Firmware version from identify byte 1: `0x10` is 1.0.
pub fn firmware(id: Identity) -> String {
    format!("{}.{}", id.0[0] >> 4, id.0[0] & 0x0F)
}

/// GCC's effect names.
const MODES: [&str; 6] = ["Static", "Pulse", "Flash", "Double Flash", "Cycle", "Off"];
const OFF: usize = 5;
const MODE_VALUES: [Mode; 5] = [
    Mode::Static,
    Mode::Breathing,
    Mode::Flashing,
    Mode::DualFlashing,
    Mode::ColorCycle,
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
        // shortcut: exact match until the first live identify passes; then match GCC
        // (byte 0 AB, byte 3 in {03, 06, 0F}, firmware 1.0 only).
        return Err(io::Error::other(format!(
            "unrecognised controller firmware {id:?}, not writing"
        )));
    }
    Ok(id)
}

struct Gpu {
    adapter: Adapter,
    bus: Option<I2c>,
    firmware: Option<Identity>,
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
            Control::new(
                "raw_color",
                "Raw colour (skip GCC's LED scaling)",
                Kind::Toggle(Some(false)),
            ),
            Control::new("save", "Save to card", Kind::Action),
        ];
        Self {
            adapter,
            bus: None,
            firmware: None,
            state,
        }
    }

    fn bus(&mut self) -> io::Result<&I2c> {
        if self.bus.is_none() {
            let bus = I2c::open(&self.adapter, ADDRESS)?;
            self.firmware = Some(identify(&bus)?);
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
    let (
        Kind::Color(rgb),
        Kind::Slider { value: speed, .. },
        Kind::Slider { value: bright, .. },
        Kind::Toggle(raw),
    ) = (
        kind(&s, "color"),
        kind(&s, "speed"),
        kind(&s, "brightness"),
        kind(&s, "raw_color"),
    )
    else {
        unreachable!("fixed control list")
    };
    let mode = MODE_VALUES[mode];
    // Fusion-family breathing fails below full brightness; GCC always sends 0x63.
    let bright = if mode == Mode::Breathing {
        BRIGHTNESS_MAX
    } else {
        *bright as u8
    };
    let scaled = |c: [u8; 3]| if *raw == Some(true) { c } else { gcc_scale(c) };
    let mut cmds = apply(
        mode,
        *speed as u8,
        bright,
        rgb.map(scaled).unwrap_or_default(),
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
            ("color" | "raw_color", Some(m)) => MODE_VALUES[m].uses_color(),
            ("speed", Some(0)) | ("brightness", Some(1)) => false,
            _ => true,
        };
        let fw = self
            .firmware
            .map_or("unknown until first change".into(), firmware);
        let mut list: Vec<_> = self.state.iter().filter(shown).cloned().collect();
        list.push(Control::new(
            "firmware",
            "Controller firmware",
            Kind::Readout(fw),
        ));
        Ok(list)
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
                [0x40, 0x00, 0x96, 0x99]
            ]
        );
    }

    #[test]
    fn pulse_forces_full_brightness_and_scales_colour() {
        let mut s = gpu().state;
        set(&mut s, "mode", &Value::Index(1)).unwrap();
        set(&mut s, "speed", &Value::Number(9.0)).unwrap();
        set(&mut s, "brightness", &Value::Number(10.0)).unwrap();
        set(&mut s, "color", &Value::Color([1, 2, 3])).unwrap();
        assert_eq!(
            commands(&s).unwrap(),
            vec![
                [0xAC, 0x01, 0x00, 0x00],
                [0x88, 0x02, 0x09, 0x63],
                [0x40, 0, 1, 1]
            ]
        );
        set(&mut s, "raw_color", &Value::Bool(true)).unwrap();
        assert_eq!(commands(&s).unwrap()[2], [0x40, 1, 2, 3]);
        assert!(set(&mut s, "speed", &Value::Number(10.0)).is_err());
        assert!(set(&mut s, "brightness", &Value::Number(100.0)).is_err());
    }

    #[test]
    fn off_mode_sends_black_and_keeps_stored_values_unknown() {
        let mut g = gpu();
        set(&mut g.state, "mode", &Value::Index(OFF)).unwrap();
        assert_eq!(commands(&g.state).unwrap(), off());
        let shown: Vec<_> = g.controls().unwrap().into_iter().map(|c| c.id).collect();
        assert_eq!(shown, ["mode", "save", "firmware"]);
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
        let all = [
            "mode",
            "color",
            "speed",
            "brightness",
            "raw_color",
            "save",
            "firmware",
        ];
        assert_eq!(ids(&mut g), all);
        set(&mut g.state, "mode", &Value::Index(0)).unwrap();
        assert_eq!(
            ids(&mut g),
            [
                "mode",
                "color",
                "brightness",
                "raw_color",
                "save",
                "firmware"
            ]
        );
        set(&mut g.state, "mode", &Value::Index(1)).unwrap();
        assert_eq!(
            ids(&mut g),
            ["mode", "color", "speed", "raw_color", "save", "firmware"]
        );
        set(&mut g.state, "mode", &Value::Index(4)).unwrap();
        assert_eq!(
            ids(&mut g),
            ["mode", "speed", "brightness", "save", "firmware"]
        );
        assert_eq!(MODE_VALUES[4], Mode::ColorCycle);
        let fw = g.controls().unwrap().pop().unwrap().kind;
        assert_eq!(fw, Kind::Readout("unknown until first change".into()));
    }

    #[test]
    fn gcc_colour_scaling_matches_capture() {
        assert_eq!(gcc_scale([0xFF, 0xFF, 0xFF]), [0x59, 0x59, 0x59]);
        assert_eq!(gcc_scale([0xFF, 0x00, 0x00]), [0x99, 0x00, 0x00]);
        assert_eq!(gcc_scale([0x00, 0xFB, 0xFF]), [0x00, 0x96, 0x99]);
        // all channels must exceed 150 for the near-white factor
        assert_eq!(gcc_scale([151, 151, 151]), [52, 52, 52]);
        assert_eq!(gcc_scale([150, 255, 255]), [90, 153, 153]);
    }

    #[test]
    fn firmware_from_identify_byte_one() {
        assert_eq!(firmware(REFERENCE), "1.0");
        assert_eq!(firmware(Identity([0x14, 0, 0])), "1.4");
    }

    /// Live gates, then identify. Exits on the first error; nothing is retried.
    fn live_bus() -> I2c {
        let openrgb = std::process::Command::new("pgrep")
            .args(["-afi", "openrgb"])
            .output();
        assert!(openrgb.unwrap().stdout.is_empty(), "openrgb is running");
        let adapter: Vec<_> = i2c::adapters().into_iter().filter(is_our_adapter).collect();
        assert_eq!(adapter.len(), 1, "exactly one matching adapter");
        let holders = std::process::Command::new("fuser")
            .arg(&adapter[0].dev)
            .output();
        assert!(
            holders.unwrap().stdout.is_empty(),
            "another process holds the node"
        );
        assert_eq!(IDENTIFY, [0xAB, 0, 0, 0, 0, 0, 0, 0]);
        println!(
            "{} addr {ADDRESS:#04x}: write {IDENTIFY:02X?}, read 4",
            adapter[0].dev.display()
        );
        let bus = I2c::open(&adapter[0], ADDRESS).unwrap();
        let id = identify(&bus);
        println!("identify -> {id:?}");
        id.unwrap();
        bus
    }

    fn send_live(frames: [[u8; 4]; 3]) {
        let bus = live_bus();
        for f in frames {
            println!("write {f:02X?}");
            bus.write(&f).unwrap();
        }
    }

    // Live tests. Each needs the orchestrator's approval and a cold boot, and is run on its own:
    // `cargo test devices::gigabyte_rtx4060ti::tests::<name> -- --exact --ignored --nocapture`

    /// Sends only the identify command.
    #[test]
    #[ignore]
    fn identify_live() {
        live_bus();
    }

    /// Approved step a: GCC-scaled static red. The user should see the logo turn red.
    #[test]
    #[ignore]
    fn red_live() {
        send_live([PREPARE, [0x88, 0x01, 0x06, 0x63], [0x40, 0x99, 0x00, 0x00]]);
    }

    /// Approved step b: restore OpenRGB's cyan bytes. No save.
    #[test]
    #[ignore]
    fn restore_cyan_live() {
        send_live([PREPARE, [0x88, 0x01, 0x06, 0x63], [0x40, 0x00, 0xFB, 0xFF]]);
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
