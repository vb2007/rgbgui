//! Logitech G733 LIGHTSPEED headset (046d:0afe), HID++ 2.0 at device index 0xFF.
//!
//! The encoders and decoders build and parse the parameter bytes of one HID++ request or reply
//! (the HID++ core adds the report header); the driver below turns them into controls.
//! Layouts and evidence are in issue #10's research dossier.

use crate::hidpp::{self, Hidpp};
use crate::model::{Control, Device, DeviceKind, Kind, Rgb, Value};
use crate::transport::hidraw;
use std::io::{self, Read, Write};

/// The HID++ features this driver uses.
pub mod feature {
    pub const COLOR_LED_EFFECTS: u16 = 0x8070;
    pub const EQUALIZER: u16 = 0x8310;
    pub const SIDETONE: u16 = 0x8300;
    pub const ADC_MEASUREMENT: u16 = 0x1F20;
    pub const DEVICE_FW_VERSION: u16 = 0x0003;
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
    pub const FW_GET_INFO: u8 = 1;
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

/// `getZoneEffect`: the active effect's index for `zone`, or None if the reply is for another
/// zone or an unknown effect. Solaar reads byte 1 as the index, libratbag as the ID; on this
/// effect table they differ only for Breathing (index 2, ID 0x0A), so both are accepted.
pub fn parse_zone_effect(zone: u8, p: &[u8]) -> Option<u8> {
    match (p[0] == zone).then_some(p[1])? {
        i @ 0..=3 => Some(i),
        0x0A => Some(2),
        _ => None,
    }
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
    /// Flags bit 0: the headset is on and linked. Clear means off or out of range.
    pub on: bool,
    pub millivolts: u16,
    pub charging: bool,
    /// Host-side estimate: the device reports only voltage.
    pub percent: u8,
}

/// ADC `get`: voltage in mV (big-endian), then flags. Bit 0 means on, bit 1 charging.
pub fn parse_battery(p: &[u8]) -> Battery {
    let millivolts = u16::from_be_bytes([p[0], p[1]]);
    Battery {
        on: p[2] & 0x01 != 0,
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

// ---------------------------------------------------------------------------------------------
// Driver
// ---------------------------------------------------------------------------------------------

const VID: u16 = 0x046D;
const PID: u16 = 0x0AFE;
/// HID++ 2.0 "not allowed": the headset is off or out of range while the dongle still answers.
/// Some 0afe units also return it for 8070 getInfo while on, so liveness comes from 1F20 first.
const ERR_NOT_ALLOWED: u8 = 0x05;

/// Lighting values used for a field the headset can't report and the app hasn't written yet.
const DEFAULT_RGB: Rgb = [0xFF, 0xFF, 0xFF];
const DEFAULT_PERIOD_MS: u16 = 5000;
const DEFAULT_INTENSITY: u8 = 100;
const EFFECTS: [&str; 4] = ["Off", "Static", "Breathing", "Colour cycle"];
const ZONES: [(u8, &str, &str); 2] = [
    (ZONE_LOGO, "logo", "Logo"),
    (ZONE_PRIMARY, "primary", "Primary"),
];
/// Auto power-off choices in minutes; 0 is never. A value the headset reports outside this
/// list is added to it.
const AUTO_OFF_MINUTES: [u8; 6] = [0, 5, 10, 15, 30, 60];

/// Finds the G733's HID++ node (vendor page 0xFF43) without opening it.
pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    Ok(hidraw::find(VID, PID)
        .into_iter()
        .filter(|n| {
            n.report_descriptor()
                .is_ok_and(|d| d.windows(3).any(|w| w == [0x06, 0x43, 0xFF]))
        })
        .map(|node| {
            let open = move || {
                let file = hidpp::open_hidraw(&node.dev)?;
                hidraw::verify(&file, &node)?;
                Ok(file)
            };
            Box::new(G733::new(open)) as Box<dyn Device>
        })
        .collect())
}

/// What the app last wrote to one lighting zone: the headset reports only the effect.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Light {
    rgb: Option<Rgb>,
    period_ms: Option<u16>,
    intensity: Option<u8>,
}

impl Light {
    fn effect(&self, index: u8) -> Effect {
        let rgb = self.rgb.unwrap_or(DEFAULT_RGB);
        let period_ms = self.period_ms.unwrap_or(DEFAULT_PERIOD_MS);
        let intensity = self.intensity.unwrap_or(DEFAULT_INTENSITY);
        match index {
            1 => Effect::Static { rgb },
            2 => Effect::Breathing {
                rgb,
                period_ms,
                intensity,
            },
            3 => Effect::Cycle {
                period_ms,
                intensity,
            },
            _ => Effect::Off,
        }
    }

