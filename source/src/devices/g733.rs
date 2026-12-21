//! Logitech G733 LIGHTSPEED headset (046d:0afe), HID++ 2.0 at device index 0xFF.
//!
//! These functions build and parse the parameter bytes of one HID++ request or reply;
//! the HID++ core adds the report header. Layouts and evidence are in issue #10's research dossier.

/// The HID++ features this driver uses.
pub mod feature {
    pub const COLOR_LED_EFFECTS: u16 = 0x8070;
    pub const EQUALIZER: u16 = 0x8310;
    pub const SIDETONE: u16 = 0x8300;
    pub const ADC_MEASUREMENT: u16 = 0x1F20;
}

/// Function numbers per feature. Only these are ever sent to the device.
pub mod func {
    pub const LED_GET_INFO: u8 = 0;
    pub const LED_GET_ZONE_INFO: u8 = 1;
    pub const LED_GET_EFFECT_INFO: u8 = 2;
    pub const LED_SET_ZONE_EFFECT: u8 = 3;
    pub const LED_GET_ZONE_EFFECT: u8 = 0xE;
    pub const EQ_GET_INFO: u8 = 0;
    pub const EQ_GET_FREQUENCIES: u8 = 1;
    pub const EQ_GET: u8 = 2;
    pub const EQ_SET: u8 = 3;
    pub const SIDETONE_GET: u8 = 0;
    pub const SIDETONE_SET: u8 = 1;
    pub const ADC_GET: u8 = 0;
    pub const AUTO_OFF_GET: u8 = 1;
    pub const AUTO_OFF_SET: u8 = 2;
}

pub const ZONE_LOGO: u8 = 0;
pub const ZONE_PRIMARY: u8 = 1;

/// The user's baseline on both zones: the factory colour cycle. Live tests restore this.
/// shortcut: the factory period and intensity can't be read back (8070 ext caps bit 1); 5 s at 100%
/// is Solaar's cycle default, so the user checks the speed by eye until a power-cycle test shows the real values.
pub const BASELINE: Effect = Effect::Cycle {
    period_ms: 5000,
    intensity: 100,
};

/// A lighting effect. The device addresses effects by their zone-local index, not their ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Off,
    Static {
        rgb: [u8; 3],
    },
    Breathing {
        rgb: [u8; 3],
        period_ms: u16,
        intensity: u8,
    },
    Cycle {
        period_ms: u16,
        intensity: u8,
    },
}

impl Effect {
    /// Zone-local effect index, the same on both zones (dossier 5.1).
    pub fn index(&self) -> u8 {
        match self {
            Effect::Off => 0,
            Effect::Static { .. } => 1,
            Effect::Breathing { .. } => 2,
            Effect::Cycle { .. } => 3,
        }
    }

    /// Effect ID as `getZoneEffectInfo` reports it for `index`.
    pub fn id_of_index(index: u8) -> Option<u16> {
        [0x0000, 0x0001, 0x000A, 0x0003]
            .get(index as usize)
            .copied()
    }
}

/// `setZoneEffect` parameters: zone, effect index, 10 effect bytes, then the persistence byte.
/// `persist` sets p12 to 1 (RAM and flash, as libratbag does); false sends 0 (as OpenRGB does).
pub fn set_zone_effect(zone: u8, effect: &Effect, persist: bool) -> [u8; 13] {
    let mut p = [0u8; 13];
    p[0] = zone;
    p[1] = effect.index();
    let e = &mut p[2..12];
    match *effect {
        Effect::Off => {}
        Effect::Static { rgb } => e[..3].copy_from_slice(&rgb),
        Effect::Breathing {
            rgb,
            period_ms,
            intensity,
        } => {
            e[..3].copy_from_slice(&rgb);
            e[3..5].copy_from_slice(&period(period_ms));
            e[6] = intensity.clamp(1, 100);
        }
        Effect::Cycle {
            period_ms,
            intensity,
        } => {
            e[5..7].copy_from_slice(&period(period_ms));
            e[7] = intensity.clamp(1, 100);
        }
    }
    p[12] = persist as u8;
    p
}

/// Effect period, clamped to the 1000–20000 ms the firmware accepts.
fn period(ms: u16) -> [u8; 2] {
    ms.clamp(1000, 20_000).to_be_bytes()
}

/// `getInfo`: (zone count, extended capabilities). Ext bit 1 means effect settings can't be read back.
pub fn parse_led_info(p: &[u8]) -> (u8, u16) {
    (p[0], u16::from_be_bytes([p[3], p[4]]))
}

/// `getZoneInfo`: (zone, location, effect count). Location 1 is Primary, 2 is Logo.
pub fn parse_zone_info(p: &[u8]) -> (u8, u16, u8) {
    (p[0], u16::from_be_bytes([p[1], p[2]]), p[3])
}

/// `getZoneEffectInfo`: (zone, effect index, effect ID).
pub fn parse_effect_info(p: &[u8]) -> (u8, u8, u16) {
    (p[0], p[1], u16::from_be_bytes([p[2], p[3]]))
}

