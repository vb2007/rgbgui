//! Logitech G733 LIGHTSPEED headset (046d:0afe), HID++ 2.0 at device index 0xFF.
//!
//! The encoders and decoders build and parse the parameter bytes of one HID++ request or reply
//! (the HID++ core adds the report header); the driver below turns them into controls.
//! Layouts and evidence are in issue #10's research dossier.

use crate::hidpp::{self, Hidpp};
use crate::model::{
    Control, Device, DeviceKind, Kind, Reconnect, Rgb, Scene, ScenePlan, Value, Watcher,
    is_refusal, refusal,
};
use crate::transport::hidraw;
use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::Duration;

/// How long the watcher waits after the headset's event before the worker reads it, so a
/// headset that has just powered on is ready for the restore's writes.
const SETTLE: Duration = if cfg!(test) {
    Duration::ZERO
} else {
    Duration::from_secs(1)
};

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
    pub const SIDETONE_GET: u8 = 0;
    pub const SIDETONE_SET: u8 = 1;
    pub const ADC_GET: u8 = 0;
    pub const AUTO_OFF_GET: u8 = 1;
    pub const AUTO_OFF_SET: u8 = 2;
    pub const FW_GET_INFO: u8 = 1;
}

pub const ZONE_LOGO: u8 = 0;
pub const ZONE_PRIMARY: u8 = 1;

/// A lighting effect. setZoneEffect addresses it by its effect ID (live check, #38), and
/// the app lists it by its zone-local index; the two differ only for Breathing (2 vs 0x0A).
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