    /// Records the values `effect` sends, so the controls show what the headset now does.
    fn remember(&mut self, effect: &Effect) {
        match *effect {
            Effect::Off => {}
            Effect::Static { rgb } => self.rgb = Some(rgb),
            Effect::Breathing {
                rgb,
                period_ms,
                intensity,
            } => {
                self.rgb = Some(rgb);
                self.period_ms = Some(period_ms.clamp(1000, 20_000));
                self.intensity = Some(intensity.clamp(1, 100));
            }
            Effect::Cycle {
                period_ms,
                intensity,
            } => {
                self.period_ms = Some(period_ms.clamp(1000, 20_000));
                self.intensity = Some(intensity.clamp(1, 100));
            }
        }
    }
}

/// An open connection plus what is read once, the first time the headset is on.
struct Session<T: Read + Write> {
    hidpp: Hidpp<T>,
    info: Option<Info>,
}

#[derive(Clone)]
struct Info {
    firmware: String,
    /// Band frequencies in Hz.
    eq_bands: Vec<u16>,
    eq_range: i8,
    /// False when the effect table differs from the known one: lighting is then left alone.
    lighting: bool,
}

pub struct G733<T: Read + Write> {
    open: Box<dyn FnMut() -> io::Result<T> + Send>,
    session: Option<Session<T>>,
    lights: [Light; 2],
    /// Gains moved in the UI but not yet applied: every EQ write may reach flash (dossier §9).
    eq_pending: Option<[i8; 10]>,
    /// Gains last applied: the read-back may show the stored copy instead.
    eq_written: Option<[i8; 10]>,
}

impl<T: Read + Write> G733<T> {
    pub fn new(open: impl FnMut() -> io::Result<T> + Send + 'static) -> Self {
        Self {
            open: Box::new(open),
            session: None,
            lights: [Light::default(); 2],
            eq_pending: None,
            eq_written: None,
        }
    }

    /// Runs `f` on an open session. An I/O error or timeout drops the session, so the next
    /// call reopens the node (after an unplug the node can belong to another device).
    fn with<R>(&mut self, f: impl FnOnce(&mut Self) -> hidpp::Result<R>) -> io::Result<R> {
        if self.session.is_none() {
            let io = (self.open)()?;
            self.session = Some(Session {
                hidpp: Hidpp::new(io, hidpp::DEVICE_INDEX_WIRED),
                info: None,
            });
        }
        let result = f(self);
        if matches!(result, Err(hidpp::Error::Io(_) | hidpp::Error::Timeout)) {
            self.session = None;
        }
        result.map_err(to_io)
    }