/// `getZoneEffect`: the active effect's index for `zone`, or None if the reply is for another zone.
/// shortcut: index and ID coincide for today's value (3); confirm it's the index once a breathing write reads back.
pub fn parse_zone_effect(zone: u8, p: &[u8]) -> Option<u8> {
    (p[0] == zone).then_some(p[1])
}

/// EQ `getInfo`: (band count, min dB, max dB). Min and max 0 mean ±range.
pub fn parse_eq_info(p: &[u8]) -> (u8, i8, i8) {
    let range = p[1] as i8;
    let min = if p[3] == 0 { -range } else { p[3] as i8 };
    let max = if p[4] == 0 { range } else { p[4] as i8 };
    (p[0], min, max)
}

/// EQ `getFrequencies(offset)`: the band frequencies in Hz this reply carries, at most 7.
pub fn parse_eq_frequencies(p: &[u8], band_count: u8) -> Vec<u16> {
    let left = band_count.saturating_sub(p[0]).min(7) as usize;
    (0..left)
        .map(|i| u16::from_be_bytes([p[1 + 2 * i], p[2 + 2 * i]]))
        .collect()
}

/// EQ `get(0)` reply: the stored signed dB per band, starting at byte 0 (Solaar; confirmed by the #10 verifier).
pub fn parse_eq(p: &[u8]) -> [i8; 10] {
    std::array::from_fn(|i| p[i] as i8)
}

/// Where an EQ write goes (OpenLogi; unverified on this v1 feature, so treat every write as a flash write).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EqStore {
    Ram = 0x00,
    RamAndEeprom = 0x01,
    Eeprom = 0x02,
}

/// EQ `set` parameters: the store selector, then signed dB per band, clamped to ±`range_db`.
pub fn set_eq(store: EqStore, gains: &[i8; 10], range_db: i8) -> [u8; 11] {
    let mut p = [0u8; 11];
    p[0] = store as u8;
    for (b, g) in p[1..].iter_mut().zip(gains) {
        *b = (*g).clamp(-range_db, range_db) as u8;
    }
    p
}

/// Sidetone level, 0–100, for both `get` replies and `set` parameters.
pub fn set_sidetone(level: u8) -> [u8; 1] {
    [level.min(100)]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    pub millivolts: u16,
    pub charging: bool,
    /// Host-side estimate: the device reports only voltage.
    pub percent: u8,
}

/// ADC `get`: voltage in mV (big-endian), then flags. Bit 1 means charging.
pub fn parse_battery(p: &[u8]) -> Battery {
    let millivolts = u16::from_be_bytes([p[0], p[1]]);
    Battery {
        millivolts,
        charging: p[2] & 0x02 != 0,
        percent: estimate_percent(millivolts),
    }
}

/// Rough single-cell Li-ion discharge curve, interpolated linearly between points.
fn estimate_percent(mv: u16) -> u8 {
    const CURVE: [(u16, u8); 9] = [
        (3400, 0),
        (3500, 3),
        (3600, 10),
        (3700, 25),
        (3800, 45),
        (3900, 63),
        (4000, 77),
        (4100, 90),
        (4200, 100),
    ];
    let i = CURVE.partition_point(|&(v, _)| v <= mv);
    match i {
        0 => 0,
        9 => 100,
        _ => {
            let ((v0, p0), (v1, p1)) = (CURVE[i - 1], CURVE[i]);
            (p0 as u32 + (mv - v0) as u32 * (p1 - p0) as u32 / (v1 - v0) as u32) as u8
        }
    }
}

