//! Gigabyte GeForce RTX 4060 Ti Gaming OC 16G (PCI subsystem 1458:4112).
//!
//! RGB Fusion GPU controller at I2C 0x71 on "NVIDIA i2c adapter 1 at 1:00.0".
//! Framing follows Gigabyte Control Center's own captures on this card
//! (OpenRGB issue #4047): every command is one 4-byte plain I2C write;
//! identify is an 8-byte write followed by a 4-byte read.
//! Nothing but the identify reply can be read back.

pub const SUBSYSTEM: (u16, u16) = (0x1458, 0x4112);
pub const ADAPTER_NAME: &str = "NVIDIA i2c adapter 1 at 1:00.0";
pub const ADDRESS: u16 = 0x71;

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

#[cfg(test)]
mod tests {
    use super::*;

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
            vec![[0xAC, 0x01, 0x00, 0x00], [0x88, 0x01, 0x06, 0x63], [0x40, 0x59, 0x59, 0x59]]
        );
    }

    #[test]
    fn off_matches_gcc_capture() {
        assert_eq!(off(), vec![[0xAC, 0x01, 0x00, 0x00], [0x88, 0x01, 0x06, 0x63], [0x40, 0x00, 0x00, 0x00]]);
    }

    #[test]
    fn mode_bytes_and_ranges() {
        assert_eq!(mode_cmd(Mode::Breathing, 0, 0), Ok([0x88, 0x02, 0x00, 0x00]));
        assert_eq!(mode_cmd(Mode::Flashing, 9, 0x63), Ok([0x88, 0x04, 0x09, 0x63]));
        assert_eq!(mode_cmd(Mode::DualFlashing, 5, 50), Ok([0x88, 0x08, 0x05, 0x32]));
        assert_eq!(mode_cmd(Mode::ColorCycle, 5, 50), Ok([0x88, 0x10, 0x05, 0x32]));
        assert_eq!(mode_cmd(Mode::SpectrumCycle, 5, 50), Ok([0x88, 0x11, 0x05, 0x32]));
        assert_eq!(mode_cmd(Mode::Static, 10, 0), Err(Error::SpeedOutOfRange(10)));
        assert_eq!(mode_cmd(Mode::Static, 0, 0x64), Err(Error::BrightnessOutOfRange(0x64)));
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