    fn read_controls(&mut self) -> hidpp::Result<Vec<Control>> {
        let s = self.session.as_mut().expect("open session");
        let battery = match s.hidpp.call(feature::ADC_MEASUREMENT, func::ADC_GET, &[]) {
            Ok(p) => Some(parse_battery(&p)),
            Err(hidpp::Error::Hidpp20(ERR_NOT_ALLOWED)) => None,
            Err(e) => return Err(e),
        };
        let Some(battery) = battery.filter(|b| b.on) else {
            return Ok(vec![Control::new(
                "status",
                "Status",
                Kind::Readout("Headset off or out of range".into()),
            )]);
        };
        let info = s.info()?;
        let mut out = vec![Control::new(
            "battery",
            "Battery",
            Kind::Readout(format!(
                "{}% (estimate, {} mV){}",
                battery.percent,
                battery.millivolts,
                if battery.charging { ", charging" } else { "" }
            )),
        )];
        if info.lighting {
            for (i, &(zone, id, label)) in ZONES.iter().enumerate() {
                let p = s.hidpp.call(
                    feature::COLOR_LED_EFFECTS,
                    func::LED_GET_ZONE_EFFECT,
                    &[zone],
                )?;
                let effect = parse_zone_effect(zone, &p);
                out.extend(light_controls(id, label, effect, &self.lights[i]));
            }
        }
        let sidetone = s.hidpp.call(feature::SIDETONE, func::SIDETONE_GET, &[])?[0];
        out.push(
            slider(
                "sidetone",
                "Sidetone",
                sidetone as f32,
                0.0,
                100.0,
                1.0,
                "%",
            )
            .group("Audio"),
        );
        let read = parse_eq(&s.hidpp.call(feature::EQUALIZER, func::EQ_GET, &[0x00])?);
        let gains = self.eq_pending.or(self.eq_written).unwrap_or(read);
        let range = info.eq_range as f32;
        for (b, hz) in info.eq_bands.iter().enumerate() {
            let label = if *hz >= 1000 {
                format!("{} kHz", hz / 1000)
            } else {
                format!("{hz} Hz")
            };
            out.push(
                slider(
                    &format!("eq.{b}"),
                    &label,
                    gains[b] as f32,
                    -range,
                    range,
                    1.0,
                    "dB",
                )
                .group("Equalizer"),
            );
        }
        let mut apply =
            Control::new("eq.apply", "Apply equalizer", Kind::Action).group("Equalizer");
        apply.enabled = self.eq_pending.is_some();
        out.push(apply);
        let minutes = s
            .hidpp
            .call(feature::ADC_MEASUREMENT, func::AUTO_OFF_GET, &[])?[0];
        let choices = auto_off_choices(minutes);
        out.push(
            Control::new(
                "auto_off",
                "Auto power-off",
                Kind::Choice {
                    options: choices.iter().map(|&m| auto_off_label(m)).collect(),
                    index: choices.iter().position(|&m| m == minutes),
                },
            )
            .group("Power"),
        );
        out.push(Control::new(
            "firmware",
            "Firmware",
            Kind::Readout(info.firmware),
        ));
        Ok(out)
    }

    fn write(&mut self, control: &str, value: &Value) -> hidpp::Result<()> {
        let s = self.session.as_mut().expect("open session");
        let info = s.info()?;
        if let Some((zone, field)) = control
            .split_once('.')
            .and_then(|(z, f)| ZONES.iter().position(|&(_, id, _)| id == z).map(|i| (i, f)))
        {
            if !info.lighting {
                return Err(hidpp::Error::BadParams);
            }
            let light = &mut self.lights[zone];
            let index = match (field, value) {
                ("effect", Value::Index(i)) if *i < EFFECTS.len() => *i as u8,
                (_, _) => {
                    match (field, value) {
                        ("color", Value::Color(c)) => light.rgb = Some(*c),
                        ("period", Value::Number(v)) => {
                            light.period_ms = Some((v * 1000.0).round() as u16)
                        }
                        ("intensity", Value::Number(v)) => light.intensity = Some(v.round() as u8),
                        _ => return Err(hidpp::Error::BadParams),
                    }
                    let p = s.hidpp.call(
                        feature::COLOR_LED_EFFECTS,
                        func::LED_GET_ZONE_EFFECT,
                        &[ZONES[zone].0],
                    )?;
                    parse_zone_effect(ZONES[zone].0, &p).unwrap_or(0)
                }
            };
            let effect = light.effect(index);
            // shortcut: always RAM-intent (p12 = 0); persistence is unverified (dossier Q1), add a
            // "save to headset" action once the power-cycle test shows what p12 does.
            s.hidpp.call(
                feature::COLOR_LED_EFFECTS,
                func::LED_SET_ZONE_EFFECT,
                &set_zone_effect(ZONES[zone].0, &effect, false),
            )?;
            light.remember(&effect);
            return Ok(());
        }
        match (control, value) {
            ("sidetone", Value::Number(v)) => {
                s.hidpp.call(
                    feature::SIDETONE,
                    func::SIDETONE_SET,
                    &set_sidetone(v.round() as u8),
                )?;
            }
            ("eq.apply", Value::Trigger) => {
                if let Some(gains) = self.eq_pending.take() {
                    s.hidpp.call(
                        feature::EQUALIZER,
                        func::EQ_SET,
                        &set_eq(EqStore::Ram, &gains, info.eq_range),
                    )?;
                    self.eq_written = Some(gains);
                }
            }
            (c, Value::Number(v)) if c.starts_with("eq.") => {
                let band: usize = c[3..].parse().map_err(|_| hidpp::Error::BadParams)?;
                if band >= info.eq_bands.len() {
                    return Err(hidpp::Error::BadParams);
                }
                let mut gains = match self.eq_pending.or(self.eq_written) {
                    Some(g) => g,
                    None => parse_eq(&s.hidpp.call(feature::EQUALIZER, func::EQ_GET, &[0x00])?),
                };
                gains[band] = (v.round() as i8).clamp(-info.eq_range, info.eq_range);
                self.eq_pending = Some(gains);
            }
            ("auto_off", Value::Index(i)) => {
                let current = s
                    .hidpp
                    .call(feature::ADC_MEASUREMENT, func::AUTO_OFF_GET, &[])?[0];
                let minutes = *auto_off_choices(current)
                    .get(*i)
                    .ok_or(hidpp::Error::BadParams)?;
                s.hidpp.call(
                    feature::ADC_MEASUREMENT,
                    func::AUTO_OFF_SET,
                    &set_auto_off(minutes),
                )?;
            }
            _ => return Err(hidpp::Error::BadParams),
        }
        Ok(())
    }
}

impl<T: Read + Write> Session<T> {
    /// What doesn't change while the node stays open: firmware, EQ bands, effect table.
    /// Read on first use, since a headset that is off answers these with an error.
    fn info(&mut self) -> hidpp::Result<Info> {
        if let Some(info) = &self.info {
            return Ok(info.clone());
        }
        let hidpp = &mut self.hidpp;
        let fw = hidpp.call(feature::DEVICE_FW_VERSION, func::FW_GET_INFO, &[0])?;
        let firmware = format!(
            "{}{:02x}.{:02x}",
            String::from_utf8_lossy(&fw[1..4]),
            fw[4],
            fw[5]
        );
        let (count, _min, max) =
            parse_eq_info(&hidpp.call(feature::EQUALIZER, func::EQ_GET_INFO, &[])?);
        let count = count.min(10);
        let mut eq_bands = Vec::new();
        while eq_bands.len() < count as usize {
            let p = hidpp.call(
                feature::EQUALIZER,
                func::EQ_GET_FREQUENCIES,
                &[eq_bands.len() as u8],
            )?;
            let got = parse_eq_frequencies(&p, count);
            if got.is_empty() {
                return Err(hidpp::Error::BadParams);
            }
            eq_bands.extend(got);
        }
        let lighting = Self::known_effect_table(hidpp)?;
        let info = Info {
            firmware,
            eq_bands,
            eq_range: max,
            lighting,
        };
        self.info = Some(info.clone());
        Ok(info)
    }