/// Auto power-off in minutes; 0 means never. Same byte for `get` replies and `set` parameters.
pub fn set_auto_off(minutes: u8) -> [u8; 1] {
    [minutes]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pads a reply's parameter bytes to the 16 the HID++ core returns.
    fn reply(bytes: &[u8]) -> [u8; 16] {
        let mut p = [0u8; 16];
        p[..bytes.len()].copy_from_slice(bytes);
        p
    }

    #[test]
    fn breathing_matches_reference_packet() {
        // The params of `11 ff 04 3c 01 02 00 b6 ff 0f a0 00 64 00 ...` (zone 1, breathing, 4 s, 100%).
        let e = Effect::Breathing {
            rgb: [0x00, 0xB6, 0xFF],
            period_ms: 4000,
            intensity: 100,
        };
        assert_eq!(
            set_zone_effect(ZONE_PRIMARY, &e, false),
            [
                0x01, 0x02, 0x00, 0xB6, 0xFF, 0x0F, 0xA0, 0x00, 0x64, 0x00, 0x00, 0x00, 0x00
            ]
        );
    }

    #[test]
    fn effect_encoders() {
        assert_eq!(set_zone_effect(ZONE_LOGO, &Effect::Off, false), [0; 13]);
        assert_eq!(
            set_zone_effect(
                ZONE_LOGO,
                &Effect::Static {
                    rgb: [0xFF, 0x10, 0x20]
                },
                true
            ),
            [0x00, 0x01, 0xFF, 0x10, 0x20, 0, 0, 0, 0, 0, 0, 0, 0x01]
        );
        assert_eq!(
            set_zone_effect(
                ZONE_PRIMARY,
                &Effect::Cycle {
                    period_ms: 10_000,
                    intensity: 150
                },
                false
            ),
            [0x01, 0x03, 0, 0, 0, 0, 0, 0x27, 0x10, 0x64, 0, 0, 0]
        );
    }

    #[test]
    fn effect_values_are_clamped() {
        // Period outside 1000–20000 ms, and intensity 0 (which the firmware reads as 100%).
        let slow = Effect::Cycle {
            period_ms: 60_000,
            intensity: 0,
        };
        assert_eq!(
            set_zone_effect(ZONE_LOGO, &slow, false)[7..10],
            [0x4E, 0x20, 0x01]
        );
        let fast = Effect::Breathing {
            rgb: [1, 2, 3],
            period_ms: 10,
            intensity: 0,
        };
        assert_eq!(
            set_zone_effect(ZONE_LOGO, &fast, false)[5..9],
            [0x03, 0xE8, 0x00, 0x01]
        );
    }

    #[test]
    fn effect_indices_match_device_table() {
        // getZoneEffectInfo replies read from the headset (fw U2 00.06), zone 0.
        let live = [
            reply(&[0x00, 0x00, 0x00, 0x00]),
            reply(&[0x00, 0x01, 0x00, 0x01]),
            reply(&[0x00, 0x02, 0x00, 0x0A, 0xC1, 0x15, 0x00, 0x04]),
            reply(&[0x00, 0x03, 0x00, 0x03, 0xC0, 0x05, 0x00, 0x06]),
        ];
        for (i, r) in live.iter().enumerate() {
            let (zone, index, id) = parse_effect_info(r);
            assert_eq!((zone, index as usize), (0, i));
            assert_eq!(Effect::id_of_index(index), Some(id));
        }
        assert_eq!(Effect::id_of_index(4), None);
    }

    #[test]
    fn led_info_and_zones() {
        assert_eq!(
            parse_led_info(&reply(&[0x02, 0x00, 0x01, 0x00, 0x03])),
            (2, 0x0003)
        );
        assert_eq!(
            parse_zone_info(&reply(&[0x00, 0x00, 0x02, 0x04])),
            (0, 2, 4)
        );
        assert_eq!(
            parse_zone_info(&reply(&[0x01, 0x00, 0x01, 0x04])),
            (1, 1, 4)
        );
        assert_eq!(parse_zone_effect(0, &reply(&[0x00, 0x03])), Some(3));
        assert_eq!(parse_zone_effect(1, &reply(&[0x00, 0x03])), None);
    }

    #[test]
    fn equalizer() {
        assert_eq!(
            parse_eq_info(&reply(&[0x0A, 0x0C, 0x01, 0x00, 0x00])),
            (10, -12, 12)
        );
        let f0 = reply(&[
            0x00, 0x00, 0x20, 0x00, 0x40, 0x00, 0x7D, 0x00, 0xFA, 0x01, 0xF4, 0x03, 0xE8, 0x07,
            0xD0,
        ]);
        assert_eq!(
            parse_eq_frequencies(&f0, 10),
            [32, 64, 125, 250, 500, 1000, 2000]
        );
        let f7 = reply(&[0x07, 0x0F, 0xA0, 0x1F, 0x40, 0x3E, 0x80]);
        assert_eq!(parse_eq_frequencies(&f7, 10), [4000, 8000, 16000]);
        assert_eq!(parse_eq(&reply(&[])), [0; 10]);
        assert_eq!(
            parse_eq(&reply(&[0xF4, 0x0C, 0x03])),
            [-12, 12, 3, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            set_eq(EqStore::Ram, &[-12, 12, 3, 0, 0, 0, 0, 0, -20, 20], 12),
            [0x00, 0xF4, 0x0C, 0x03, 0, 0, 0, 0, 0, 0xF4, 0x0C]
        );
        // Solaar's write: EEPROM only.
        assert_eq!(set_eq(EqStore::Eeprom, &[0; 10], 12)[0], 0x02);
    }

    #[test]
    fn sidetone_and_auto_off() {
        assert_eq!(set_sidetone(42), [42]);
        assert_eq!(set_sidetone(200), [100]);
        assert_eq!(set_auto_off(30), [0x1E]);
    }

    #[test]
    fn battery() {
        // Read from the headset: 3769 mV, discharging.
        let b = parse_battery(&reply(&[0x0E, 0xB9, 0x01]));
        assert_eq!(
            b,
            Battery {
                millivolts: 3769,
                charging: false,
                percent: 38
            }
        );
        assert!(parse_battery(&reply(&[0x10, 0x04, 0x03])).charging);
        assert_eq!(estimate_percent(3000), 0);
        assert_eq!(estimate_percent(3400), 0);
        assert_eq!(estimate_percent(4200), 100);
        assert_eq!(estimate_percent(4300), 100);
    }
}