/// `setZoneEffect` parameters: zone, effect ID, 10 effect bytes, then the persistence byte.
/// The headset accepted Breathing as 0x0A and read 0x0A back (live, #38), as libratbag writes it;
/// HeadsetControl's 0x02 is an index the firmware may not take.
/// `persist` sets p12 to 1 (RAM and flash, as libratbag does); false sends 0 (as OpenRGB does).
pub fn set_zone_effect(zone: u8, effect: &Effect, persist: bool) -> [u8; 13] {
    let mut p = [0u8; 13];
    p[0] = zone;
    p[1] = Effect::id_of_index(effect.index()).unwrap_or(0) as u8;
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

/// What `getZoneEffect` reports after the zone byte: an effect ID (live, #38: 0x0A after a
/// Breathing write, not its index 2) and its 10 parameters. The zone written last reads back
/// what `set_zone_effect` sent it. The other one reports that same effect ID, with the
/// parameters it last got for it, whatever it shows (live, #290).
pub type Echo = [u8; 11];
/// The echo after a power-on, before any write: the factory cycle, with no parameters (#38).
/// The app's own cycles always carry a period.
pub const FACTORY: Echo = [3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// The echo in a getZoneEffect reply or in `set_zone_effect`'s parameters.
fn echo(p: &[u8]) -> Echo {
    std::array::from_fn(|i| p[i + 1])
}

/// EQ `getInfo`: (band count, min dB, max dB). Min and max 0 mean ±range.
pub fn parse_eq_info(p: &[u8]) -> (u8, i8, i8) {
    let range = p[1].min(127) as i8;
    let min = if p[3] == 0 { -range } else { p[3] as i8 };
    let max = if p[4] == 0 { range } else { p[4] as i8 };
    (p[0], min, max)
}

/// EQ `getFrequencies(offset)`: the band frequencies in Hz this reply carries, at most 7.
/// Counts from the requested `offset`, not the echoed byte 0, so a bad echo can't add bands.
pub fn parse_eq_frequencies(p: &[u8], offset: u8, band_count: u8) -> Vec<u16> {
    let left = band_count.saturating_sub(offset).min(7) as usize;
    (0..left)
        .map(|i| u16::from_be_bytes([p[1 + 2 * i], p[2 + 2 * i]]))
        .collect()
}

/// EQ `get(0)` reply: the stored signed dB per band, starting at byte 0 (Solaar; confirmed by the #10 verifier).
pub fn parse_eq(p: &[u8]) -> [i8; 10] {
    std::array::from_fn(|i| p[i] as i8)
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
const ID: &str = "g733:046d:0afe";
/// HID++ 2.0 "not allowed": the headset is off or out of range while the dongle still answers.
/// Some 0afe units also return it for 8070 getInfo while on, so liveness comes from 1F20 first.
const ERR_NOT_ALLOWED: u8 = 0x05;

/// Lighting values used for a field the headset can't report and the app hasn't written yet.
const DEFAULT_RGB: Rgb = [0xFF, 0xFF, 0xFF];
const DEFAULT_PERIOD_MS: u16 = 5000;
const DEFAULT_INTENSITY: u8 = 100;
/// Why the headset's own equalizer is off (#37), and where the one that works is.
const EQ_REFUSED: &str =
    "the headset refuses changes to it. Use the page \"G733 sound (on this PC)\" instead";
const EFFECTS: [&str; 4] = ["Off", "Static", "Breathing", "Colour cycle"];
/// The colour cycle's index in `EFFECTS`, and the factory lighting (#38).
const CYCLE: u8 = 3;
/// (zone, control id, label). The firmware calls zone 0 "Logo" and zone 1 "Primary", but
/// on the headset they are the bottom and top LED of each ear cup's 2-LED strip (live, #38).
const ZONES: [(u8, &str, &str); 2] = [
    (ZONE_LOGO, "logo", "Bottom LEDs"),
    (ZONE_PRIMARY, "primary", "Top LEDs"),
];
/// Auto power-off choices in minutes; 0 is never. A value the headset reports outside this
/// list is added at its end: a choice arrives as a position, so these must keep theirs (#337).
const AUTO_OFF_MINUTES: [u8; 6] = [0, 5, 10, 15, 30, 60];

/// Finds the G733's HID++ node (vendor page 0xFF43) without opening it.
pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    let mut nodes = hidraw::find(VID, PID);
    nodes.retain(|n| {
        n.report_descriptor()
            .is_ok_and(|d| d.windows(3).any(|w| w == [0x06, 0x43, 0xFF]))
    });
    let headsets = headsets(nodes).into_iter();
    Ok(headsets.map(|h| Box::new(h) as Box<dyn Device>).collect())
}

fn headsets(nodes: Vec<hidraw::HidrawNode>) -> Vec<G733<std::fs::File>> {
    super::unit_ids(ID, nodes)
        .into_iter()
        .map(|(id, node)| {
            let watched = node.clone();
            let open = move || hidraw::open_with(&node, |p| hidpp::open_hidraw(p));
            // a handle of its own, read-only and blocking: hidraw gives every open handle its
            // own copy of each report, so the worker's replies stay where they are
            let watch = move || {
                let file = hidraw::open_with(&watched, |p| std::fs::File::open(p))?;
                Ok(Box::new(file) as Box<dyn Read + Send>)
            };
            let mut headset = G733::new(open).watching(watch);
            headset.gone = |file| hidraw::gone(file);
            headset.id = id;
            headset
        })
        .collect()
}

/// What the app last wrote to one lighting zone: the headset can't report which effect a zone
/// shows (#290).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Light {
    /// The effect index last written, or None when the zone's effect isn't known.
    effect: Option<u8>,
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
        self.effect = Some(effect.index());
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

/// An open connection plus what is read only until two readings in a row agree, as one can hold
/// another program's answer (see hidpp's `SW_ID_FIRST`, #1092).
struct Session<T: Read + Write> {
    hidpp: Hidpp<T>,
    info: Option<Info>,
    sure: bool,
}

#[derive(Clone, PartialEq)]
struct Info {
    firmware: String,
    /// Band frequencies in Hz.
    eq_bands: Vec<u16>,
    eq_range: i8,
    /// False when the effect table differs from the known one: lighting is then left alone.
    lighting: bool,
    /// The active effect can be read with fnE (ext caps bit 0, or unknown when getInfo fails).
    read_effect: bool,
}

pub struct G733<T: Read + Write> {
    id: String,
    open: Box<dyn FnMut() -> io::Result<T> + Send>,
    /// Whether a handle's device was unplugged; a simulated headset never is.
    gone: fn(&T) -> bool,
    session: Option<Session<T>>,
    lights: [Light; 2],
    /// The user's colour, period and brightness for each zone, kept when `lights` is forgotten
    /// or the effect doesn't use them: never shown, but sent with the next effect (#380).
    own: [Light; 2],
    /// The last read found the headset on.
    on: bool,
    /// For `take_reconnected`.
    reconnected: Option<Reconnect>,
    /// Opens the watcher's handle; taken when the worker asks for the watcher.
    watch: Option<WatchOpen>,
    /// Tells a watcher whose handle died that the headset was reached again. No buffer, so
    /// only a watcher waiting for it right then is told.
    reached: Option<SyncSender<()>>,
    /// The watcher saw a 1F20 event since the last full read.
    pushed: Arc<AtomicBool>,
    /// The 1F20 feature index, for the watcher; 0 until a read has used it.
    adc: Arc<AtomicU8>,
    /// The link was lost (a timeout or I/O error) since the last full read or lighting write:
    /// a watcher's event since then counts as a power-on, and lights whose echo can't be read
    /// are forgotten.
    lost: bool,
    /// The last known echo of the zone in `wrote`, read or written. The factory one after any
    /// other means the headset restarted; one that is neither means something else wrote to it.
    /// shortcut: relies on the echo lasting (checked for 5 minutes, #213); if it ever faded,
    /// each fade would restore the saved lights once more.
    echo: Option<Echo>,
    /// The zone written last, an index in `ZONES`: the one whose echo is checked.
    /// shortcut: another program giving the other zone the same effect isn't noticed; read both
    /// zones if that ever matters.
    wrote: usize,
}

type WatchOpen = Box<dyn FnMut() -> io::Result<Box<dyn Read + Send>> + Send>;

impl<T: Read + Write> G733<T> {
    pub fn new(open: impl FnMut() -> io::Result<T> + Send + 'static) -> Self {
        Self {
            id: ID.into(),
            open: Box::new(open),
            gone: |_| false,
            session: None,
            lights: [Light::default(); 2],
            own: [Light::default(); 2],
            on: false,
            reconnected: None,
            watch: None,
            reached: None,
            pushed: Arc::default(),
            adc: Arc::default(),
            lost: false,
            echo: None,
            wrote: 0,
        }
    }

    /// With a watcher that reads the headset's events through the handle `open` gives.
    pub fn watching(
        mut self,
        open: impl FnMut() -> io::Result<Box<dyn Read + Send>> + Send + 'static,
    ) -> Self {
        self.watch = Some(Box::new(open));
        self
    }

    /// Runs `f` on an open session. An I/O error or timeout drops the session, so the next
    /// call reopens the node (after an unplug the node can belong to another device).
    fn with<R>(&mut self, f: impl FnOnce(&mut Self) -> hidpp::Result<R>) -> io::Result<R> {
        if self.session.is_none() {
            let io = (self.open)()?;
            self.session = Some(Session {
                hidpp: Hidpp::new(io, hidpp::DEVICE_INDEX_WIRED),
                info: None,
                sure: false,
            });
        }
        let result = f(self);
        if matches!(result, Err(hidpp::Error::Io(_) | hidpp::Error::Timeout)) {
            self.session = None;
            self.lost = true;
            // A lost node, not a lone timeout: a flaky link mustn't count as a power cycle.
            // After either the next read's echo tells whether the lights still hold.
            if matches!(result, Err(hidpp::Error::Io(_))) {
                self.on = false;
            }
        }
        if let (Some(_), Some(reached)) = (&self.session, &self.reached) {
            let _ = reached.try_send(());
        }
        result.map_err(to_io)
    }

    fn forget_lights(&mut self) {
        self.lights = Default::default();
        self.echo = None;
    }

    /// Reads the echo and drops what the app knows of the lights when it no longer holds: the
    /// headset restarted (reported for a restore), or something else wrote to it (another
    /// program, or a write of ours that timed out here but landed).
    fn check_lights(&mut self, info: &Info) -> hidpp::Result<()> {
        let s = self.session.as_mut().expect("open session");
        let Some(now) = read_echo(&mut s.hidpp, info, ZONES[self.wrote].0)? else {
            // nothing to check against: after a lost link the lights are unknown
            if self.lost {
                self.forget_lights();
            }
            return Ok(());
        };
        if self.echo != Some(now) {
            // after a lost node the full read reports it, as a power-on
            if now == FACTORY && self.echo.is_some() && self.on {
                // logged, so an echo that fades instead would be noticed
                eprintln!("G733: reads back its factory lighting, so it restarted");
                self.reconnected.get_or_insert(Reconnect::Diverged);
            }
            self.lights = Default::default();
            self.echo = Some(now);
        }
        Ok(())
    }

    /// The effect index a zone shows, or None when it isn't known: what the app wrote to it,
    /// or the factory cycle while nothing has been written since the headset's power-on.
    fn effect(&self, zone: usize) -> Option<u8> {
        let factory = (self.echo == Some(FACTORY)).then_some(CYCLE);
        self.lights[zone].effect.or(factory)
    }

    fn read_controls(&mut self) -> hidpp::Result<Vec<Control>> {
        let s = self.session.as_mut().expect("open session");
        let battery = match s.hidpp.call(feature::ADC_MEASUREMENT, func::ADC_GET, &[]) {
            Ok(p) => Some(parse_battery(&p)),
            Err(hidpp::Error::Hidpp20(ERR_NOT_ALLOWED)) => None,
            Err(e) => return Err(e),
        };
        // the index the call above looked up (cached now), so the watcher knows the events
        if let Ok(Some(index)) = s.hidpp.feature_index(feature::ADC_MEASUREMENT) {
            self.adc.store(index, Ordering::Release);
        }
        let Some(battery) = battery.filter(|b| b.on) else {
            // a power cycle may have reset the lighting: don't show stale parameters later
            self.forget_lights();
            self.on = false;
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
                "{} % (estimate, {} mV){}",
                battery.percent,
                battery.millivolts,
                if battery.charging { ", charging" } else { "" }
            )),
        )];
        if info.lighting {
            self.check_lights(&info)?;
            // why it shows "—", once
            let unknown = (0..ZONES.len()).find(|&i| self.effect(i).is_none());
            for (i, &(_, id, label)) in ZONES.iter().enumerate() {
                let effect = self.effect(i);
                let mut zone = light_controls(id, label, effect, &self.lights[i]);
                if unknown == Some(i) {
                    let why =
                        "The headset can't report which effect it shows. Pick one to change it.";
                    zone[0] = zone[0].clone().help(why);
                }
                out.extend(zone);
            }
        }
        let s = self.session.as_mut().expect("open session");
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
            .group("Audio")
            .help("How loud you hear your own voice in the headset while you talk."),
        );
        // shortcut: read-only; fw U2 00.06 rejects every known setEQ layout (dossier §9),
        // enable writes once a G HUB capture shows the v1 format.
        let gains = parse_eq(&s.hidpp.call(feature::EQUALIZER, func::EQ_GET, &[0x00])?);
        let range = info.eq_range as f32;
        for (b, hz) in info.eq_bands.iter().enumerate() {
            let label = if *hz >= 1000 {
                format!("{} kHz", hz / 1000)
            } else {
                format!("{hz} Hz")
            };
            let band = slider(
                &format!("eq.{b}"),
                &label,
                gains[b] as f32,
                -range,
                range,
                1.0,
                "dB",
            )
            .group("Equalizer")
            .unavailable(Some(EQ_REFUSED));
            out.push(band);
        }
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
        // A power-on event looks the same as a battery update (#39). With the lights known,
        // the echo above tells a restart apart; with an event since a lost link it counts as a
        // power-on. Only a full read takes the event, so a read that
        // times out leaves it for the next one.
        if self.pushed.swap(false, Ordering::AcqRel) && self.lost {
            self.on = false;
        }
        self.lost = false;
        // only after a full read, so a restore never works from a stale list
        if !self.on {
            self.on = true;
            self.reconnected = Some(Reconnect::PoweredOn);
        }
        Ok(out)
    }

    /// Sends `zone` the effect `index` with the values in `light`, and keeps them once the
    /// headset accepted them.
    fn write_light(
        &mut self,
        zone: usize,
        mut light: Light,
        index: u8,
        info: &Info,
    ) -> hidpp::Result<()> {
        let effect = light.effect(index);
        // p12 = 0: the headset forgets the light when it's switched off (seen on 2026-12-21, #10),
        // so the app restores it (#47). Another p12 was never sent.
        let params = set_zone_effect(ZONES[zone].0, &effect, false);
        let s = self.session.as_mut().expect("open session");
        let written = s.hidpp.call(
            feature::COLOR_LED_EFFECTS,
            func::LED_SET_ZONE_EFFECT,
            &params,
        );
        if matches!(written, Err(hidpp::Error::Timeout | hidpp::Error::Io(_))) {
            // it may have landed, and the echo can't tell when the other zone was just
            // written the same effect
            self.lights[zone] = Light::default();
        }
        written?;
        light.remember(&effect);
        (self.lights[zone], self.own[zone]) = (light, light);
        self.echo = info.read_effect.then(|| echo(&params));
        self.wrote = zone;
        // known again, for a headset whose echo can't be read
        self.lost = false;
        Ok(())
    }

    fn write(&mut self, control: &str, value: &Value) -> hidpp::Result<()> {
        let s = self.session.as_mut().expect("open session");
        // the page's next reading looks again, so a change doesn't wait for it
        let info = match &s.info {
            Some(info) => info.clone(),
            None => s.info()?,
        };
        if let Some((zone, field)) = control
            .split_once('.')
            .and_then(|(z, f)| ZONES.iter().position(|&(_, id, _)| id == z).map(|i| (i, f)))
        {
            if !info.lighting {
                return Err(hidpp::Error::BadParams);
            }
            // first, since this write would hide a restart from the next read (#290)
            self.check_lights(&info)?;
            // Changes go into a copy, kept only once the headset accepted them.
            let mut next = Light {
                effect: self.lights[zone].effect,
                ..self.own[zone]
            };
            let index = match (field, value) {
                ("effect", Value::Index(i)) if *i < EFFECTS.len() => *i as u8,
                (_, _) => {
                    match (field, value) {
                        ("color", Value::Color(c)) => next.rgb = Some(*c),
                        ("period", Value::Number(v)) => {
                            next.period_ms = Some((v * 1000.0).round() as u16)
                        }
                        ("intensity", Value::Number(v)) => next.intensity = Some(v.round() as u8),
                        _ => return Err(hidpp::Error::BadParams),
                    }
                    // a parameter needs the active effect; refuse rather than guess one
                    let effect = self.effect(zone).ok_or(hidpp::Error::BadParams)?;
                    // and one the effect uses (as shown): a colour under the cycle would only
                    // re-send the cycle with default speed, e.g. a colour restored alone
                    let uses = match field {
                        "color" => matches!(effect, 1 | 2),
                        _ => matches!(effect, 2 | 3),
                    };
                    if !uses {
                        // not sent, but kept for when an effect that uses it is chosen (#380)
                        self.own[zone] = next;
                        // done, if the app chose the effect: a restore has nothing to report (#569)
                        return match self.lights[zone].effect {
                            Some(_) => Ok(()),
                            None => Err(hidpp::Error::BadParams),
                        };
                    }
                    effect
                }
            };
            if self.echo == Some(FACTORY) {
                // The factory cycle runs on both zones, and the first write to one of them ends
                // it and leaves the other one dark (live, #290): that one gets a cycle of its
                // own. It goes first, so that a try after a lost reply still lights both.
                let other = 1 - zone;
                match self.write_light(other, self.own[other], CYCLE, &info) {
                    // refused: no reason to keep back the change asked for
                    Ok(()) | Err(hidpp::Error::Hidpp20(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            return self.write_light(zone, next, index, &info);
        }
        match (control, value) {
            ("sidetone", Value::Number(v)) => {
                s.hidpp.call(
                    feature::SIDETONE,
                    func::SIDETONE_SET,
                    &set_sidetone(v.round() as u8),
                )?;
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
    /// Read on first use, since a headset that is off answers these with an error. A first
    /// reading without the known lights, or one unlike the last, is repeated before anything
    /// uses it (#1144).
    fn info(&mut self) -> hidpp::Result<Info> {
        let mut last = self.info.clone();
        if let Some(info) = last.as_ref().filter(|_| self.sure) {
            return Ok(info.clone());
        }
        for _ in 0..4 {
            let info = self.read_info()?;
            self.sure = last.as_ref() == Some(&info);
            if self.sure || last.is_none() && info.lighting {
                self.info = Some(info.clone());
                return Ok(info);
            }
            last = Some(info);
        }
        Err(hidpp::Error::Timeout)
    }

    fn read_info(&mut self) -> hidpp::Result<Info> {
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
            let got = parse_eq_frequencies(&p, eq_bands.len() as u8, count);
            if got.is_empty() {
                return Err(hidpp::Error::BadParams);
            }
            eq_bands.extend(got);
        }
        let table = Self::known_effect_table(hidpp)?;
        Ok(Info {
            firmware,
            eq_bands,
            eq_range: max,
            lighting: table.is_some(),
            read_effect: table.unwrap_or(false),
        })
    }

    /// `Some(read_effect)` when both zones carry exactly the effect table the encoders assume,
    /// `None` otherwise. getInfo fails with 0x05 on some 0afe units (libratbag #1823): then
    /// assume 2 zones and try fnE anyway, as libratbag does.
    fn known_effect_table(hidpp: &mut Hidpp<T>) -> hidpp::Result<Option<bool>> {
        let read_effect = match hidpp.call(feature::COLOR_LED_EFFECTS, func::LED_GET_INFO, &[]) {
            Ok(p) if parse_led_info(&p).0 != 2 => return Ok(None),
            Ok(p) => parse_led_info(&p).1 & 0x01 != 0,
            Err(hidpp::Error::Hidpp20(ERR_NOT_ALLOWED)) => true,
            Err(hidpp::Error::FeatureMissing(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        for (zone, _, _) in ZONES {
            let (_, _, count) = parse_zone_info(&hidpp.call(
                feature::COLOR_LED_EFFECTS,
                func::LED_GET_ZONE_INFO,
                &[zone, 0xFF, 0],
            )?);
            if count != 4 {
                return Ok(None);
            }
            for e in 0..4 {
                let p = hidpp.call(
                    feature::COLOR_LED_EFFECTS,
                    func::LED_GET_EFFECT_INFO,
                    &[zone, e, 0],
                )?;
                if parse_effect_info(&p) != (zone, e, Effect::id_of_index(e).unwrap_or(u16::MAX)) {
                    return Ok(None);
                }
            }
        }
        Ok(Some(read_effect))
    }
}

impl<T: Read + Write + Send> Device for G733<T> {
    fn id(&self) -> String {
        self.id.clone()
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
    fn gone(&self) -> bool {
        let session = self.session.as_ref();
        session.is_some_and(|s| (self.gone)(s.hidpp.io()))
    }
    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        self.with(|d| d.write(control, value)).map_err(|e| {
            let zone = control
                .split_once('.')
                .and_then(|(z, _)| ZONES.iter().position(|&(_, id, _)| id == z));
            match zone {
                Some(z) if is_refusal(&e) && e.kind() == io::ErrorKind::InvalidInput => {
                    let why = match self.effect(z) {
                        None => format!(
                            "pick the {} effect first: the headset can't report it",
                            ZONES[z].2
                        ),
                        // a change for the effect the page showed before a restart
                        Some(_) => {
                            "the headset's effect has changed: check the page and try again".into()
                        }
                    };
                    refusal(io::ErrorKind::InvalidInput, why)
                }
                _ => e,
            }
        })
    }
    fn scene(&self, scene: &Scene) -> ScenePlan {
        scene_plan(scene)
    }
    /// The lighting is RAM-only: a power cycle restores the factory cycle (#38). Sidetone and
    /// auto-off aren't listed, as the headset keeps them itself (seen on 2026-12-23, #47).
    /// Each zone's effect goes before its parameters, which need it; bottom before top, as in
    /// a scene.
    fn volatile_controls(&self) -> &'static [&'static str] {
        &[
            "logo.effect",
            "logo.color",
            "logo.period",
            "logo.intensity",
            "primary.effect",
            "primary.color",
            "primary.period",
            "primary.intensity",
        ]
    }
    fn take_reconnected(&mut self) -> Option<Reconnect> {
        self.reconnected.take()
    }
    /// Returns, after `SETTLE`, for each 1F20 event (battery, and power-on: the headset sends
    /// nothing when it goes off). Any other report is skipped, and every report until a read
    /// has found the 1F20 index (the app may start while the headset is off).
    fn watcher(&mut self) -> Option<Watcher> {
        let mut open = self.watch.take()?;
        // without a watcher the timed refresh still reads the headset
        let mut port = open()
            .map_err(|e| eprintln!("G733: not watching for events: {e}"))
            .ok()?;
        let (pushed, adc) = (self.pushed.clone(), self.adc.clone());
        // After a read error (the receiver unplugged, maybe a USB reset on resume) it waits,
        // without polling, until the worker has reached the headset again, and then opens its
        // handle anew (#370). It ends with the worker, which drops this device.
        let (reached, back) = sync_channel(0);
        self.reached = Some(reached);
        Some(Box::new(move || {
            let mut report = [0u8; 64];
            loop {
                let len = match port.read(&mut report) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Ok(0) | Err(_) => {
                        back.recv().map_err(|_| io::ErrorKind::BrokenPipe)?;
                        match open() {
                            Ok(p) => port = p,
                            Err(e) => eprintln!("G733: not watching for events: {e}"),
                        }
                        continue;
                    }
                    Ok(len) => len,
                };
                let event = hidpp::decode_notification(&report[..len], hidpp::DEVICE_INDEX_WIRED);
                let index = adc.load(Ordering::Acquire);
                if index != 0 && event.is_some_and(|n| n.feature_index == index && n.event == 0) {
                    pushed.store(true, Ordering::Release);
                    std::thread::sleep(SETTLE);
                    return Ok(());
                }
            }
        }))
    }
}

/// A scene on both zones, bottom then top: a write to one zone can take the other off its
/// effect (#38), so a scene never writes only one. Each zone's effect goes first, then its
/// colour: a colour needs a known effect, which after a reconnect only the effect write gives
/// (the zone flashes briefly in between). The moving effects also get the default period and full
/// brightness: a scene is meant to be seen, and both zones to keep time. RAM-intent, like every
/// write here.
fn scene_plan(scene: &Scene) -> ScenePlan {
    let mut changes = Vec::new();
    let mut zone = |id: &str, effect: usize, color: Option<Rgb>| {
        changes.push((format!("{id}.effect"), Value::Index(effect)));
        if let Some(c) = color {
            changes.push((format!("{id}.color"), Value::Color(c)));
        }
        if matches!(effect, 2 | 3) {
            let period = f32::from(DEFAULT_PERIOD_MS) / 1000.0;
            changes.push((format!("{id}.period"), Value::Number(period)));
            let full = Value::Number(DEFAULT_INTENSITY.into());
            changes.push((format!("{id}.intensity"), full));
        }
    };
    let [(_, bottom, _), (_, top, _)] = ZONES;
    match *scene {
        Scene::Off => {
            zone(bottom, 0, None);
            zone(top, 0, None);
            ScenePlan::exact(changes)
        }
        Scene::Static(c) => {
            zone(bottom, 1, Some(c));
            zone(top, 1, Some(c));
            ScenePlan::exact(changes)
        }
        Scene::Rainbow => {
            zone(bottom, 3, None);
            zone(top, 3, None);
            ScenePlan::close(changes, "all LEDs cycle through the colours together")
        }
        Scene::TwoColour(a, b) => {
            zone(bottom, 2, Some(a));
            zone(top, 2, Some(b));
            ScenePlan::close(
                changes,
                "the bottom LEDs breathe in the first colour, the top LEDs in the second",
            )
        }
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

/// The echo of `zone`, or None when the headset can't or won't report one. A HID++ error here
/// means unknown, not failure; I/O errors and timeouts still propagate.
fn read_echo<T: Read + Write>(
    hidpp: &mut Hidpp<T>,
    info: &Info,
    zone: u8,
) -> hidpp::Result<Option<Echo>> {
    if !info.read_effect {
        return Ok(None);
    }
    match hidpp.call(
        feature::COLOR_LED_EFFECTS,
        func::LED_GET_ZONE_EFFECT,
        &[zone],
    ) {
        Ok(p) => Ok(Some(echo(&p))),
        Err(hidpp::Error::Hidpp20(_)) => Ok(None),
        Err(e) => Err(e),
    }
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
    }
    v
}

fn auto_off_label(minutes: u8) -> String {
    if minutes == 0 {
        "Never (drains the battery)".into()
    } else {
        format!("{minutes} min")
    }
}

fn to_io(e: hidpp::Error) -> io::Error {
    match e {
        hidpp::Error::Io(e) => e,
        hidpp::Error::Timeout => io::Error::new(io::ErrorKind::TimedOut, "G733 did not answer"),
        hidpp::Error::Hidpp20(ERR_NOT_ALLOWED) => {
            // nothing was written; Other, so that a restore stops here
            refusal(io::ErrorKind::Other, "the headset is off or out of range")
        }
        hidpp::Error::BadParams => {
            refusal(io::ErrorKind::InvalidInput, "invalid G733 control value")
        }
        // not `refusal`: the other zone may have been written before it (`write`)
        hidpp::Error::Hidpp10(_) | hidpp::Error::Hidpp20(_) => io::Error::other(format!(
            "the headset refused it ({e}): check the setting and try again"
        )),
        e => io::Error::other(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_plans_fit_both_zones() {
        // Breathing shows every control a plan can touch (effect, colour, period, brightness).
        let light = Light::default();
        let controls: Vec<Control> = ZONES
            .iter()
            .flat_map(|&(_, id, label)| light_controls(id, label, Some(2), &light))
            .collect();
        let scenes = [
            Scene::Off,
            Scene::Static([1, 2, 3]),
            Scene::Rainbow,
            Scene::TwoColour([255, 0, 0], [0, 0, 255]),
        ];
        for s in &scenes {
            crate::scene::check_plan(&controls, &scene_plan(s))
                .unwrap_or_else(|e| panic!("{s:?}: {e}"));
        }
        let two = scene_plan(&Scene::TwoColour([1, 1, 1], [2, 2, 2])).changes;
        assert_eq!(
            two,
            [
                ("logo.effect".into(), Value::Index(2)),
                ("logo.color".into(), Value::Color([1, 1, 1])),
                ("logo.period".into(), Value::Number(5.0)),
                ("logo.intensity".into(), Value::Number(100.0)),
                ("primary.effect".into(), Value::Index(2)),
                ("primary.color".into(), Value::Color([2, 2, 2])),
                ("primary.period".into(), Value::Number(5.0)),
                ("primary.intensity".into(), Value::Number(100.0)),
            ]
        );
        let one = scene_plan(&Scene::Static([3, 3, 3])).changes;
        assert_eq!(one[0], ("logo.effect".into(), Value::Index(1)));
        assert_eq!(one[1], ("logo.color".into(), Value::Color([3, 3, 3])));
        for s in &scenes {
            let plan = scene_plan(s);
            let ids: Vec<&str> = plan.changes.iter().map(|c| &*c.0).collect();
            assert!(ids.iter().any(|i| i.starts_with("logo.")), "{s:?}");
            assert!(ids.iter().any(|i| i.starts_with("primary.")), "{s:?}");
        }
        assert_eq!(EFFECTS[2], "Breathing");
        assert_eq!(EFFECTS[3], "Colour cycle");
    }

    /// Pads a reply's parameter bytes to the 16 the HID++ core returns.
    fn reply(bytes: &[u8]) -> [u8; 16] {
        let mut p = [0u8; 16];
        p[..bytes.len()].copy_from_slice(bytes);
        p
    }

    #[test]
    fn breathing_matches_reference_packet() {
        // HeadsetControl's `11 ff 04 3c 01 02 00 b6 ff 0f a0 00 64 00 ...` (zone 1, breathing,
        // 4 s, 100%), but with the effect ID 0x0A the headset accepted live (#38) for its 0x02.
        let e = Effect::Breathing {
            rgb: [0x00, 0xB6, 0xFF],
            period_ms: 4000,
            intensity: 100,
        };
        assert_eq!(
            set_zone_effect(ZONE_PRIMARY, &e, false),
            [
                0x01, 0x0A, 0x00, 0xB6, 0xFF, 0x0F, 0xA0, 0x00, 0x64, 0x00, 0x00, 0x00, 0x00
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
        assert_eq!(echo(&reply(&[0x00, 0x03])), FACTORY);
        // captured (#290): both zones on a 3 s cycle, as either zone reads back
        let cycle = Effect::Cycle {
            period_ms: 3000,
            intensity: 100,
        };
        let sent = echo(&set_zone_effect(ZONE_PRIMARY, &cycle, false));
        for zone in [0, 1] {
            let read = [zone, 3, 0, 0, 0, 0, 0, 0x0B, 0xB8, 0x64];
            assert_eq!(echo(&reply(&read)), sent);
        }
    }

    #[test]
    fn equalizer() {
        assert_eq!(
            parse_eq_info(&reply(&[0x0A, 0x0C, 0x01, 0x00, 0x00])),
            (10, -12, 12)
        );
        // a range byte past i8::MAX clamps instead of overflowing on negation
        for range in [0x80, 0xFF] {
            assert_eq!(
                parse_eq_info(&reply(&[0x0A, range, 0x01, 0x00, 0x00])),
                (10, -127, 127)
            );
        }
        let f0 = reply(&[
            0x00, 0x00, 0x20, 0x00, 0x40, 0x00, 0x7D, 0x00, 0xFA, 0x01, 0xF4, 0x03, 0xE8, 0x07,
            0xD0,
        ]);
        assert_eq!(
            parse_eq_frequencies(&f0, 0, 10),
            [32, 64, 125, 250, 500, 1000, 2000]
        );
        let f7 = reply(&[0x07, 0x0F, 0xA0, 0x1F, 0x40, 0x3E, 0x80]);
        assert_eq!(parse_eq_frequencies(&f7, 7, 10), [4000, 8000, 16000]);
        // a reply that echoes offset 0 for offset 7 still yields only the 3 bands left
        assert_eq!(parse_eq_frequencies(&f0, 7, 10).len(), 3);
        assert_eq!(parse_eq(&reply(&[])), [0; 10]);
        assert_eq!(
            parse_eq(&reply(&[0xF4, 0x0C, 0x03])),
            [-12, 12, 3, 0, 0, 0, 0, 0, 0, 0]
        );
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
    use crate::worker::{Command, Status, Update};
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Arc, Mutex};

    /// A simulated G733 answering HID++ requests from the replies read off the real headset.
    #[derive(Default)]
    struct Sim {
        off: bool,
        info_fails: bool,
        /// What each zone really shows, as an effect ID.
        effects: [u8; 2],
        /// What getZoneEffect returns after each zone's byte.
        echo: [Echo; 2],
        /// By effect ID, what each zone last got for it.
        kept: [BTreeMap<u8, Echo>; 2],
        sidetone: u8,
        eq: [i8; 10],
        auto_off: u8,
        /// Error code for every 8070 getZoneEffect (fnE) call.
        fne_error: Option<u8>,
        /// Error code for every 8070 setZoneEffect (fn3) call.
        set_effect_error: Option<u8>,
        /// setZoneEffect (fn3) for this zone alone is refused.
        refused_zone: Option<u8>,
        /// getFrequencies echoes offset 0 whatever was asked.
        bad_eq_echo: bool,
        /// 8070 getInfo extended capabilities (the real headset: 0x0003).
        ext_caps: u16,
        /// Every write to the node fails with an I/O error, like an unplugged dongle.
        io_error: bool,
        /// Unplugged while the app waits for its next answer.
        unplugged: bool,
        /// Unplugged, and plugged in again, before the next setZoneEffect (fn3) is answered.
        cut_write: bool,
        /// Plugged in again right away.
        replugged: bool,
        /// setZoneEffect (fn3) answers but changes nothing: an effect that won't stick.
        ignore_effect_writes: bool,
        /// Requests after this many are never answered, so the HID++ core times out.
        mute_after: Option<usize>,
        /// The next answers to these features' functions are another program's, in this order.
        foreign: VecDeque<(u16, u8, Vec<u8>)>,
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
            if matches!(self.foreign.front(), Some(f) if (f.0, f.1) == (feature, func)) {
                return Ok(self.foreign.pop_front().unwrap().2);
            }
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
                (0x8070, 0) => [&[0x02, 0x00, 0x01][..], &self.ext_caps.to_be_bytes()].concat(),
                (0x8070, 1) => vec![p[0], 0x00, 2 - p[0], 0x04],
                (0x8070, 2) => {
                    let id = Effect::id_of_index(p[1]).unwrap().to_be_bytes();
                    vec![p[0], p[1], id[0], id[1]]
                }
                (0x8070, 3) if self.set_effect_error.is_some() => {
                    return Err(self.set_effect_error.unwrap());
                }
                (0x8070, 3) if self.refused_zone == Some(p[0]) => return Err(0x02),
                (0x8070, 0xE) if self.fne_error.is_some() => return Err(self.fne_error.unwrap()),
                (0x8070, 3) => {
                    if !self.ignore_effect_writes {
                        self.land(p);
                    }
                    vec![]
                }
                (0x8070, 0xE) => [&[p[0]], &self.echo[p[0] as usize][..]].concat(),
                (0x8310, 0) => vec![0x0A, 0x0C, 0x01, 0x00, 0x00],
                (0x8310, 1) if p[0] == 0 || self.bad_eq_echo => vec![
                    0x00, 0x00, 0x20, 0x00, 0x40, 0x00, 0x7D, 0x00, 0xFA, 0x01, 0xF4, 0x03, 0xE8,
                    0x07, 0xD0,
                ],
                (0x8310, 1) => vec![0x07, 0x0F, 0xA0, 0x1F, 0x40, 0x3E, 0x80],
                (0x8310, 2) => self.eq.map(|g| g as u8).to_vec(),
                (0x8300, 0) => vec![self.sidetone],
                (0x8300, 1) => {
                    self.sidetone = p[0];
                    vec![]
                }
                _ => return Err(0x07),
            })
        }

        /// Switched off and on: the factory cycle, with no parameters to read back.
        fn reboot(&mut self) {
            self.effects = [3, 3];
            self.echo = [FACTORY; 2];
            self.kept = Default::default();
        }

        /// A setZoneEffect that reached the headset, as the real one took it (live, #290): both
        /// zones then read back its effect ID, each with what it last got for that effect.
        fn land(&mut self, p: &[u8]) {
            let (zone, id) = (p[0] as usize, p[1]);
            if self.echo == [FACTORY; 2] {
                // the factory cycle ends on both zones, and the other one goes dark
                self.effects[1 - zone] = 0;
            }
            self.effects[zone] = id;
            self.kept[zone].insert(id, echo(p));
            // for one it never got: black, or a cycle of 5 s at 100%
            let mut new = [0; 11];
            new[0] = id;
            if id == 3 {
                new[6..9].copy_from_slice(&[0x13, 0x88, 0x64]);
            }
            self.echo = [0, 1].map(|z| *self.kept[z].get(&id).unwrap_or(&new));
        }

        /// Requests that set something: (feature index, function, params).
        /// Every request that isn't a known getter, so an unexpected write shows up too.
        fn writes(&self) -> Vec<(u8, u8, Vec<u8>)> {
            let get = |f: u16, func: u8| match f {
                0x0000 | 0x0003 => true,
                0x8070 => matches!(func, 0 | 1 | 2 | 0xE),
                0x8310 => func <= 2,
                0x8300 | 0x1F20 => func == 0 || (f == 0x1F20 && func == 1),
                _ => false,
            };
            self.log
                .iter()
                .filter(|(f, func, _)| !get(TABLE[*f as usize], *func))
                .cloned()
                .collect()
        }
    }

    struct Link {
        sim: Arc<Mutex<Sim>>,
        queue: VecDeque<Vec<u8>>,
        removed: bool,
    }

    impl Write for Link {
        fn write(&mut self, r: &[u8]) -> io::Result<usize> {
            if self.sim.lock().unwrap().io_error {
                return Err(io::Error::from_raw_os_error(libc::ENODEV));
            }
            assert_eq!(
                (r[0], r[1], r.len()),
                (0x11, 0xFF, 20),
                "long reports to index 0xFF only"
            );
            let mut sim = self.sim.lock().unwrap();
            if TABLE[r[2] as usize] == 0x8070
                && r[3] >> 4 == 3
                && std::mem::take(&mut sim.cut_write)
            {
                self.removed = true;
                return Ok(r.len());
            }
            if sim.unplugged {
                self.removed = true;
                sim.unplugged = !sim.replugged;
                return Ok(r.len());
            }
            if sim.mute_after.is_some_and(|n| sim.log.len() >= n) {
                return Ok(r.len());
            }
            let reply = match sim.answer(r[2], r[3] >> 4, &r[4..]) {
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
            if self.removed {
                // as hidraw's read reports it
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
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
                removed: false,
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

    fn effect(controls: &[Control], zone: &str) -> Option<usize> {
        let Kind::Choice { index, .. } = find(controls, &format!("{zone}.effect")) else {
            panic!()
        };
        *index
    }

    fn baseline() -> Sim {
        Sim {
            effects: [3, 3],
            echo: [FACTORY; 2],
            auto_off: 30,
            ext_caps: 0x0003,
            ..Sim::default()
        }
    }

    /// Another program's answer in the first reading doesn't stay on the page (#1092), one that
    /// hides the lights never gets there, and none in the second takes a right page away (#1144).
    #[test]
    fn the_first_reading_is_confirmed() {
        // as text, since an unknown value (NaN) isn't equal to itself
        let page = |d: &mut G733<_>| format!("{:?}", d.controls().unwrap());
        let (mut d, _) = g733(baseline());
        let right = page(&mut d);
        for (feature, function, answer, at_once) in [
            (0x8070, 0, vec![1], true),                          // one zone: no lights
            (0x8070, 2, vec![1, 0, 0, 0], true), // the other zone's effect: no lights
            (0x8310, 0, vec![5, 3], false),      // half the bands, a smaller range
            (0x0003, 1, vec![0, b'B', b'L', b' ', 1, 2], false), // another firmware
        ] {
            let foreign = VecDeque::from([(feature, function, answer)]);
            let (mut d, sim) = g733(baseline());
            sim.lock().unwrap().foreign = foreign.clone();
            assert_eq!(page(&mut d) == right, at_once, "{feature:04X}");
            assert!(sim.lock().unwrap().foreign.is_empty(), "not taken");
            assert!(page(&mut d) == right, "{feature:04X} stays");

            let (mut d, sim) = g733(baseline());
            page(&mut d);
            sim.lock().unwrap().foreign = foreign;
            assert!(page(&mut d) == right, "{feature:04X} in the second");
            assert!(sim.lock().unwrap().foreign.is_empty(), "not taken");
        }
        // two readings that agree are enough
        let (mut d, sim) = g733(baseline());
        let mut asked = || {
            sim.lock().unwrap().log.clear();
            d.controls().unwrap();
            sim.lock().unwrap().log.len()
        };
        let [first, second, third, fourth] = [asked(), asked(), asked(), asked()];
        assert!(
            first >= second && second > third,
            "{first} {second} {third}"
        );
        assert_eq!(third, fourth);
    }

    #[test]
    fn readings_that_never_agree_fail_and_keep_the_restore_due() {
        let firmware = |n| (0x0003, 1, vec![0, b'B', b'L', b' ', 1, n]);
        let (mut d, sim) = g733(baseline());
        sim.lock().unwrap().foreign =
            [(0x8070, 0, vec![1]), firmware(1), firmware(2), firmware(3)].into();
        assert_eq!(d.controls().unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(d.take_reconnected(), None);
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), Some(Reconnect::PoweredOn));
        // with the headset known to be on: no power-on, and the lights are still known
        d.set("primary.effect", &Value::Index(1)).unwrap();
        sim.lock().unwrap().foreign = [1, 2, 3, 4].map(firmware).into();
        assert!(d.controls().is_err());
        assert_eq!(effect(&d.controls().unwrap(), "primary"), Some(1));
        assert_eq!(d.take_reconnected(), None);
    }

    /// #1144
    #[test]
    fn a_wrong_answer_in_the_first_reading_doesnt_use_up_the_restore() {
        let _config = CONFIG.lock().unwrap_or_else(|e| e.into_inner());
        let saved = [
            (crate::restore::TOGGLE, "on"),
            ("logo.effect", "choice:Static"),
            ("primary.effect", "choice:Off"),
        ];
        let saved = saved.map(|(k, v)| (k.to_string(), v.to_string())).into();
        crate::config::save_in(crate::config::SETTINGS, ID, &saved).unwrap();
        let sim = g733(baseline()).1;
        sim.lock().unwrap().foreign = [(0x8070, 2, vec![1, 0, 0, 0])].into();
        app_run(&sim, vec![]);
        crate::config::save_in(crate::config::SETTINGS, ID, &Default::default()).unwrap();
        let s = sim.lock().unwrap();
        assert!(s.foreign.is_empty(), "not taken");
        assert_eq!(s.effects, [1, 0]);
    }

    #[test]
    fn reads_the_headset_state() {
        let (mut d, _) = g733(baseline());
        let c = d.controls().unwrap();
        assert_eq!(
            find(&c, "battery"),
            &Kind::Readout("38 % (estimate, 3769 mV)".into())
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
            .filter(|c| c.id.starts_with("eq."))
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
        // the first one keeps the other zone cycling
        assert_eq!(writes.len(), 4);
        // breathing (ID 0x0A), colour 00B6FF, 4000 ms, 100%, p12 = 0
        let mut last = vec![
            0x01, 0x0A, 0x00, 0xB6, 0xFF, 0x0F, 0xA0, 0x00, 0x64, 0, 0, 0, 0,
        ];
        last.resize(16, 0);
        assert_eq!(writes[3], (4, 3, last));
        let c = d.controls().unwrap();
        assert_eq!(
            find(&c, "primary.color"),
            &Kind::Color(Some([0x00, 0xB6, 0xFF]))
        );
        let Kind::Slider { value, .. } = find(&c, "primary.period") else {
            panic!()
        };
        assert_eq!(*value, 4.0);
        // never this zone's effect (#290)
        assert_eq!(effect(&c, "logo"), Some(3));
    }

    #[test]
    fn eq_is_read_only() {
        let (mut d, sim) = g733(Sim {
            eq: [3, 0, 0, 0, 0, 0, 0, 0, 0, -2],
            ..baseline()
        });
        let c = d.controls().unwrap();
        let band0 = c.iter().find(|c| c.id == "eq.0").unwrap();
        assert!(!band0.enabled);
        assert_eq!(band0.unavailable.as_deref(), Some(EQ_REFUSED));
        assert!(matches!(band0.kind, Kind::Slider { value, .. } if value == 3.0));
        assert!(d.set("eq.0", &Value::Number(6.0)).is_err());
        let s = sim.lock().unwrap();
        assert!(s.writes().is_empty());
        assert!(
            !s.log.iter().any(|(f, func, _)| *f == 6 && *func >= 3),
            "no EQ write"
        );
    }

    #[test]
    fn a_bad_eq_echo_cant_add_bands() {
        let (mut d, _) = g733(Sim {
            bad_eq_echo: true,
            ..baseline()
        });
        let c = d.controls().unwrap();
        assert_eq!(c.iter().filter(|c| c.id.starts_with("eq.")).count(), 10);
    }

    #[test]
    fn a_rejected_lighting_write_keeps_the_old_state() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.set("primary.effect", &Value::Index(1)).unwrap();
        sim.lock().unwrap().set_effect_error = Some(0x02);
        assert!(d.set("primary.color", &Value::Color([9, 9, 9])).is_err());
        sim.lock().unwrap().set_effect_error = None;
        let c = d.controls().unwrap();
        assert_eq!(find(&c, "primary.color"), &Kind::Color(Some(DEFAULT_RGB)));
    }

    #[test]
    fn unreadable_effect_shows_unknown_and_refuses_parameters() {
        let (mut d, sim) = g733(Sim {
            fne_error: Some(0x05),
            ..baseline()
        });
        let c = d.controls().unwrap();
        let Kind::Choice { index, .. } = find(&c, "logo.effect") else {
            panic!()
        };
        assert_eq!(*index, None);
        assert!(!c.iter().any(|c| c.id == "logo.period"));
        assert!(d.set("logo.period", &Value::Number(3.0)).is_err());
        assert!(
            sim.lock().unwrap().writes().is_empty(),
            "no guessed effect written"
        );
        // picking an effect works, and is then remembered
        d.set("logo.effect", &Value::Index(3)).unwrap();
        d.set("logo.period", &Value::Number(3.0)).unwrap();
        let c = d.controls().unwrap();
        let Kind::Slider { value, .. } = find(&c, "logo.period") else {
            panic!()
        };
        assert_eq!(*value, 3.0);
    }

    /// The headset stays on while its receiver is out (#1145).
    #[test]
    fn a_dropped_node_keeps_the_lights_only_while_the_headset_shows_them() {
        let blue = Value::Color([0, 0, 255]);
        let other = echo(&set_zone_effect(ZONE_PRIMARY, &Effect::Off, false));
        // the echo found then, if another one, and the effect shown
        let meanwhile = [
            (None, Some(1)),
            (Some(FACTORY), Some(3)),
            (Some(other), None),
        ];
        // the change comes first, or a read that finds the receiver back
        for ((found, shown), read) in meanwhile.into_iter().flat_map(|m| [(m, false), (m, true)]) {
            let (mut d, sim) = g733(baseline());
            d.controls().unwrap();
            d.set("primary.effect", &Value::Index(1)).unwrap();
            d.take_reconnected();
            sim.lock().unwrap().io_error = true;
            let e = d.controls().unwrap_err();
            assert_eq!(e.raw_os_error(), Some(libc::ENODEV));
            sim.lock().unwrap().io_error = false;
            if let Some(found) = found {
                sim.lock().unwrap().echo = [found; 2];
            }
            if read {
                assert_eq!(effect(&d.controls().unwrap(), "primary"), shown);
                assert_eq!(d.take_reconnected(), Some(Reconnect::PoweredOn));
            }
            let writes = sim.lock().unwrap().writes().len();
            let set = d.set("primary.color", &blue).map_err(|e| e.to_string());
            match shown {
                Some(1) => assert_eq!(set, Ok(())),
                Some(_) => assert!(set.unwrap_err().contains("check the page")),
                None => assert!(set.unwrap_err().starts_with("pick the Top LEDs effect")),
            }
            let sent = sim.lock().unwrap().writes().split_off(writes);
            if shown != Some(1) {
                assert!(sent.is_empty(), "{sent:?}");
                continue;
            }
            let rgb = [0, 0, 255];
            let frame = set_zone_effect(ZONE_PRIMARY, &Effect::Static { rgb }, false);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].2[..frame.len()], frame);
            let c = d.controls().unwrap();
            assert_eq!(find(&c, "primary.color"), &Kind::Color(Some(rgb)));
            assert_eq!(
                d.take_reconnected(),
                (!read).then_some(Reconnect::PoweredOn)
            );
        }
    }

    /// #1145: the change goes out, and the restore after it brings the new value, not the old one.
    #[test]
    fn the_first_change_after_a_replug_is_made_and_kept() {
        let _config = CONFIG.lock().unwrap_or_else(|e| e.into_inner());
        crate::config::save_in(crate::config::SETTINGS, ID, &Default::default()).unwrap();
        let set = |control: &str, value| Command::Set {
            device: ID.into(),
            control: control.into(),
            value,
            seen: 0,
        };
        let sim = g733(baseline()).1;
        let page = app_run(
            &sim,
            vec![
                (|_| {}, set("primary.effect", Value::Index(1))),
                (|_| {}, set(crate::restore::TOGGLE, Value::Bool(true))),
                (|s| s.io_error = true, Command::Refresh),
                (
                    |s| {
                        s.io_error = false;
                        s.log.clear();
                    },
                    set("primary.color", Value::Color([0, 0, 255])),
                ),
            ],
        );
        let saved = crate::config::load_in(crate::config::SETTINGS, ID);
        crate::config::save_in(crate::config::SETTINGS, ID, &Default::default()).unwrap();
        assert_eq!(saved["primary.color"], "color:0000ff");
        assert_eq!(
            find(&page, "primary.color"),
            &Kind::Color(Some([0, 0, 255]))
        );
        // the change, then the restore's effect and colour
        let rgb = [0, 0, 255];
        let frame = set_zone_effect(ZONE_PRIMARY, &Effect::Static { rgb }, false);
        let sent = sim.lock().unwrap().writes();
        let sent: Vec<_> = sent.iter().map(|w| &w.2[..frame.len()]).collect();
        assert_eq!(sent, [frame; 3]);
    }

    /// Nobody knows whether it landed.
    #[test]
    fn a_write_cut_off_by_the_unplug_leaves_its_zone_unknown() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        for zone in ["logo", "primary"] {
            d.set(&format!("{zone}.effect"), &Value::Index(1)).unwrap();
        }
        sim.lock().unwrap().cut_write = true;
        assert!(d.set("primary.color", &Value::Color([1, 2, 3])).is_err());
        let c = d.controls().unwrap();
        assert_eq!(effect(&c, "primary"), None);
    }

    #[test]
    fn no_zone_effect_reads_without_ext_caps_bit_0() {
        let (mut d, sim) = g733(Sim {
            ext_caps: 0x0002,
            ..baseline()
        });
        let c = d.controls().unwrap();
        let Kind::Choice { index, .. } = find(&c, "primary.effect") else {
            panic!()
        };
        assert_eq!(*index, None);
        assert!(d.set("primary.period", &Value::Number(2.0)).is_err());
        d.set("primary.effect", &Value::Index(3)).unwrap();
        d.set("primary.period", &Value::Number(2.0)).unwrap();
        let s = sim.lock().unwrap();
        assert!(
            !s.log.iter().any(|(f, func, _)| *f == 4 && *func == 0xE),
            "no fnE sent"
        );
        assert_eq!(s.writes().len(), 2);
    }

    #[test]
    fn reports_power_on_when_first_seen_and_after_off_or_a_lost_node() {
        use Reconnect::PoweredOn;
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), Some(PoweredOn), "first seen on");
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), None);
        sim.lock().unwrap().off = true;
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), None, "off is not a reconnect");
        sim.lock().unwrap().off = false;
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), Some(PoweredOn));
        sim.lock().unwrap().io_error = true;
        assert!(d.controls().is_err());
        sim.lock().unwrap().io_error = false;
        d.controls().unwrap();
        assert_eq!(
            d.take_reconnected(),
            Some(PoweredOn),
            "after the node came back"
        );
    }

    #[test]
    fn a_reboot_between_reads_is_reported_once_and_forgets_the_lighting() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.take_reconnected();
        d.set("primary.effect", &Value::Index(1)).unwrap();
        d.set("primary.color", &Value::Color([0, 0, 255])).unwrap();
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), None);
        sim.lock().unwrap().reboot();
        let c = d.controls().unwrap();
        assert_eq!(d.take_reconnected(), Some(Reconnect::Diverged));
        assert!(
            !c.iter().any(|c| c.id == "primary.color"),
            "shows the cycle"
        );
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), None, "once");
    }

    #[test]
    fn the_volatile_controls_are_the_lighting_controls() {
        let (mut d, _) = g733(baseline());
        d.controls().unwrap();
        // Breathing shows every parameter
        d.set("logo.effect", &Value::Index(2)).unwrap();
        d.set("primary.effect", &Value::Index(2)).unwrap();
        let c = d.controls().unwrap();
        let lighting: Vec<_> = c
            .iter()
            .filter(|c| {
                c.group
                    .as_deref()
                    .is_some_and(|g| g.starts_with("Lighting"))
            })
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(lighting, d.volatile_controls());
    }

    /// What happens to the headset, then the command sent.
    type Step = (fn(&mut Sim), Command);

    /// One start of the app on `sim`, through the worker. Returns the last page.
    fn app_run(sim: &Arc<Mutex<Sim>>, given: Vec<Step>) -> Vec<Control> {
        let shared = sim.clone();
        let d = G733::new(move || {
            Ok(Link {
                sim: shared.clone(),
                queue: VecDeque::new(),
                removed: false,
            })
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let (utx, urx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            crate::worker::run(vec![Box::new(d)], rx, move |u| utx.send(u).unwrap())
        });
        let mut page = Vec::new();
        // the start's own reads and restore are done once the first refresh is answered
        let first: Step = (|_| {}, Command::Refresh);
        for (n, (before, command)) in std::iter::once(first).chain(given).enumerate() {
            before(&mut sim.lock().unwrap());
            tx.send(command).unwrap();
            loop {
                let state = match urx.recv_timeout(Duration::from_secs(5)).unwrap() {
                    Update::Devices(mut all) => all.remove(0),
                    Update::Device(d) | Update::Pushed(d) => d,
                    Update::Scene { .. } => continue,
                };
                let done = state.seq == n as u64 + 1;
                page = state.controls;
                if done {
                    break;
                }
            }
        }
        drop(tx);
        worker.join().unwrap();
        // a restore after the last command shows on the page too
        for u in urx.try_iter() {
            if let Update::Device(d) = u {
                page = d.controls;
            }
        }
        page
    }

    /// #424: found in either order, each has its own id, and only the headset whose page it is
    /// gets a change. What was saved for a single one is restored on the first alone.
    #[test]
    fn a_change_on_one_of_two_headsets_reaches_only_that_one() {
        let _config = CONFIG.lock().unwrap_or_else(|e| e.into_inner());
        let saved = [
            (crate::restore::TOGGLE, "on"),
            ("primary.effect", "choice:Off"),
        ];
        let saved = saved.map(|(k, v)| (k.to_string(), v.to_string())).into();
        crate::config::save_in(crate::config::SETTINGS, ID, &saved).unwrap();
        for swapped in [false, true] {
            let nodes = hidraw::tests::Tree::new("headsets").two(swapped);
            let ids: Vec<_> = headsets(nodes).iter().map(|h| h.id()).collect();
            assert_eq!(ids, [ID, "g733:046d:0afe:usb-12/input2"]);
            let (mut first, a) = g733(baseline());
            let (mut second, b) = g733(baseline());
            (first.id, second.id) = (ids[0].clone(), ids[1].clone());
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(Command::Set {
                device: ids[1].clone(),
                control: "sidetone".into(),
                value: Value::Number(40.0),
                seen: 0,
            })
            .unwrap();
            drop(tx);
            crate::worker::run(vec![Box::new(first), Box::new(second)], rx, |_| {});
            let (a, b) = (a.lock().unwrap(), b.lock().unwrap());
            assert_eq!((a.sidetone, b.sidetone), (0, 40));
            assert_eq!((a.effects[1], b.effects), (0, [3, 3]), "restored");
            assert_eq!(b.writes().len(), 1, "{:?}", b.writes());
        }
        crate::config::save_in(crate::config::SETTINGS, ID, &Default::default()).unwrap();
    }

    #[test]
    fn an_effect_comes_with_the_users_own_values() {
        let _config = CONFIG.lock().unwrap_or_else(|e| e.into_inner());
        let id = ID;
        let set = |control: &str, value| Command::Set {
            device: id.into(),
            control: control.into(),
            value,
            seen: 0,
        };
        let as_is: fn(&mut Sim) = |_| {};
        let answer: fn(&mut Sim) = |s| s.mute_after = None;
        // the next command's first request is answered, or its first two, then nothing is
        let mute_1: fn(&mut Sim) = |s| s.mute_after = Some(s.log.len() + 1);
        let mute_2: fn(&mut Sim) = |s| s.mute_after = Some(s.log.len() + 2);
        let off: fn(&mut Sim) = |s| s.off = true;
        let on: fn(&mut Sim) = |s| {
            s.off = false;
            s.reboot();
        };
        let (fixed, breathing, cycle) = (Value::Index(1), Value::Index(2), Value::Index(3));
        let save = |values: &[(&str, &str)]| {
            let mut all: crate::config::Settings = values
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            all.insert(crate::restore::TOGGLE.into(), "on".into());
            crate::config::save_in(crate::config::SETTINGS, id, &all).unwrap();
        };
        let saved = |control: &str| {
            crate::config::load_in(crate::config::SETTINGS, id)
                .remove(control)
                .unwrap_or_default()
        };
        let period = |page: &[Control]| match find(page, "logo.period") {
            Kind::Slider { value, .. } => *value,
            _ => panic!(),
        };
        let blue_fixed = [
            ("logo.effect", "choice:Static"),
            ("logo.color", "color:0000ff"),
            ("logo.period", "number:3"),
        ];
        let blue = Kind::Color(Some([0, 0, 255]));

        // after a start on Static, the cycle comes with the 3 s from before, in one frame
        save(&blue_fixed);
        let sim = g733(baseline()).1;
        // the first start also ends the factory cycle, which takes a write more
        app_run(&sim, vec![]);
        sim.lock().unwrap().log.clear();
        app_run(&sim, vec![]);
        let at_start = sim.lock().unwrap().writes().len();
        sim.lock().unwrap().log.clear();
        let page = app_run(&sim, vec![(as_is, set("logo.effect", cycle.clone()))]);
        assert_eq!(period(&page), 3.0);
        assert_eq!(sim.lock().unwrap().writes().len(), at_start + 1);
        assert_eq!(
            period(&app_run(&sim, vec![])),
            3.0,
            "and so at the next start"
        );

        // a refresh that timed out in between: the driver forgot what the headset shows
        save(&blue_fixed);
        let steps = vec![
            (mute_1, Command::Refresh),
            (answer, set("logo.effect", breathing.clone())),
        ];
        let page = app_run(&g733(baseline()).1, steps);
        assert_eq!((period(&page), find(&page, "logo.color")), (3.0, &blue));
        assert_eq!(saved("logo.color"), "color:0000ff");

        // the headset off at the start, or later, and an effect chosen before the app has read
        // that it's back on
        // (a scene brings its own period, #716)
        let rainbow = Command::Scene(Scene::Rainbow);
        for (command, shown) in [(set("logo.effect", cycle.clone()), 3.0), (rainbow, 5.0)] {
            for off_at_start in [true, false] {
                save(&blue_fixed);
                let sim = g733(baseline()).1;
                sim.lock().unwrap().off = off_at_start;
                let steps = vec![(off, Command::Refresh), (on, command.clone())];
                assert_eq!(period(&app_run(&sim, steps)), shown);
                assert_eq!(saved("logo.period"), format!("number:{shown}"));
            }
        }

        // two changes accepted whose reads both failed: the later value is the one kept
        save(&[
            ("logo.effect", "choice:Colour cycle"),
            ("logo.period", "number:3"),
        ]);
        let steps = vec![
            (mute_2, set("logo.period", Value::Number(8.0))),
            (
                |s: &mut Sim| s.mute_after = Some(s.log.len() + 3),
                set("logo.effect", breathing),
            ),
            (answer, set("logo.effect", fixed)),
            (as_is, set("logo.effect", cycle)),
        ];
        let page = app_run(&g733(baseline()).1, steps);
        assert_eq!(saved("logo.period"), "number:8");
        assert_eq!(period(&page), 8.0);
        crate::config::save_in(crate::config::SETTINGS, id, &Default::default()).unwrap();
    }

    #[test]
    fn a_parameter_is_saved_with_the_effect_it_was_set_for() {
        let _config = CONFIG.lock().unwrap_or_else(|e| e.into_inner());
        let as_is: fn(&mut Sim) = |_| {};
        let set = |control: &str, value| Command::Set {
            device: ID.into(),
            control: control.into(),
            value,
            seen: 0,
        };
        let saved = |control: &str| {
            crate::config::load_in(crate::config::SETTINGS, ID)
                .remove(control)
                .unwrap_or_default()
        };
        let restore_on = (as_is, set(crate::restore::TOGGLE, Value::Bool(true)));
        let blue = [
            (as_is, set("primary.effect", Value::Index(1))),
            (as_is, set("primary.color", Value::Color([0, 0, 255]))),
        ];

        // #551: restarted with the restore off, then on again, and only the period changed
        let sim = g733(baseline()).1;
        let mut steps = blue.to_vec();
        steps.extend([
            (Sim::reboot as fn(&mut Sim), Command::Refresh),
            restore_on.clone(),
            (as_is, set("primary.period", Value::Number(8.0))),
        ]);
        app_run(&sim, steps);
        assert_eq!(saved("primary.effect"), "choice:Colour cycle");
        let page = app_run(&sim, vec![]);
        assert!(
            matches!(find(&page, "primary.period"), Kind::Slider { value, .. } if *value == 8.0),
            "and so at the next start"
        );
        crate::config::save_in(crate::config::SETTINGS, ID, &Default::default()).unwrap();

        // a scene's colour belongs to the scene's effect, not to the one shown before it
        let mut steps = blue.to_vec();
        let scene = Scene::TwoColour([255, 0, 0], [0, 255, 0]);
        steps.extend([restore_on, (as_is, Command::Scene(scene))]);
        app_run(&g733(baseline()).1, steps);
        assert_eq!(saved("primary.effect"), "choice:Breathing");
        assert_eq!(saved("primary.color"), "color:00ff00");
        crate::config::save_in(crate::config::SETTINGS, ID, &Default::default()).unwrap();
    }

    #[test]
    fn an_effect_that_wont_stick_is_restored_once_and_retried_once_through_the_worker() {
        use crate::worker::{self, Command, Update};
        let _config = CONFIG.lock().unwrap_or_else(|e| e.into_inner());
        let (d, sim) = g733(baseline());
        let id = d.id();
        let (tx, rx) = std::sync::mpsc::channel();
        let (utx, urx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            worker::run(vec![Box::new(d)], rx, move |u| utx.send(u).unwrap())
        });
        let mut sent = 0;
        // sends `c` and waits for its reply; a restore an earlier command caused has run by then
        let mut send = move |c: Command| {
            tx.send(c).unwrap();
            sent += 1;
            loop {
                let seq = match urx.recv_timeout(std::time::Duration::from_secs(5)).unwrap() {
                    Update::Devices(all) => all[0].seq,
                    Update::Device(d) | Update::Pushed(d) => d.seq,
                    Update::Scene { seq, .. } => seq,
                };
                if seq == sent {
                    break;
                }
            }
        };
        let set = |control: &str, value| Command::Set {
            device: id.clone(),
            control: control.into(),
            value,
            seen: 0,
        };
        send(set("logo.effect", Value::Index(1)));
        send(set(crate::restore::TOGGLE, Value::Bool(true)));
        {
            // rebooted unseen, and from now on the effect writes don't take
            let mut s = sim.lock().unwrap();
            s.reboot();
            s.ignore_effect_writes = true;
            s.log.clear();
        }
        // the saved zone's writes only: each try also writes the other one, back in its factory
        // cycle (#290)
        let tries = || {
            let writes = sim.lock().unwrap().writes();
            writes.iter().filter(|(_, _, p)| p[0] == 0).count()
        };
        for _ in 0..4 {
            send(Command::Refresh);
        }
        assert_eq!(tries(), 1, "one restore");
        // the worker wakes on its own for the retry, 3 s on
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while tries() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(tries(), 2, "retried with no command");
        // nothing comes after the retry, however long it waits
        std::thread::sleep(std::time::Duration::from_millis(3500));
        for _ in 0..4 {
            send(Command::Refresh);
        }
        drop(send);
        worker.join().unwrap();
        assert_eq!(
            tries(),
            2,
            "and one retry, never more: {:?}",
            sim.lock().unwrap().writes()
        );
        crate::config::save_in(crate::config::SETTINGS, &id, &Default::default()).unwrap();
    }

    /// #604: hidraw's read ends with EIO then, which the page showed as a device error.
    #[test]
    fn unplugged_during_a_request_reads_as_disconnected() {
        for (replugged, change) in [(false, false), (false, true), (true, true)] {
            let (d, sim) = g733(baseline());
            let (tx, rx) = std::sync::mpsc::channel();
            let (utx, urx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                crate::worker::run(vec![Box::new(d)], rx, move |u| utx.send(u).unwrap())
            });
            let send = |c: Command, seq| {
                tx.send(c).unwrap();
                loop {
                    let state = match urx.recv_timeout(Duration::from_secs(5)).unwrap() {
                        Update::Devices(mut all) => all.remove(0),
                        Update::Device(d) | Update::Pushed(d) => d,
                        Update::Scene { .. } => continue,
                    };
                    if state.seq == seq {
                        return state.status;
                    }
                }
            };
            assert_eq!(send(Command::Refresh, 1), Status::Ok);
            {
                let mut s = sim.lock().unwrap();
                (s.unplugged, s.replugged) = (true, replugged);
            }
            let command = match change {
                true => Command::Set {
                    device: ID.into(),
                    control: "sidetone".into(),
                    value: Value::Number(50.0),
                    seen: 0,
                },
                false => Command::Refresh,
            };
            let status = send(command, 2);
            match replugged {
                false => assert_eq!(status, Status::Disconnected, "change: {change}"),
                true => assert!(
                    matches!(&status, Status::Error(e) if e.contains("is back")),
                    "{status:?}"
                ),
            }
            drop(tx);
            worker.join().unwrap();
        }
    }

    #[test]
    fn headset_off_forgets_lighting_parameters() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.set("primary.effect", &Value::Index(1)).unwrap();
        sim.lock().unwrap().off = true;
        d.controls().unwrap();
        sim.lock().unwrap().off = false;
        let c = d.controls().unwrap();
        assert_eq!(effect(&c, "primary"), None);
        assert!(!c.iter().any(|c| c.id == "primary.color"));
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

    /// Another program's 20 minutes is on the page, and the time changes before the choice arrives:
    /// the choice made is written, or nothing (#337).
    #[test]
    fn auto_off_sets_the_choice_shown_after_the_time_changed() {
        for (now, usual) in [(5, true), (25, true), (5, false)] {
            let (mut d, sim) = g733(Sim {
                auto_off: 20,
                ..baseline()
            });
            let c = d.controls().unwrap();
            let Kind::Choice { options, index } = find(&c, "auto_off") else {
                panic!()
            };
            assert_eq!(options[index.unwrap()], "20 min");
            let label = if usual { "30 min" } else { "20 min" };
            let at = options.iter().position(|o| o == label).unwrap();
            sim.lock().unwrap().auto_off = now;
            let set = d.set("auto_off", &Value::Index(at));
            assert_eq!(set.is_ok(), usual, "{label} over {now} min: {set:?}");
            let minutes = sim.lock().unwrap().auto_off;
            assert_eq!(minutes, if usual { 30 } else { now });
        }
    }

    #[test]
    fn bad_values_are_refused_without_writing() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        assert!(d.set("logo.effect", &Value::Index(4)).is_err());
        assert!(d.set("eq.10", &Value::Number(1.0)).is_err());
        assert!(d.set("firmware", &Value::Trigger).is_err());
        // the factory cycle uses no colour: refused, not a cycle re-sent
        let refused = d.set("logo.color", &Value::Color([0, 0, 255])).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidInput);
        assert!(sim.lock().unwrap().writes().is_empty());
    }

    /// #569: the worker prints every failed change of a restore as "not restored".
    #[test]
    fn a_restore_fails_only_for_what_the_headset_misses() {
        let failed = |sim: Sim, changes: &[(&str, Value)]| {
            let (mut d, sim) = g733(sim);
            d.controls().unwrap();
            let changes: Vec<_> = changes
                .iter()
                .map(|(id, v)| (id.to_string(), v.clone()))
                .collect();
            let r = crate::scene::replay(&mut d, &changes, crate::restore::keep_going);
            let failed: Vec<_> = r
                .failed
                .iter()
                .map(|(i, _)| changes[*i].0.clone())
                .collect();
            (failed, sim.lock().unwrap().writes().len())
        };
        let fixed = ("logo.effect", Value::Index(1));
        let blue = ("logo.color", Value::Color([0, 0, 255]));
        let period = ("logo.period", Value::Number(4.0));
        // Static uses no period: neither sent nor missing (the third write is the other zone's)
        let all = [fixed.clone(), blue.clone(), period.clone()];
        assert_eq!(failed(baseline(), &all), (vec![], 3));
        // a colour whose effect wasn't saved, on the factory cycle
        assert_eq!(
            failed(baseline(), std::slice::from_ref(&blue)).0,
            ["logo.color"]
        );
        // one that no effect can take
        let bad = [fixed.clone(), ("logo.color", Value::Number(1.0))];
        assert_eq!(failed(baseline(), &bad).0, ["logo.color"]);
        // the effect itself refused: the restore ends there
        let refusing = Sim {
            set_effect_error: Some(0x02),
            ..baseline()
        };
        assert_eq!(failed(refusing, &[fixed, period]).0, ["logo.effect"]);
    }

    #[test]
    fn a_timeout_is_not_a_power_cycle_and_a_failed_read_raises_nothing() {
        // where the sidetone read comes, after the battery, info and zone reads
        let (mut probe, log) = g733(baseline());
        probe.controls().unwrap();
        let sidetone = log
            .lock()
            .unwrap()
            .log
            .iter()
            .position(|(f, func, _)| TABLE[*f as usize] == 0x8300 && *func == 0);
        let (mut d, sim) = g733(baseline());
        // everything up to the sidetone read answers, that one doesn't: no power-on from it
        sim.lock().unwrap().mute_after = Some(sidetone.unwrap());
        assert_eq!(d.controls().unwrap_err().kind(), io::ErrorKind::TimedOut);
        assert_eq!(d.take_reconnected(), None);
        sim.lock().unwrap().mute_after = None;
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), Some(Reconnect::PoweredOn));
        // a lone timeout on a headset known to be on: still on, nothing to restore
        let mut s = sim.lock().unwrap();
        s.mute_after = Some(s.log.len());
        drop(s);
        assert!(d.controls().is_err());
        sim.lock().unwrap().mute_after = None;
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), None);
    }

    /// The tests that run the worker on the G733 share its saved section: one at a time.
    static CONFIG: Mutex<()> = Mutex::new(());

    /// The watcher's handle: each report sent is one read; a dropped sender ends it.
    struct Port(std::sync::mpsc::Receiver<Vec<u8>>);

    impl Read for Port {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Ok(report) = self.0.recv() else {
                return Ok(0);
            };
            buf[..report.len()].copy_from_slice(&report);
            Ok(report.len())
        }
    }

    /// A G733 with a watcher handle, and the sender that feeds it reports.
    fn watched(
        sim: Sim,
    ) -> (
        G733<Link>,
        Arc<Mutex<Sim>>,
        std::sync::mpsc::Sender<Vec<u8>>,
    ) {
        let (d, sim) = g733(sim);
        let (reports, rx) = std::sync::mpsc::channel();
        let mut rx = Some(rx);
        let d = d.watching(move || {
            let rx = rx.take().ok_or(io::ErrorKind::NotFound)?;
            Ok(Box::new(Port(rx)) as Box<dyn Read + Send>)
        });
        (d, sim, reports)
    }

    /// A report the headset pushes on its own: 1F20 (index 8) event 0, as captured (#39).
    fn event(params: &[u8]) -> Vec<u8> {
        [&[0x11, 0xFF, 0x08, 0x00][..], params, &[0; 13]].concat()
    }

    #[test]
    fn the_watcher_wakes_only_for_1f20_events() {
        // before any read has found the 1F20 index, nothing wakes it
        let (mut d, _, reports) = watched(baseline());
        let mut watch = d.watcher().expect("a watcher, even before any read");
        reports.send(event(&[0x0F, 0x59, 0x01])).unwrap();
        drop(reports);
        drop(d);
        assert!(watch().is_err(), "the event was skipped");

        let (mut d, _, reports) = watched(baseline());
        let mut watch = d.watcher().expect("a watcher");
        d.controls().unwrap();
        for skipped in [
            [&[0x11, 0xFF, 0x08, 0x02][..], &[0; 16]].concat(), // a reply to us
            [&[0x11, 0xFF, 0x04, 0x00][..], &[0; 16]].concat(), // another feature's event
            [&[0x11, 0xFF, 0x08, 0x10][..], &[0; 16]].concat(), // 1F20, event 1
            vec![0x02, 0xE9, 0x00],                             // a volume key
        ] {
            reports.send(skipped).unwrap();
        }
        // the power-on event as captured: on, 3929 mV
        reports.send(event(&[0x0F, 0x59, 0x01])).unwrap();
        watch().unwrap();
        assert!(d.pushed.load(Ordering::Acquire));
        assert!(d.watcher().is_none(), "one watcher");
        reports.send(vec![0x02, 0xE9, 0x00]).unwrap();
        drop(reports);
        drop(d);
        assert!(
            watch().is_err(),
            "only the event woke it, and it ends with the device"
        );
    }

    #[test]
    fn a_replugged_receiver_is_watched_again_once_a_read_reached_it() {
        use std::sync::mpsc::{Receiver, channel};
        let (d, _) = g733(baseline());
        let (first, rx1) = channel();
        let (second, rx2) = channel();
        let (opened, opens) = channel();
        let mut ports: VecDeque<Option<Receiver<Vec<u8>>>> = [Some(rx1), None, Some(rx2)].into();
        let mut d = d.watching(move || {
            opened.send(()).unwrap();
            let rx = ports.pop_front().flatten().ok_or(io::ErrorKind::NotFound)?;
            Ok(Box::new(Port(rx)) as Box<dyn Read + Send>)
        });
        let mut watch = d.watcher().unwrap();
        opens.try_recv().unwrap();
        d.controls().unwrap();
        let (woke, wakes) = channel();
        let watching = std::thread::spawn(move || {
            while watch().is_ok() {
                woke.send(()).unwrap();
            }
        });
        // unplugged: nothing is opened until a read reaches the headset
        drop(first);
        let wait = Duration::from_millis(200);
        assert!(opens.recv_timeout(wait).is_err(), "no polling");
        // reads that do, until it opened twice: the first open fails, the second works
        for _ in 0..2 {
            let mut reads = 0..100;
            while opens.recv_timeout(Duration::from_millis(50)).is_err() {
                assert!(reads.next().is_some(), "never opened again");
                d.controls().unwrap();
            }
        }
        second.send(event(&[0x0F, 0x59, 0x01])).unwrap();
        wakes.recv_timeout(Duration::from_secs(5)).unwrap();
        d.controls().unwrap();
        assert!(opens.recv_timeout(wait).is_err(), "one handle at a time");
        // unplugged for good, and the worker ends: so does the watching
        drop(second);
        drop(d);
        watching.join().unwrap();
    }

    #[test]
    fn an_app_started_with_the_headset_off_still_wakes_on_its_power_on() {
        let (mut d, sim, reports) = watched(Sim {
            off: true,
            ..baseline()
        });
        let mut watch = d.watcher().expect("a watcher, though the headset is off");
        // the off read still finds the 1F20 index
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), None);
        sim.lock().unwrap().off = false;
        reports.send(event(&[0x0F, 0x59, 0x01])).unwrap();
        drop(reports);
        assert!(watch().is_ok(), "the power-on event woke it");
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), Some(Reconnect::PoweredOn));
    }

    #[test]
    fn a_power_on_event_after_a_timeout_reports_power_on() {
        let (mut d, sim, reports) = watched(baseline());
        let mut watch = d.watcher().unwrap();
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), Some(Reconnect::PoweredOn));
        d.set("primary.effect", &Value::Index(1)).unwrap();
        // the headset goes off while a read waits: a timeout
        let mut s = sim.lock().unwrap();
        s.mute_after = Some(s.log.len());
        drop(s);
        assert!(d.controls().is_err());
        // it comes back on in the factory cycle
        let mut s = sim.lock().unwrap();
        s.mute_after = None;
        s.reboot();
        drop(s);
        reports.send(event(&[0x0F, 0x59, 0x01])).unwrap();
        watch().unwrap();
        // a read that times out doesn't take the event: the next full read does
        let mut s = sim.lock().unwrap();
        s.mute_after = Some(s.log.len());
        drop(s);
        assert!(d.controls().is_err());
        sim.lock().unwrap().mute_after = None;
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), Some(Reconnect::PoweredOn));
        // and without the event, as before: nothing to compare, so nothing seen
        let mut s = sim.lock().unwrap();
        s.mute_after = Some(s.log.len());
        drop(s);
        assert!(d.controls().is_err());
        sim.lock().unwrap().mute_after = None;
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), None);
    }

    /// Writes a Colour cycle with its own speed to both zones, and reads as the worker does.
    fn custom_cycle(d: &mut G733<Link>) {
        for zone in ["logo", "primary"] {
            d.set(&format!("{zone}.effect"), &Value::Index(3)).unwrap();
            d.set(&format!("{zone}.period"), &Value::Number(2.0))
                .unwrap();
        }
        d.controls().unwrap();
    }

    /// A read that times out, then the link back.
    fn time_out(d: &mut G733<Link>, sim: &Mutex<Sim>) {
        let mut s = sim.lock().unwrap();
        s.mute_after = Some(s.log.len());
        drop(s);
        assert!(d.controls().is_err());
        sim.lock().unwrap().mute_after = None;
    }

    #[test]
    fn the_zone_that_isnt_changed_keeps_the_factory_cycle() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.set("primary.effect", &Value::Index(1)).unwrap();
        assert_eq!(sim.lock().unwrap().effects, [3, 1]);
        let c = d.controls().unwrap();
        assert_eq!(
            (effect(&c, "logo"), effect(&c, "primary")),
            (Some(3), Some(1))
        );
        // only the first change needs that
        let before = sim.lock().unwrap().writes().len();
        d.set("primary.effect", &Value::Index(0)).unwrap();
        assert_eq!(sim.lock().unwrap().writes().len(), before + 1);
        // settings saved by v1.2.0 with only each zone's period, replayed after a power-on
        sim.lock().unwrap().reboot();
        d.controls().unwrap();
        for zone in ["logo", "primary"] {
            d.set(&format!("{zone}.period"), &Value::Number(3.0))
                .unwrap();
        }
        let cycle = Effect::Cycle {
            period_ms: 3000,
            intensity: 100,
        };
        let sent = echo(&set_zone_effect(0, &cycle, false));
        let writes = sim.lock().unwrap().writes();
        let last = |zone: u8| writes.iter().rfind(|(_, _, p)| p[0] == zone).unwrap();
        assert_eq!([0, 1].map(|zone| echo(&last(zone).2)), [sent; 2]);
    }

    #[test]
    fn a_request_lost_after_a_power_on_leaves_no_zone_dark() {
        // the read before them is answered, then the other zone's cycle or the change is lost
        for answered in [1, 2] {
            let (mut d, sim) = g733(baseline());
            d.controls().unwrap();
            let mut s = sim.lock().unwrap();
            s.mute_after = Some(s.log.len() + answered);
            drop(s);
            assert!(d.set("primary.effect", &Value::Index(1)).is_err());
            sim.lock().unwrap().mute_after = None;
            // tried again, as a restore does
            d.set("primary.effect", &Value::Index(1)).unwrap();
            assert_eq!(sim.lock().unwrap().effects, [3, 1], "{answered}");
            let c = d.controls().unwrap();
            let shown = (effect(&c, "logo"), effect(&c, "primary"));
            assert_eq!(shown, (Some(3), Some(1)), "{answered}");
        }
    }

    #[test]
    fn a_refused_cycle_for_the_other_zone_doesnt_keep_back_the_change() {
        let (mut d, sim) = g733(Sim {
            refused_zone: Some(ZONE_LOGO),
            ..baseline()
        });
        d.controls().unwrap();
        d.set("primary.effect", &Value::Index(1)).unwrap();
        assert_eq!(sim.lock().unwrap().effects[1], 1);
        let c = d.controls().unwrap();
        assert_eq!((effect(&c, "logo"), effect(&c, "primary")), (None, Some(1)));

        let e = d.set("logo.effect", &Value::Index(1)).unwrap_err();
        assert_eq!(
            e.to_string(),
            "the headset refused it (HID++ 2.0 error 0x02): check the setting and try again"
        );
        assert!(!is_refusal(&e) && !crate::restore::keep_going(&e));
    }

    #[test]
    fn zones_with_different_lights_both_stay_known() {
        // the live check of 2026-12-30: after a write both zones read back its effect ID, so
        // only the zone written last surely reads back what it was sent
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.take_reconnected();
        let (red, blue) = ([255, 0, 0], [0, 0, 255]);
        for (zone, rgb) in [("logo", red), ("primary", blue)] {
            d.set(&format!("{zone}.effect"), &Value::Index(1)).unwrap();
            d.set(&format!("{zone}.color"), &Value::Color(rgb)).unwrap();
        }
        let c = d.controls().unwrap();
        assert_eq!(find(&c, "logo.color"), &Kind::Color(Some(red)));
        assert_eq!(find(&c, "primary.color"), &Kind::Color(Some(blue)));
        // a start of the app that restores Bottom cycling and Top static
        d.set("logo.effect", &Value::Index(3)).unwrap();
        d.set("logo.period", &Value::Number(3.0)).unwrap();
        d.set("primary.effect", &Value::Index(1)).unwrap();
        d.set("primary.color", &Value::Color([255; 3])).unwrap();
        let c = d.controls().unwrap();
        assert_eq!(
            (effect(&c, "logo"), effect(&c, "primary")),
            (Some(3), Some(1))
        );
        assert_eq!(d.take_reconnected(), None);
        assert_eq!(sim.lock().unwrap().effects, [3, 1]);
    }

    #[test]
    fn each_zone_shows_and_keeps_its_own_effect() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.set("logo.effect", &Value::Index(3)).unwrap();
        d.set("primary.effect", &Value::Index(1)).unwrap();
        let c = d.controls().unwrap();
        assert_eq!(
            (effect(&c, "logo"), effect(&c, "primary")),
            (Some(3), Some(1))
        );
        // a parameter goes with its own zone's effect, not the last one written
        d.set("logo.period", &Value::Number(3.0)).unwrap();
        d.set("primary.color", &Value::Color([1, 2, 3])).unwrap();
        assert_eq!(sim.lock().unwrap().effects, [3, 1]);
        let writes = sim.lock().unwrap().writes().len();
        d.set("logo.color", &Value::Color([1, 2, 3])).unwrap();
        assert_eq!(
            sim.lock().unwrap().writes().len(),
            writes,
            "no colour under the cycle"
        );
        d.set("primary.effect", &Value::Index(0)).unwrap();
        let c = d.controls().unwrap();
        assert_eq!(
            (effect(&c, "logo"), effect(&c, "primary")),
            (Some(3), Some(0))
        );
    }

    /// The controls that say why the effect isn't known.
    fn helps(controls: &[Control]) -> Vec<&str> {
        let why = |c: &&Control| c.help.as_ref().is_some_and(|h| h.contains("can't report"));
        controls.iter().filter(why).map(|c| &*c.id).collect()
    }

    #[test]
    fn lights_something_else_wrote_are_unknown() {
        // written before the app started
        let red = echo(&set_zone_effect(
            ZONE_LOGO,
            &Effect::Static { rgb: [255, 0, 0] },
            false,
        ));
        let (mut d, sim) = g733(Sim {
            echo: [red; 2],
            ..baseline()
        });
        let c = d.controls().unwrap();
        assert_eq!((effect(&c, "logo"), effect(&c, "primary")), (None, None));
        assert_eq!(helps(&c), ["logo.effect"], "once is enough");
        assert!(d.set("logo.color", &Value::Color([1, 2, 3])).is_err());
        // and by another program while it runs
        d.set("logo.effect", &Value::Index(3)).unwrap();
        d.controls().unwrap();
        d.take_reconnected();
        sim.lock().unwrap().echo = [red; 2];
        assert_eq!(effect(&d.controls().unwrap(), "logo"), None);
        assert_eq!(d.take_reconnected(), None, "not a restart");
    }

    #[test]
    fn a_lone_timeout_keeps_the_lights_and_a_restart_behind_it_is_seen() {
        for cycle in [true, false] {
            let (mut d, sim) = g733(baseline());
            d.controls().unwrap();
            d.take_reconnected();
            custom_cycle(&mut d);
            if !cycle {
                d.set("primary.effect", &Value::Index(1)).unwrap();
            }
            time_out(&mut d, &sim);
            time_out(&mut d, &sim);
            let c = d.controls().unwrap();
            assert_eq!(d.take_reconnected(), None);
            assert_eq!(effect(&c, "logo"), Some(3));
            assert_eq!(effect(&c, "primary"), Some(if cycle { 3 } else { 1 }));
            time_out(&mut d, &sim);
            sim.lock().unwrap().reboot();
            d.controls().unwrap();
            assert_eq!(d.take_reconnected(), Some(Reconnect::Diverged));
        }
    }

    #[test]
    fn a_write_that_timed_out_but_landed_leaves_the_lights_unknown() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.take_reconnected();
        d.set("logo.effect", &Value::Index(1)).unwrap();
        d.controls().unwrap();
        // the read before the write is answered, the write isn't, though it took
        let mut s = sim.lock().unwrap();
        s.mute_after = Some(s.log.len() + 1);
        drop(s);
        assert!(d.set("logo.effect", &Value::Index(0)).is_err());
        let mut s = sim.lock().unwrap();
        s.mute_after = None;
        s.land(&set_zone_effect(ZONE_LOGO, &Effect::Off, false));
        drop(s);
        let c = d.controls().unwrap();
        assert_eq!(effect(&c, "logo"), None);
        assert_eq!(d.take_reconnected(), None);
    }

    #[test]
    fn a_landed_write_the_echo_cant_tell_from_the_last_leaves_its_zone_unknown() {
        // "All off" from Static: Top's Off lands, its reply is lost, and Bottom's Off just
        // before reads back the same bytes
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.take_reconnected();
        for zone in ["logo", "primary"] {
            d.set(&format!("{zone}.effect"), &Value::Index(1)).unwrap();
        }
        d.set("logo.effect", &Value::Index(0)).unwrap();
        let mut s = sim.lock().unwrap();
        s.mute_after = Some(s.log.len() + 1);
        drop(s);
        assert!(d.set("primary.effect", &Value::Index(0)).is_err());
        let mut s = sim.lock().unwrap();
        s.mute_after = None;
        s.land(&set_zone_effect(ZONE_PRIMARY, &Effect::Off, false));
        drop(s);
        let c = d.controls().unwrap();
        assert_eq!((effect(&c, "logo"), effect(&c, "primary")), (Some(0), None));
        assert_eq!(helps(&c), ["primary.effect"]);
        d.set("primary.effect", &Value::Index(0)).unwrap();
        assert!(helps(&d.controls().unwrap()).is_empty());
        assert_eq!(d.take_reconnected(), None);
    }

    #[test]
    fn a_parameter_without_a_known_effect_says_to_pick_one() {
        // lit by something else before the app started
        let off = echo(&set_zone_effect(ZONE_LOGO, &Effect::Off, false));
        let (mut d, sim) = g733(Sim {
            echo: [off; 2],
            ..baseline()
        });
        d.controls().unwrap();
        let e = d.set("primary.period", &Value::Number(3.0)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "a restore goes on");
        assert!(e.to_string().starts_with("pick the Top LEDs effect"), "{e}");
        assert!(is_refusal(&e), "nothing was sent for it");
        assert!(sim.lock().unwrap().writes().is_empty());
    }

    /// #715: a headset that is switched off is no device error.
    #[test]
    fn a_change_while_the_headset_is_off_is_refused() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        sim.lock().unwrap().off = true;
        let refused = |d: &mut G733<Link>, control: &str, value| {
            let e = d.set(control, &value).unwrap_err();
            assert!(is_refusal(&e), "{control}: {e}");
            assert_eq!(e.kind(), io::ErrorKind::Other, "a restore stops");
            assert_eq!(e.to_string(), "the headset is off or out of range");
        };
        refused(&mut d, "logo.period", Value::Number(3.0));
        refused(&mut d, "sidetone", Value::Number(10.0));
        refused(&mut d, "logo.effect", Value::Index(1));
        d.controls().unwrap(); // the page knows by now
        refused(&mut d, "logo.effect", Value::Index(1));
        assert_eq!(sim.lock().unwrap().echo, baseline().echo, "nothing landed");
    }

    #[test]
    fn an_unreadable_echo_forgets_the_lights_after_a_timeout() {
        let (mut d, sim) = g733(Sim {
            ext_caps: 0x0002,
            ..baseline()
        });
        d.controls().unwrap();
        d.set("logo.effect", &Value::Index(1)).unwrap();
        assert_eq!(effect(&d.controls().unwrap(), "logo"), Some(1));
        time_out(&mut d, &sim);
        // a write after it is known again
        d.set("primary.effect", &Value::Index(1)).unwrap();
        let c = d.controls().unwrap();
        assert_eq!((effect(&c, "logo"), effect(&c, "primary")), (None, Some(1)));
    }

    #[test]
    fn a_restart_before_a_write_isnt_hidden_by_it() {
        // the write is the first to reach the headset after the restart (#290)
        for (control, value, ok) in [
            ("logo.effect", Value::Index(1), true),
            // no longer the static zone the page showed
            ("primary.color", Value::Color([1, 2, 3]), false),
        ] {
            let (mut d, sim) = g733(baseline());
            d.controls().unwrap();
            d.take_reconnected();
            d.set("logo.effect", &Value::Index(1)).unwrap();
            d.set("primary.effect", &Value::Index(1)).unwrap();
            d.controls().unwrap();
            sim.lock().unwrap().reboot();
            assert_eq!(d.set(control, &value).is_ok(), ok);
            let c = d.controls().unwrap();
            assert_eq!(d.take_reconnected(), Some(Reconnect::Diverged));
            assert_ne!(effect(&c, "primary"), Some(1), "forgotten by the restart");
        }
    }

    #[test]
    fn a_reboot_from_a_custom_colour_cycle_is_seen_every_time() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.take_reconnected();
        for _ in 0..3 {
            custom_cycle(&mut d);
            assert_eq!(d.take_reconnected(), None, "its own cycle");
            sim.lock().unwrap().reboot();
            d.controls().unwrap();
            assert_eq!(d.take_reconnected(), Some(Reconnect::Diverged));
            d.controls().unwrap();
            assert_eq!(d.take_reconnected(), None, "once");
        }
    }

    #[test]
    fn a_quick_power_cycle_after_a_lone_timeout_is_seen() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.take_reconnected();
        d.set("logo.effect", &Value::Index(1)).unwrap();
        d.set("primary.effect", &Value::Index(1)).unwrap();
        // a lone timeout, then clean reads of the app's own lights: nothing happened
        let mut s = sim.lock().unwrap();
        s.mute_after = Some(s.log.len());
        drop(s);
        assert!(d.controls().is_err());
        sim.lock().unwrap().mute_after = None;
        d.controls().unwrap();
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), None);
        // switched off and on between two reads: the factory cycle, once
        sim.lock().unwrap().reboot();
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), Some(Reconnect::Diverged));
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), None, "once");
    }

    #[test]
    fn a_battery_event_after_a_reboot_the_cycle_check_saw_is_no_power_on() {
        let (mut d, sim, reports) = watched(baseline());
        let mut watch = d.watcher().unwrap();
        d.controls().unwrap();
        d.take_reconnected();
        d.set("primary.effect", &Value::Index(1)).unwrap();
        // rebooted unseen: the cycle check sees it, and forgets the lights
        sim.lock().unwrap().reboot();
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), Some(Reconnect::Diverged));
        // unknown lights, but no lost link: a battery update is just that
        reports.send(event(&[0x0E, 0xF3, 0x03])).unwrap();
        watch().unwrap();
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), None);
    }

    #[test]
    fn a_battery_event_with_known_lights_is_no_reconnect() {
        let (mut d, _, reports) = watched(baseline());
        let mut watch = d.watcher().unwrap();
        d.controls().unwrap();
        d.take_reconnected();
        d.set("primary.effect", &Value::Index(1)).unwrap();
        // a battery update, captured while charging
        reports.send(event(&[0x0E, 0xF3, 0x03])).unwrap();
        watch().unwrap();
        d.controls().unwrap();
        assert_eq!(d.take_reconnected(), None);
    }

    #[test]
    fn a_power_on_event_restores_once_through_the_worker() {
        use crate::worker::{self, Command, Update};
        let _config = CONFIG.lock().unwrap_or_else(|e| e.into_inner());
        let (d, sim, reports) = watched(baseline());
        let id = d.id();
        let (tx, rx) = std::sync::mpsc::channel();
        let (utx, updates) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            worker::run(vec![Box::new(d)], rx, move |u| utx.send(u).unwrap())
        });
        let next = || {
            updates
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
        };
        let set = |control: &str, value| Command::Set {
            device: id.clone(),
            control: control.into(),
            value,
            seen: 0,
        };
        assert!(matches!(next(), Update::Devices(_)), "detection");
        assert!(
            matches!(next(), Update::Device(_)),
            "the startup read (#226)"
        );
        tx.send(set("primary.effect", Value::Index(1))).unwrap();
        tx.send(set(crate::restore::TOGGLE, Value::Bool(true)))
            .unwrap();
        for _ in 0..2 {
            assert!(matches!(next(), Update::Device(_)));
        }
        {
            // switched off and on between two reads: the factory cycle, and its event
            let mut s = sim.lock().unwrap();
            s.reboot();
            s.log.clear();
        }
        reports.send(event(&[0x0F, 0x59, 0x01])).unwrap();
        let Update::Pushed(d) = next() else {
            panic!("a pushed read")
        };
        assert_eq!(d.seq, 2);
        let Update::Device(d) = next() else {
            panic!("the restore")
        };
        assert_eq!(d.seq, 2);
        tx.send(Command::Refresh).unwrap();
        assert!(matches!(next(), Update::Devices(_)));
        drop(tx);
        worker.join().unwrap();
        let s = sim.lock().unwrap();
        let writes = s.writes();
        let restored = writes.iter().filter(|(_, _, p)| p[0] == 1).count();
        assert_eq!(restored, 1, "one restore: {writes:?}");
        assert_eq!(s.effects, [3, 1], "back to Static, the other one as it was");
        crate::config::save_in(crate::config::SETTINGS, &id, &Default::default()).unwrap();
    }

    #[test]
    fn only_allowed_functions_are_sent() {
        let (mut d, sim) = g733(baseline());
        d.controls().unwrap();
        d.set("logo.effect", &Value::Index(1)).unwrap();
        d.set("sidetone", &Value::Number(1.0)).unwrap();
        d.set("auto_off", &Value::Index(1)).unwrap();
        d.controls().unwrap();
        let allowed = |f: u16, func: u8| match f {
            0x0000 => func == 0,
            0x0003 => func == 1,
            0x8070 => matches!(func, 0 | 1 | 2 | 3 | 0xE),
            0x8310 => func <= 2,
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
/// `read_controls` only reads; the round trip writes only with
/// `RGBGUI_LIVE_WRITE=devices::g733::live::sidetone_and_auto_off_round_trip`.
/// Check first that no other tool talks to it (`pgrep -a openrgb`).
#[cfg(test)]
mod live {
    use super::*;

    fn raw() -> Hidpp<std::fs::File> {
        Hidpp::new(open(), hidpp::DEVICE_INDEX_WIRED)
    }

    fn open() -> std::fs::File {
        let node = hidraw::find(VID, PID)
            .into_iter()
            .find(|n| {
                n.report_descriptor()
                    .is_ok_and(|d| d.windows(3).any(|w| w == [0x06, 0x43, 0xFF]))
            })
            .expect("G733 connected");
        let file = hidpp::open_hidraw(&node.dev).unwrap();
        hidraw::verify(&file, &node).unwrap();
        file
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

    /// Read-only: the battery reply, then each zone's raw getZoneEffect reply (#213: the
    /// factory cycle reads back zero parameters, an effect the app wrote its own).
    #[test]
    #[ignore]
    fn zone_effects_raw() {
        let mut h = raw();
        println!(
            "1F20 fn0: {:02x?}",
            h.call(feature::ADC_MEASUREMENT, func::ADC_GET, &[])
        );
        for zone in [ZONE_LOGO, ZONE_PRIMARY] {
            let reply = h.call(
                feature::COLOR_LED_EFFECTS,
                func::LED_GET_ZONE_EFFECT,
                &[zone],
            );
            println!("8070 fnE zone {zone}: {reply:02x?}");
        }
    }

    /// Read-only: the real node gives a watcher (its read-only handle opens and verifies).
    #[test]
    #[ignore]
    fn the_watcher_opens_on_the_real_node() {
        let mut devices = probe().unwrap();
        assert!(devices[0].watcher().is_some());
    }

    /// Read-only: prints every input report for `G733_LISTEN_SECS` (default 60), with what
    /// `decode_notification` makes of it, while someone switches the headset off and on.
    /// Raw, so an off signal of an unexpected shape shows too. Sends only the 1F20 lookup.
    #[test]
    #[ignore]
    fn listen_for_events() {
        let secs = std::env::var("G733_LISTEN_SECS").map_or(60, |s| s.parse().unwrap());
        let mut h = raw();
        let adc = h.feature_index(feature::ADC_MEASUREMENT).unwrap();
        println!("1F20 at index {adc:?}; listening {secs} s");
        let mut file = open();
        let start = std::time::Instant::now();
        let mut buf = [0u8; 64];
        while start.elapsed().as_secs() < secs {
            match file.read(&mut buf) {
                Ok(len) if len > 0 => {
                    let r = &buf[..len];
                    let what = match hidpp::decode_notification(r, hidpp::DEVICE_INDEX_WIRED) {
                        Some(n) if Some(n.feature_index) == adc && n.event == 0 => {
                            format!("1F20 event {:?}", parse_battery(&n.params))
                        }
                        Some(n) => format!("notification {n:02x?}"),
                        None => "not a notification".into(),
                    };
                    println!("{:7.2} {r:02x?} -> {what}", start.elapsed().as_secs_f32());
                }
                _ => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
    }

    /// Writes sidetone and auto-off, reads them back, and restores what was there.
    /// Writes only when `RGBGUI_LIVE_WRITE` names this test, so a bare `--ignored` run stays read-only.
    #[test]
    #[ignore]
    fn sidetone_and_auto_off_round_trip() {
        if !crate::devices::live_write_opt_in(
            "devices::g733::live::sidetone_and_auto_off_round_trip",
        ) {
            return;
        }
        let mut h = raw();
        for (feature, get, set, test) in [
            (
                feature::SIDETONE,
                func::SIDETONE_GET,
                func::SIDETONE_SET,
                20,
            ),
            (
                feature::ADC_MEASUREMENT,
                func::AUTO_OFF_GET,
                func::AUTO_OFF_SET,
                15,
            ),
        ] {
            let before = h.call(feature, get, &[]).unwrap()[0];
            // every step runs before any assert, so the restore happens even if one fails
            let wrote = h.call(feature, set, &[test]).map(drop);
            let back = h.call(feature, get, &[]).map(|p| p[0]);
            let restore = h.call(feature, set, &[before]).map(drop);
            let restored = h.call(feature, get, &[]).map(|p| p[0]);
            println!(
                "{feature:04X}: {before} -> write {test} {wrote:?}, read {back:?}, restore {restore:?}, now {restored:?}"
            );
            assert!(wrote.is_ok() && restore.is_ok());
            assert_eq!((back.ok(), restored.ok()), (Some(test), Some(before)));
        }
    }

    /// setZoneEffect parameters for `zone_readback`, spelled out for the byte check: bottom
    /// red, top blue, bottom off, bottom red again. All p12 = 0 (RAM).
    const READBACK_WRITES: [[u8; 13]; 4] = [
        [0, 1, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        [1, 1, 0, 0, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0],
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        [0, 1, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    ];
    /// Both zones back to Static white.
    const READBACK_RESTORE: [[u8; 13]; 2] = [
        [0, 1, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0],
        [1, 1, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0],
    ];

    /// No hardware: the bytes above are what the driver sends for the same effects.
    #[test]
    fn zone_readback_sends_the_drivers_frames() {
        let frame = |zone, rgb| set_zone_effect(zone, &Effect::Static { rgb }, false);
        let (red, blue, white) = ([0xFF, 0, 0], [0, 0, 0xFF], [0xFF; 3]);
        assert_eq!(
            READBACK_WRITES,
            [
                frame(ZONE_LOGO, red),
                frame(ZONE_PRIMARY, blue),
                set_zone_effect(ZONE_LOGO, &Effect::Off, false),
                frame(ZONE_LOGO, red)
            ]
        );
        assert_eq!(
            READBACK_RESTORE,
            [frame(ZONE_LOGO, white), frame(ZONE_PRIMARY, white)]
        );
    }

    /// Whose effect getZoneEffect returns (#290): writes one zone at a time and reads both
    /// after each write, in both orders, so a reply that follows the last read shows too.
    /// Holds 15 s with the bottom LEDs red and the top blue, for a look, then sets both to
    /// Static white even if a write failed. Never writes unless both zones read first.
    #[test]
    #[ignore]
    fn zone_readback() {
        if !crate::devices::live_write_opt_in("devices::g733::live::zone_readback") {
            return;
        }
        let mut h = raw();
        let get = |h: &mut Hidpp<std::fs::File>, zone: u8| {
            let r = h.call(
                feature::COLOR_LED_EFFECTS,
                func::LED_GET_ZONE_EFFECT,
                &[zone],
            );
            println!("  read zone {zone}: {r:02x?}");
            r
        };
        let set = |h: &mut Hidpp<std::fs::File>, p: &[u8; 13]| {
            let r = h.call(feature::COLOR_LED_EFFECTS, func::LED_SET_ZONE_EFFECT, p);
            println!("write {p:02x?} -> {r:02x?}");
            r
        };
        println!("before:");
        for zone in [ZONE_LOGO, ZONE_PRIMARY] {
            get(&mut h, zone).expect("both zones read before any write");
        }
        let wrote = READBACK_WRITES.iter().try_for_each(|p| {
            set(&mut h, p)?;
            for zone in [ZONE_LOGO, ZONE_PRIMARY, ZONE_PRIMARY, ZONE_LOGO] {
                get(&mut h, zone)?;
            }
            Ok::<_, hidpp::Error>(())
        });
        if wrote.is_ok() {
            println!("look now, 15 s: bottom LEDs red, top LEDs blue?");
            std::thread::sleep(std::time::Duration::from_secs(15));
        }
        // both are tried before any assert, so one failure doesn't leave the other unrestored
        let restored = READBACK_RESTORE.map(|p| set(&mut h, &p).map(drop));
        for zone in [ZONE_LOGO, ZONE_PRIMARY] {
            let _ = get(&mut h, zone);
        }
        assert!(wrote.is_ok(), "{wrote:?}");
        assert!(restored.iter().all(|r| r.is_ok()), "{restored:?}");
    }

    /// One step of the #38 visual check, chosen with `G733_LIGHT_STEP` = red, blue, off or restore.
    /// Writes with p12 = 0 and reads each zone's effect back with fnE.
    /// `q2` settles dossier Q2 unasked: the logo gets breathing addressed by its ID (0x0A).
    /// INVALID_ARGUMENT means the byte is the effect index; acceptance means the ID, and the
    /// logo is restored to the colour cycle at once.
    #[test]
    #[ignore]
    fn lighting_step() {
        if !crate::devices::live_write_opt_in("devices::g733::live::lighting_step") {
            return;
        }
        let red = Effect::Static { rgb: [0xFF, 0, 0] };
        let blue = Effect::Static { rgb: [0, 0, 0xFF] };
        // shortcut: 5 s at 100% stands in for the factory cycle, which can't be read back (#38)
        let cycle = Effect::Cycle {
            period_ms: 5000,
            intensity: 100,
        };
        let step = std::env::var("G733_LIGHT_STEP").unwrap_or_default();
        if step == "q2" {
            let mut h = raw();
            let breathing = Effect::Breathing {
                rgb: [0, 0, 0xFF],
                period_ms: 4000,
                intensity: 100,
            };
            let mut p = set_zone_effect(ZONE_LOGO, &breathing, false);
            p[1] = 0x0A;
            let r = h.call(feature::COLOR_LED_EFFECTS, func::LED_SET_ZONE_EFFECT, &p);
            println!("q2: setZoneEffect {p:02x?} -> {r:?}");
            if r.is_ok() {
                let e = h.call(
                    feature::COLOR_LED_EFFECTS,
                    func::LED_GET_ZONE_EFFECT,
                    &[ZONE_LOGO],
                );
                println!("q2: accepted (ID semantics); getZoneEffect {e:02x?}; restoring");
                let back = set_zone_effect(ZONE_LOGO, &cycle, false);
                h.call(feature::COLOR_LED_EFFECTS, func::LED_SET_ZONE_EFFECT, &back)
                    .unwrap();
            }
            let now = h
                .call(
                    feature::COLOR_LED_EFFECTS,
                    func::LED_GET_ZONE_EFFECT,
                    &[ZONE_LOGO],
                )
                .unwrap();
            println!("q2: logo now {:02x?}", &now[..2]);
            assert_eq!(echo(&now)[0], 3, "logo back on the cycle");
            return;
        }
        let writes: &[(u8, Effect)] = match step.as_str() {
            "red" => &[(ZONE_LOGO, red)],
            "blue" => &[(ZONE_PRIMARY, blue)],
            "off" => &[(ZONE_LOGO, Effect::Off), (ZONE_PRIMARY, Effect::Off)],
            "restore" => &[(ZONE_LOGO, cycle), (ZONE_PRIMARY, cycle)],
            _ => panic!("set G733_LIGHT_STEP to red, blue, off, restore or q2"),
        };
        let mut h = raw();
        for (zone, effect) in writes {
            let p = set_zone_effect(*zone, effect, false);
            let r = h.call(feature::COLOR_LED_EFFECTS, func::LED_SET_ZONE_EFFECT, &p);
            println!("zone {zone}: setZoneEffect {p:02x?} -> {r:?}");
            r.unwrap();
        }
        for zone in [ZONE_LOGO, ZONE_PRIMARY] {
            let p = h
                .call(
                    feature::COLOR_LED_EFFECTS,
                    func::LED_GET_ZONE_EFFECT,
                    &[zone],
                )
                .unwrap();
            println!(
                "zone {zone}: getZoneEffect {:02x?} -> effect ID {}",
                &p[..2],
                echo(&p)[0]
            );
        }
    }
}