    /// True when both zones carry exactly the effect table the encoders assume.
    /// getInfo fails with 0x05 on some 0afe units (libratbag #1823): then assume 2 zones.
    fn known_effect_table(hidpp: &mut Hidpp<T>) -> hidpp::Result<bool> {
        match hidpp.call(feature::COLOR_LED_EFFECTS, func::LED_GET_INFO, &[]) {
            Ok(p) if parse_led_info(&p).0 != 2 => return Ok(false),
            Ok(_) | Err(hidpp::Error::Hidpp20(ERR_NOT_ALLOWED)) => {}
            Err(hidpp::Error::FeatureMissing(_)) => return Ok(false),
            Err(e) => return Err(e),
        }
        for (zone, _, _) in ZONES {
            let (_, _, count) = parse_zone_info(&hidpp.call(
                feature::COLOR_LED_EFFECTS,
                func::LED_GET_ZONE_INFO,
                &[zone, 0xFF, 0],
            )?);
            if count != 4 {
                return Ok(false);
            }
            for e in 0..4 {
                let p = hidpp.call(
                    feature::COLOR_LED_EFFECTS,
                    func::LED_GET_EFFECT_INFO,
                    &[zone, e, 0],
                )?;
                if parse_effect_info(&p) != (zone, e, Effect::id_of_index(e).unwrap_or(u16::MAX)) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

impl<T: Read + Write + Send> Device for G733<T> {
    fn id(&self) -> String {
        "g733:046d:0afe".into()
    }
    fn name(&self) -> String {
        "Logitech G733".into()
    }
    fn kind(&self) -> DeviceKind {
        DeviceKind::Headset
    }
    fn controls(&mut self) -> io::Result<Vec<Control>> {
        self.with(Self::read_controls)
    }
    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        self.with(|d| d.write(control, value))
    }
}

/// Effect choice plus the parameters the effect uses, for one zone.
fn light_controls(id: &str, label: &str, effect: Option<u8>, light: &Light) -> Vec<Control> {
    let group = format!("Lighting: {label}");
    let mut out = vec![
        Control::new(
            &format!("{id}.effect"),
            "Effect",
            Kind::Choice {
                options: EFFECTS.iter().map(|s| s.to_string()).collect(),
                index: effect.map(usize::from),
            },
        )
        .group(&group),
    ];
    let unknown = |v: Option<f32>| v.unwrap_or(f32::NAN);
    if matches!(effect, Some(1 | 2)) {
        out.push(
            Control::new(&format!("{id}.color"), "Colour", Kind::Color(light.rgb)).group(&group),
        );
    }
    if matches!(effect, Some(2 | 3)) {
        let period = unknown(light.period_ms.map(|ms| ms as f32 / 1000.0));
        out.push(
            slider(
                &format!("{id}.period"),
                "Period",
                period,
                1.0,
                20.0,
                0.5,
                "s",
            )
            .group(&group),
        );
        let intensity = unknown(light.intensity.map(f32::from));
        out.push(
            slider(
                &format!("{id}.intensity"),
                "Brightness",
                intensity,
                1.0,
                100.0,
                1.0,
                "%",
            )
            .group(&group),
        );
    }
    out
}

fn slider(id: &str, label: &str, value: f32, min: f32, max: f32, step: f32, unit: &str) -> Control {
    let kind = Kind::Slider {
        value,
        min,
        max,
        step,
        unit: unit.into(),
    };
    Control::new(id, label, kind)
}

fn auto_off_choices(current: u8) -> Vec<u8> {
    let mut v = AUTO_OFF_MINUTES.to_vec();
    if !v.contains(&current) {
        v.push(current);
        v.sort_unstable();
    }
    v
}

fn auto_off_label(minutes: u8) -> String {
    if minutes == 0 {
        "Never".into()
    } else {
        format!("{minutes} min")
    }
}

fn to_io(e: hidpp::Error) -> io::Error {
    match e {
        hidpp::Error::Io(e) => e,
        hidpp::Error::Timeout => io::Error::new(io::ErrorKind::TimedOut, "G733 did not answer"),
        hidpp::Error::Hidpp20(ERR_NOT_ALLOWED) => {
            io::Error::other("the headset is off or out of range")
        }
        hidpp::Error::BadParams => {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid G733 control value")
        }
        e => io::Error::other(e.to_string()),
    }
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
        assert_eq!(parse_zone_effect(1, &reply(&[0x01, 0x0A])), Some(2));
        assert_eq!(parse_zone_effect(1, &reply(&[0x01, 0x04])), None);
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
                on: true,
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

#[cfg(test)]
mod driver_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    /// A simulated G733 answering HID++ requests from the replies read off the real headset.
    #[derive(Default)]
    struct Sim {
        off: bool,
        info_fails: bool,
        effects: [u8; 2],
        sidetone: u8,
        eq: [i8; 10],
        auto_off: u8,
        /// Every request received: (feature index, function, params).
        log: Vec<(u8, u8, Vec<u8>)>,
    }

    /// Feature indices as the real headset reports them.
    const TABLE: [u16; 9] = [
        0x0000, 0x0001, 0x0003, 0x0005, 0x8070, 0x8010, 0x8310, 0x8300, 0x1F20,
    ];

    impl Sim {
        fn answer(&mut self, idx: u8, func: u8, p: &[u8]) -> Result<Vec<u8>, u8> {
            self.log.push((idx, func, p.to_vec()));
            let feature = TABLE[idx as usize];
            Ok(match (feature, func) {
                (0x0000, 0) => {
                    let id = u16::from_be_bytes([p[0], p[1]]);
                    vec![TABLE.iter().position(|&f| f == id).unwrap_or(0) as u8]
                }
                (0x1F20, 0) if self.off => return Err(0x05),
                (0x1F20, 0) => vec![0x0E, 0xB9, 0x01],
                (0x1F20, 1) => vec![self.auto_off],
                (0x1F20, 2) => {
                    self.auto_off = p[0];
                    vec![]
                }
                _ if self.off => return Err(0x05),
                (0x0003, 1) => vec![
                    0x00, b'U', b'2', b' ', 0x00, 0x06, 0x00, 0x00, 0x01, 0x0A, 0xFE,
                ],
                (0x8070, 0) if self.info_fails => return Err(0x05),
                (0x8070, 0) => vec![0x02, 0x00, 0x01, 0x00, 0x03],
                (0x8070, 1) => vec![p[0], 0x00, 2 - p[0], 0x04],
                (0x8070, 2) => {
                    let id = Effect::id_of_index(p[1]).unwrap().to_be_bytes();
                    vec![p[0], p[1], id[0], id[1]]
                }
                (0x8070, 3) => {
                    self.effects[p[0] as usize] = p[1];
                    vec![]
                }
                (0x8070, 0xE) => vec![p[0], self.effects[p[0] as usize]],
                (0x8310, 0) => vec![0x0A, 0x0C, 0x01, 0x00, 0x00],
                (0x8310, 1) if p[0] == 0 => vec![
                    0x00, 0x00, 0x20, 0x00, 0x40, 0x00, 0x7D, 0x00, 0xFA, 0x01, 0xF4, 0x03, 0xE8,
                    0x07, 0xD0,
                ],
                (0x8310, 1) => vec![0x07, 0x0F, 0xA0, 0x1F, 0x40, 0x3E, 0x80],
                (0x8310, 2) => self.eq.map(|g| g as u8).to_vec(),
                (0x8310, 3) => {
                    self.eq = std::array::from_fn(|i| p[1 + i] as i8);
                    vec![]
                }
                (0x8300, 0) => vec![self.sidetone],
                (0x8300, 1) => {
                    self.sidetone = p[0];
                    vec![]
                }
                _ => return Err(0x07),
            })
        }

        /// Requests that set something: (feature index, function, params).
        fn writes(&self) -> Vec<(u8, u8, Vec<u8>)> {
            let set = |f: u8, func: u8| matches!((f, func), (4, 3) | (6, 3) | (7, 1) | (8, 2));
            self.log
                .iter()
                .filter(|(f, func, _)| set(*f, *func))
                .cloned()
                .collect()
        }
    }

    struct Link {
        sim: Arc<Mutex<Sim>>,
        queue: VecDeque<Vec<u8>>,
    }

    impl Write for Link {
        fn write(&mut self, r: &[u8]) -> io::Result<usize> {
            assert_eq!(
                (r[0], r[1], r.len()),
                (0x11, 0xFF, 20),
                "long reports to index 0xFF only"
            );
            let reply = match self.sim.lock().unwrap().answer(r[2], r[3] >> 4, &r[4..]) {
                Ok(mut p) => {
                    p.resize(16, 0);
                    [&r[..4], &p].concat()
                }
                Err(code) => [&[0x11, 0xFF, 0xFF, r[2], r[3], code][..], &[0; 14]].concat(),
            };
            // a volume-wheel report and a foreign reply first, which the core must skip
            self.queue.push_back(vec![0x02, 0x01]);
            self.queue.push_back(vec![
                0x11, 0xFF, r[2], 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            ]);
            self.queue.push_back(reply);
            Ok(r.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for Link {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let r = self.queue.pop_front().ok_or(io::ErrorKind::WouldBlock)?;
            buf[..r.len()].copy_from_slice(&r);
            Ok(r.len())
        }
    }

    fn g733(sim: Sim) -> (G733<Link>, Arc<Mutex<Sim>>) {
        let sim = Arc::new(Mutex::new(sim));
        let shared = sim.clone();
        let open = move || {
            Ok(Link {
                sim: shared.clone(),
                queue: VecDeque::new(),
            })
        };
        (G733::new(open), sim)
    }

    fn find<'a>(controls: &'a [Control], id: &str) -> &'a Kind {
        &controls
            .iter()
            .find(|c| c.id == id)
            .unwrap_or_else(|| panic!("no {id}"))
            .kind
    }

    fn baseline() -> Sim {
        Sim {
            effects: [3, 3],
            auto_off: 30,
            ..Sim::default()
        }
    }

    #[test]
    fn reads_the_headset_state() {
        let (mut d, _) = g733(baseline());
        let c = d.controls().unwrap();
        assert_eq!(
            find(&c, "battery"),
            &Kind::Readout("38% (estimate, 3769 mV)".into())
        );
        assert_eq!(find(&c, "firmware"), &Kind::Readout("U2 00.06".into()));
        let Kind::Choice { index, .. } = find(&c, "logo.effect") else {
            panic!()
        };
        assert_eq!(*index, Some(3));
        // colour cycle: the period and brightness can't be read back
        let Kind::Slider { value, .. } = find(&c, "primary.period") else {
            panic!()
        };
        assert!(value.is_nan());
        assert!(!c.iter().any(|c| c.id == "primary.color"));
        let labels: Vec<_> = c
            .iter()
            .filter(|c| c.id.starts_with("eq.") && c.id != "eq.apply")
            .map(|c| c.label.as_str())
            .collect();
        assert_eq!(
            labels,
            [
                "32 Hz", "64 Hz", "125 Hz", "250 Hz", "500 Hz", "1 kHz", "2 kHz", "4 kHz", "8 kHz",
                "16 kHz"
            ]
        );
        let Kind::Choice { options, index } = find(&c, "auto_off") else {
            panic!()
        };
        assert_eq!(options[index.unwrap()], "30 min");
    }

    #[test]
    fn headset_off_shows_a_status_not_an_error() {
        let (mut d, _) = g733(Sim {
            off: true,
            ..baseline()
        });
        let c = d.controls().unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(
            find(&c, "status"),
            &Kind::Readout("Headset off or out of range".into())
        );
    }

    #[test]
    fn lighting_survives_a_failing_get_info() {
        let (mut d, _) = g733(Sim {
            info_fails: true,
            ..baseline()
        });
        assert!(d.controls().unwrap().iter().any(|c| c.id == "logo.effect"));
    }

    #[test]
    fn lighting_writes_full_effects_and_remembers_them() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.set("primary.effect", &Value::Index(2)).unwrap();
        d.set("primary.color", &Value::Color([0x00, 0xB6, 0xFF]))
            .unwrap();
        d.set("primary.period", &Value::Number(4.0)).unwrap();
        let writes = sim.lock().unwrap().writes();
        assert_eq!(writes.len(), 3);
        // breathing, colour 00B6FF, 4000 ms, 100%: HeadsetControl's packet, with p12 = 0
        let mut last = vec![
            0x01, 0x02, 0x00, 0xB6, 0xFF, 0x0F, 0xA0, 0x00, 0x64, 0, 0, 0, 0,
        ];
        last.resize(16, 0);
        assert_eq!(writes[2], (4, 3, last));
        let c = d.controls().unwrap();
        assert_eq!(
            find(&c, "primary.color"),
            &Kind::Color(Some([0x00, 0xB6, 0xFF]))
        );
        let Kind::Slider { value, .. } = find(&c, "primary.period") else {
            panic!()
        };
        assert_eq!(*value, 4.0);
        // the other zone is untouched
        let Kind::Choice { index, .. } = find(&c, "logo.effect") else {
            panic!()
        };
        assert_eq!(*index, Some(3));
    }

    #[test]
    fn eq_moves_stay_pending_until_applied() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.set("eq.0", &Value::Number(6.0)).unwrap();
        d.set("eq.9", &Value::Number(-3.0)).unwrap();
        assert!(
            sim.lock().unwrap().writes().is_empty(),
            "no write per slider tick"
        );
        let c = d.controls().unwrap();
        assert!(c.iter().find(|c| c.id == "eq.apply").unwrap().enabled);
        d.set("eq.apply", &Value::Trigger).unwrap();
        let writes = sim.lock().unwrap().writes();
        let mut p = vec![0x00, 0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0xFD];
        p.resize(16, 0);
        assert_eq!(writes, [(6, 3, p)], "one RAM-store write");
        assert!(
            !d.controls()
                .unwrap()
                .iter()
                .find(|c| c.id == "eq.apply")
                .unwrap()
                .enabled
        );
    }

    #[test]
    fn sidetone_and_auto_off_write_one_request_each() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.set("sidetone", &Value::Number(42.0)).unwrap();
        // choices are Never, 5, 10, 15, 30, 60
        d.set("auto_off", &Value::Index(3)).unwrap();
        let s = sim.lock().unwrap();
        assert_eq!((s.sidetone, s.auto_off), (42, 15));
        assert_eq!(s.writes().len(), 2);
    }

    #[test]
    fn bad_values_are_refused_without_writing() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        assert!(d.set("logo.effect", &Value::Index(4)).is_err());
        assert!(d.set("eq.10", &Value::Number(1.0)).is_err());
        assert!(d.set("firmware", &Value::Trigger).is_err());
        assert!(sim.lock().unwrap().writes().is_empty());
    }

    #[test]
    fn only_allowed_functions_are_sent() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.set("logo.effect", &Value::Index(1)).unwrap();
        d.set("sidetone", &Value::Number(1.0)).unwrap();
        d.set("eq.1", &Value::Number(1.0)).unwrap();
        d.set("eq.apply", &Value::Trigger).unwrap();
        d.set("auto_off", &Value::Index(1)).unwrap();
        d.controls().unwrap();
        let allowed = |f: u16, func: u8| match f {
            0x0000 => func == 0,
            0x0003 => func == 1,
            0x8070 => matches!(func, 0 | 1 | 2 | 3 | 0xE),
            0x8310 => func <= 3,
            0x8300 => func <= 1,
            0x1F20 => func <= 2,
            _ => false,
        };
        for (idx, func, _) in &sim.lock().unwrap().log {
            assert!(
                allowed(TABLE[*idx as usize], *func),
                "sent {:04X} fn{func}",
                TABLE[*idx as usize]
            );
        }
    }
}

/// Hardware tests on the real headset: `cargo test --lib g733::live -- --ignored --nocapture --test-threads=1`.
/// Check first that no other tool talks to it (`pgrep -a openrgb`).
#[cfg(test)]
mod live {
    use super::*;

    fn raw() -> Hidpp<std::fs::File> {
        let node = hidraw::find(VID, PID)
            .into_iter()
            .find(|n| {
                n.report_descriptor()
                    .is_ok_and(|d| d.windows(3).any(|w| w == [0x06, 0x43, 0xFF]))
            })
            .expect("G733 connected");
        let file = hidpp::open_hidraw(&node.dev).unwrap();
        hidraw::verify(&file, &node).unwrap();
        Hidpp::new(file, hidpp::DEVICE_INDEX_WIRED)
    }

    /// Read-only: prints every control the driver reports.
    #[test]
    #[ignore]
    fn read_controls() {
        let mut devices = probe().unwrap();
        assert_eq!(devices.len(), 1);
        for c in devices[0].controls().unwrap() {
            println!("{:<18} {:?}", c.id, c.kind);
        }
    }

    /// Writes sidetone and the RAM-store EQ, reads them back, and restores what was there.
    #[test]
    #[ignore]
    fn sidetone_and_eq_round_trip() {
        let mut h = raw();
        let sidetone = h.call(feature::SIDETONE, func::SIDETONE_GET, &[]).unwrap()[0];
        let eq = parse_eq(&h.call(feature::EQUALIZER, func::EQ_GET, &[0]).unwrap());
        println!("before: sidetone {sidetone}, eq {eq:?}");

        h.call(feature::SIDETONE, func::SIDETONE_SET, &set_sidetone(20))
            .unwrap();
        let back = h.call(feature::SIDETONE, func::SIDETONE_GET, &[]).unwrap()[0];
        h.call(
            feature::SIDETONE,
            func::SIDETONE_SET,
            &set_sidetone(sidetone),
        )
        .unwrap();
        let restored = h.call(feature::SIDETONE, func::SIDETONE_GET, &[]).unwrap()[0];
        println!("sidetone: wrote 20, read {back}, restored {restored}");

        let mut test = eq;
        test[0] = if eq[0] == 3 { 4 } else { 3 };
        let store = EqStore::Ram;
        let w = h.call(feature::EQUALIZER, func::EQ_SET, &set_eq(store, &test, 12));
        let after = h
            .call(feature::EQUALIZER, func::EQ_GET, &[0])
            .map(|p| parse_eq(&p));
        // restore only if the test write was accepted
        let r = w
            .is_ok()
            .then(|| h.call(feature::EQUALIZER, func::EQ_SET, &set_eq(store, &eq, 12)));
        let restored_eq = parse_eq(&h.call(feature::EQUALIZER, func::EQ_GET, &[0]).unwrap());
        println!("eq {store:?}: write {w:?}, read {after:?}, restore {r:?}, now {restored_eq:?}");

        assert_eq!((back, restored), (20, sidetone));
        assert!(w.is_ok());
        assert_eq!(restored_eq, eq);
    }
}
