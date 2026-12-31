//! Gigabyte GeForce RTX 4060 Ti Gaming OC 16G (PCI subsystem 1458:4112).
//!
//! RGB Fusion GPU controller at I2C 0x71 on the card's "NVIDIA i2c adapter 1".
//! Framing follows Gigabyte Control Center's own captures on this card
//! (OpenRGB issue #4047): every command is one 4-byte plain I2C write;
//! identify is an 8-byte write followed by a 4-byte read.
//! Nothing but the identify reply can be read back, so every control starts unknown.

use crate::model::{
    Control, Device, DeviceKind, Kind, Scene, ScenePlan, Value, after_write, apply as apply_value,
    refusal,
};
use crate::resume;
use crate::transport::i2c::{self, Adapter, I2c};
use std::io;
use std::time::Duration;

pub const PCI_DEVICE: (u16, u16) = (0x10de, 0x2805);
pub const SUBSYSTEM: (u16, u16) = (0x1458, 0x4112);
/// The card's PCI address follows, for example `1:00.0`; it depends on the PC and the slot.
const ADAPTER_PREFIX: &str = "NVIDIA i2c adapter 1 at ";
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
    if reply[0] != 0xAB || !matches!(reply[1], 0x10 | 0x11 | 0x12 | 0x14) {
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

/// The frames for one change: prepare, mode, then colour. Per the #7 verifier's read of
/// GCC, a colour frame stops a hardware cycle, so Cycle gets none.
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
    Ok(find_adapter()?
        .map(|adapter| Box::new(Gpu::new(adapter, open_i2c)) as Box<dyn Device>)
        .into_iter()
        .collect())
}

fn find_adapter() -> io::Result<Option<Adapter>> {
    let mut found: Vec<_> = i2c::adapters().into_iter().filter(is_our_adapter).collect();
    if found.len() > 1 {
        return Err(io::Error::other(
            "this PC has more than one of this graphics card, so RGB GUI controls none of them",
        ));
    }
    Ok(found.pop())
}

fn is_our_adapter(a: &Adapter) -> bool {
    a.name.starts_with(ADAPTER_PREFIX)
        && a.pci.is_some_and(|p| {
            (p.vendor, p.device) == PCI_DEVICE
                && (p.subsystem_vendor, p.subsystem_device) == SUBSYSTEM
        })
}

/// Plain I2C read and write: the only two operations this controller gets.
pub trait Bus: Send {
    fn write(&self, data: &[u8]) -> io::Result<()>;
    fn read(&self, buf: &mut [u8]) -> io::Result<()>;
}

impl Bus for I2c {
    fn write(&self, data: &[u8]) -> io::Result<()> {
        I2c::write(self, data)
    }
    fn read(&self, buf: &mut [u8]) -> io::Result<()> {
        I2c::read(self, buf)
    }
}

type Open = fn(&Adapter) -> io::Result<Box<dyn Bus>>;

/// Re-checks the adapter in sysfs right before opening: bus numbers move between boots.
fn open_i2c(adapter: &Adapter) -> io::Result<Box<dyn Bus>> {
    match find_adapter()? {
        Some(now) if now.dev == adapter.dev => Ok(Box::new(I2c::open(&now, ADDRESS)?)),
        _ => Err(io::Error::other(
            "the graphics card has moved since RGB GUI started; restart RGB GUI",
        )),
    }
}

/// Sends the identify command and checks the reply against the reference card.
pub fn identify(bus: &dyn Bus) -> io::Result<Identity> {
    bus.write(&IDENTIFY)?;
    let mut reply = [0; 4];
    bus.read(&mut reply)?;
    let id = parse_identify(reply).map_err(|_| {
        io::Error::other(format!(
            "the card's light controller gave an unexpected answer ({reply:02x?})"
        ))
    })?;
    if id != REFERENCE {
        // An exact match on purpose. This card gave this reply (2026-12-22, #7), and the commands
        // were only ever tried on it. GCC takes more: byte 3 in {03, 06, 0F}, firmware 1.0 only.
        return Err(io::Error::other(format!(
            "RGB GUI doesn't know the firmware of this card's light controller ({:02x?}), so it changes nothing",
            id.0
        )));
    }
    Ok(id)
}

struct Gpu {
    adapter: Adapter,
    open: Open,
    bus: Option<Box<dyn Bus>>,
    firmware: Option<Identity>,
    /// What we last wrote in full; the device can't report it.
    state: Vec<Control>,
    /// The last change failed, so the card may show only part of it: Save would keep that for
    /// good (#336). Cleared by a change that was written in full.
    change_failed: bool,
    /// How long the PC had slept when a change was last written in full. A sleep since then may
    /// have brought back the card's saved lighting, which Save would store again (#431).
    slept: Option<Duration>,
    /// Whether the last look sent is the saved one; None before the first change or save.
    saved: Option<bool>,
    /// The last look written in full, as its frames; empty before the first.
    sent: Vec<[u8; 4]>,
    /// The look in the card's memory, as `sent` had it at the last Save. Empty when unknown: also
    /// after a failed change, which may have left a colour that equal frames don't send again.
    stored: Vec<[u8; 4]>,
    /// `resume::asleep`, except in tests.
    asleep: fn() -> Duration,
}

/// The group of the save button, so that the reason why it's off stands right above it.
const CARD: &str = "Card";
const SAVE_OFF: &str = "saving is off, because the last change may be only partly on the card. Change the lighting again first";
const SAVE_OFF_SLEPT: &str = "saving is off, because the card may have lost the last change while the PC slept. Change the lighting again first";

/// Values used for fields still unknown when a write needs them; they become known.
/// Colour has none: while it is unknown the colour write is skipped and the card keeps its own.
/// Speed 6 is what GCC sends with Static.
const DEFAULTS: [(&str, Value); 3] = [
    ("mode", Value::Index(0)),
    ("speed", Value::Number(6.0)),
    ("brightness", Value::Number(BRIGHTNESS_MAX as f32)),
];

fn initial_state() -> Vec<Control> {
    let slider = |max: f32| Kind::Slider {
        value: f32::NAN,
        min: 0.0,
        max,
        step: 1.0,
        unit: String::new(),
    };
    vec![
        Control::new(
            "mode",
            "Effect",
            Kind::Choice {
                options: MODES.iter().map(|m| m.to_string()).collect(),
                index: None,
            },
        )
        .help(
            "The card can't report its lighting: \"\u{2014}\" means not known. Your first change also \
             sets Static and full brightness, unless you choose those yourself. If the logo stays \
             dark, choose a colour.",
        ),
        Control::new("color", "Colour", Kind::Color(None)),
        Control::new("speed", "Speed", slider(SPEED_MAX as f32)),
        Control::new("brightness", "Brightness", slider(BRIGHTNESS_MAX as f32)),
        Control::new("raw_color", "Raw colour", Kind::Toggle(Some(false))).help(
            "Off, colours are dimmed to 60\u{a0}% or less, as in Gigabyte Control Center. On, they're \
             sent exactly as chosen, so they're brighter.",
        ),
        Control::new("save", "Save to card", Kind::Action)
            .group(CARD)
            .help("Keeps the lighting through a power-off. Changes you don't save are gone after one, and \
                 the card shows what was saved last."),
    ]
}

impl Gpu {
    fn new(adapter: Adapter, open: Open) -> Self {
        Self {
            adapter,
            open,
            bus: None,
            firmware: None,
            state: initial_state(),
            change_failed: false,
            slept: None,
            saved: None,
            sent: vec![],
            stored: vec![],
            asleep: resume::asleep,
        }
    }

    fn save_off(&self) -> Option<&'static str> {
        let slept = self.slept.is_some_and(|s| resume::woke(s, (self.asleep)()));
        match self.change_failed {
            true => Some(SAVE_OFF),
            false => slept.then_some(SAVE_OFF_SLEPT),
        }
    }

    fn bus(&mut self) -> io::Result<&dyn Bus> {
        if self.bus.is_none() {
            let bus = (self.open)(&self.adapter)?;
            self.firmware = Some(identify(bus.as_ref())?); // or the next change asks again
            self.bus = Some(bus);
        }
        Ok(self.bus.as_deref().expect("just opened"))
    }

    fn write_all(&mut self, frames: &[[u8; 4]]) -> io::Result<()> {
        let bus = self.bus()?;
        let result = frames.iter().try_for_each(|f| bus.write(f));
        if result.is_err() {
            // The page keeps the last look written in full, and every change sends a whole one.
            self.bus = None;
        }
        result
    }
}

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

/// `frames` for comparing two looks: without the speed that Static and Cycle send but don't use.
fn look(frames: &[[u8; 4]]) -> Vec<[u8; 4]> {
    let unused = [Mode::Static as u8, Mode::ColorCycle as u8];
    let speedless = |&f: &[u8; 4]| match f {
        [0x88, mode, _, bright] if unused.contains(&mode) => [0x88, mode, 0, bright],
        _ => f,
    };
    frames.iter().map(speedless).collect()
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
        format!("gigabyte_rtx4060ti:{}", self.adapter.name)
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
            // Cycle ignores speed on this card: 0 and 9 looked the same in the #26 sitting.
            // Unknown: the first change makes it Static, and the slider would vanish while in use.
            ("speed", None | Some(0 | 4)) | ("brightness", Some(1)) => false,
            _ => true,
        };
        let fw = self
            .firmware
            .map_or("Unknown until first change".into(), firmware);
        let mut list: Vec<_> = self.state.iter().filter(shown).cloned().collect();
        if let Some(at) = list.iter().position(|c| c.id == "save") {
            let off = self.save_off();
            list[at] = list[at].clone().unavailable(off);
            // above the button, so that it's in sight with it (#914)
            let status = match self.saved.filter(|_| off.is_none()) {
                None => "Not known",
                Some(false) => "Not saved",
                Some(true) => "Saved",
            };
            let status = Control::new("status", "Status", Kind::Readout(status.into()));
            list.insert(at, status.group(CARD));
        }
        list.push(Control::new("firmware", "Controller firmware", Kind::Readout(fw)).group(CARD));
        Ok(list)
    }

    fn scene(&self, scene: &Scene) -> ScenePlan {
        scene_plan(scene)
    }

    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        let mut next = self.state.clone();
        apply_value(&mut next, control, value)?; // validates, including Trigger for save
        if control == "save" {
            // a press can already be queued when the change before it fails
            return match self.save_off() {
                Some(why) => Err(refusal(io::ErrorKind::Other, why)),
                None => {
                    self.stored.clear();
                    self.write_all(&[SAVE])?;
                    // after a sleep just before the write, the card stored what it woke up with
                    if self.save_off().is_none() {
                        self.stored.clone_from(&self.sent);
                    }
                    self.saved = Some(true);
                    Ok(())
                }
            };
        }
        // Raw colour is host-only: resend only when it changes what the card shows.
        let shows_colour = mode_of(&next).is_some_and(|m| m != OFF && MODE_VALUES[m].uses_color());
        let resend = control != "raw_color" || (shows_colour && !is_unknown(kind(&next, "color")));
        if resend {
            let frames = commands(&next)?;
            // before the first frame: a sleep between two of them counts too
            let slept = (self.asleep)();
            self.bus()?; // a failure here sent no frame, so Save stays as it was
            self.saved = Some(false);
            let stored = std::mem::take(&mut self.stored);
            let written = self.write_all(&frames);
            self.change_failed = written.is_err();
            written?;
            self.slept = Some(slept);
            self.saved = Some(look(&frames) == look(&stored));
            self.stored = stored;
            self.sent = frames;
            if mode_of(&next) == Some(OFF) {
                // Off is Static + black: the card's colour now, but one the user chose is kept
                // for the next effect, which sends it again.
                if is_unknown(kind(&next, "color")) {
                    let black = Value::Color([0, 0, 0]);
                    apply_value(&mut next, "color", &black).map_err(after_write)?;
                }
            } else {
                fill_defaults(&mut next);
            }
        }
        self.state = next;
        Ok(())
    }
}

/// A scene on the logo, its one zone: full brightness first (a scene is meant to be seen, as on
/// the RAM; Pulse always sends it), then the effect, then its colour through the usual scaling.
/// Only effects verified on the card (#26); never Save to card, so a full
/// power-off loses the scene and brings back the card's saved lighting (cold boot, #26).
fn scene_plan(scene: &Scene) -> ScenePlan {
    let bright = (
        "brightness".to_string(),
        Value::Number(BRIGHTNESS_MAX as f32),
    );
    let mode = |m: usize| ("mode".to_string(), Value::Index(m));
    let color = |c| ("color".to_string(), Value::Color(c));
    match *scene {
        Scene::Off => ScenePlan::exact(vec![mode(OFF)]),
        Scene::Static(c) => ScenePlan::exact(vec![bright, mode(0), color(c)]),
        Scene::Rainbow => ScenePlan::close(
            vec![bright, mode(4)],
            "as the card's own colour cycle, where red shows only briefly",
        ),
        Scene::TwoColour(a, _) => ScenePlan::close(
            vec![mode(1), color(a)],
            "the card has one zone and no two-colour effect: the logo pulses in the first colour",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::apply as set;
    use crate::transport::i2c::PciId;

    const ADAPTER_NAME: &str = "NVIDIA i2c adapter 1 at 1:00.0";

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

    use std::cell::RefCell;

    #[derive(Default)]
    struct Fake {
        log: Vec<Vec<u8>>,
        reply: [u8; 4],
        /// Fail the write with this index (0-based, counting every write).
        fail_at: Option<usize>,
        opens: usize,
    }

    thread_local! {
        static FAKE: RefCell<Fake> = RefCell::new(Fake { reply: [0xAB, 0x10, 0x52, 0x03], ..Default::default() });
    }

    struct FakeBus;

    impl Bus for FakeBus {
        fn write(&self, data: &[u8]) -> io::Result<()> {
            FAKE.with_borrow_mut(|f| {
                if f.fail_at == Some(f.log.len()) {
                    f.fail_at = None;
                    return Err(io::Error::other("EIO"));
                }
                f.log.push(data.to_vec());
                Ok(())
            })
        }
        fn read(&self, buf: &mut [u8]) -> io::Result<()> {
            FAKE.with_borrow(|f| buf.copy_from_slice(&f.reply));
            Ok(())
        }
    }

    fn fake_open(_: &Adapter) -> io::Result<Box<dyn Bus>> {
        FAKE.with_borrow_mut(|f| f.opens += 1);
        Ok(Box::new(FakeBus))
    }

    fn take_log() -> Vec<Vec<u8>> {
        FAKE.with_borrow_mut(|f| std::mem::take(&mut f.log))
    }

    fn gpu() -> Gpu {
        Gpu::new(adapter(ADAPTER_NAME, SUBSYSTEM), fake_open)
    }

    #[test]
    fn scene_plans_use_verified_effects_and_never_save() {
        assert_eq!(MODES[1], "Pulse");
        assert_eq!(MODES[4], "Cycle");
        let red = [0xFF, 0, 0];
        assert_eq!(
            scene_plan(&Scene::Off).changes,
            [("mode".into(), Value::Index(OFF))]
        );
        assert_eq!(scene_plan(&Scene::Off).fit, crate::model::Fit::Exact);
        let bright = ("brightness".to_string(), Value::Number(99.0));
        assert_eq!(
            scene_plan(&Scene::Static(red)).changes,
            [
                bright.clone(),
                ("mode".into(), Value::Index(0)),
                ("color".into(), Value::Color(red))
            ]
        );
        assert_eq!(
            scene_plan(&Scene::Static(red)).fit,
            crate::model::Fit::Exact
        );
        assert_eq!(
            scene_plan(&Scene::Rainbow).changes,
            [bright, ("mode".into(), Value::Index(4))]
        );
        let two = scene_plan(&Scene::TwoColour(red, [0, 0, 0xFF]));
        assert_eq!(
            two.changes,
            [
                ("mode".into(), Value::Index(1)),
                ("color".into(), Value::Color(red))
            ]
        );
        for s in [Scene::Rainbow, Scene::TwoColour(red, red)] {
            assert!(matches!(scene_plan(&s).fit, crate::model::Fit::Close(_)));
        }
        let all = [
            Scene::Off,
            Scene::Static(red),
            Scene::Rainbow,
            Scene::TwoColour(red, red),
        ];
        assert!(all.iter().all(|s| scene_plan(s).cost.is_zero()));
        assert!(
            all.iter()
                .flat_map(|s| scene_plan(s).changes)
                .all(|(id, _)| id != "save" && id != "raw_color")
        );
    }

    #[test]
    fn scenes_send_only_the_sittings_frames() {
        let mut g = gpu();
        take_log();
        let mut run = |scene: Scene| {
            for (id, v) in scene_plan(&scene).changes {
                g.set(&id, &v).unwrap();
            }
            take_log()
        };
        let f = |v: &[[u8; 4]]| v.iter().map(|f| f.to_vec()).collect::<Vec<_>>();
        let id = IDENTIFY.to_vec();
        let static_red = f(&[PREPARE, [0x88, 0x01, 0x06, 0x63], [0x40, 0x99, 0, 0]]);
        // brightness, then mode, while the colour is still unknown: no colour frame
        let mut want = vec![id];
        want.extend(f(&[
            PREPARE,
            [0x88, 0x01, 0x06, 0x63],
            PREPARE,
            [0x88, 0x01, 0x06, 0x63],
        ]));
        want.extend(static_red.clone());
        assert_eq!(run(Scene::Static([0xFF, 0, 0])), want);
        assert_eq!(
            run(Scene::Rainbow),
            [static_red, f(&[PREPARE, [0x88, 0x10, 0x06, 0x63]])].concat()
        );
        let pulse_red = f(&[PREPARE, [0x88, 0x02, 0x06, 0x63], [0x40, 0x99, 0, 0]]);
        assert_eq!(
            run(Scene::TwoColour([0xFF, 0, 0], [0, 0, 0xFF])),
            [pulse_red.clone(), pulse_red].concat()
        );
        assert_eq!(
            run(Scene::Off),
            f(&[PREPARE, [0x88, 0x01, 0x06, 0x63], [0x40, 0, 0, 0]])
        );
    }

    #[test]
    fn set_identifies_once_before_the_first_write() {
        let mut g = gpu();
        g.set("color", &Value::Color([0xFF, 0, 0])).unwrap();
        g.set("brightness", &Value::Number(50.0)).unwrap();
        assert_eq!(
            take_log(),
            vec![
                IDENTIFY.to_vec(),
                vec![0xAC, 0x01, 0x00, 0x00],
                vec![0x88, 0x01, 0x06, 0x63],
                vec![0x40, 0x99, 0x00, 0x00],
                vec![0xAC, 0x01, 0x00, 0x00],
                vec![0x88, 0x01, 0x06, 0x32],
                vec![0x40, 0x99, 0x00, 0x00],
            ]
        );
        assert_eq!(FAKE.with_borrow(|f| f.opens), 1);
        assert_eq!(
            g.controls().unwrap().pop().unwrap().kind,
            Kind::Readout("1.0".into())
        );
    }

    #[test]
    fn a_wrong_identify_is_asked_again_and_nothing_else_is_sent() {
        FAKE.with_borrow_mut(|f| f.reply = [0xAB, 0x10, 0x52, 0x07]);
        let mut g = gpu();
        for _ in 0..3 {
            g.set("color", &Value::Color([1, 2, 3])).unwrap_err();
            g.set("save", &Value::Trigger).unwrap_err();
        }
        assert_eq!(take_log(), vec![IDENTIFY.to_vec(); 6]);
        assert!(is_unknown(kind(&g.state, "color")));
        assert_eq!(g.save_off(), None, "no change reached the card");
    }

    #[test]
    fn a_bus_error_at_the_identify_leaves_save_alone_and_the_next_change_goes_through() {
        let mut g = gpu();
        let fail_next = || FAKE.with_borrow_mut(|f| f.fail_at = Some(f.log.len()));
        fail_next();
        g.set("mode", &Value::Index(4)).unwrap_err();
        assert!(take_log().is_empty());
        assert_eq!(g.save_off(), None);
        g.set("mode", &Value::Index(4)).unwrap();
        assert_eq!(take_log()[..2], [IDENTIFY.to_vec(), PREPARE.to_vec()]);
        // a change that failed on its way keeps Save off through a failed identify
        fail_next();
        g.set("mode", &Value::Index(1)).unwrap_err();
        assert_eq!(g.save_off(), Some(SAVE_OFF));
        fail_next();
        g.set("mode", &Value::Index(1)).unwrap_err();
        assert!(take_log().is_empty());
        assert_eq!(g.save_off(), Some(SAVE_OFF));
        g.set("mode", &Value::Index(1)).unwrap();
        assert_eq!(g.save_off(), None);
    }

    #[test]
    fn a_failed_write_keeps_the_last_whole_look_and_reopens() {
        let mut g = gpu();
        g.set("raw_color", &Value::Bool(true)).unwrap();
        g.set("color", &Value::Color([9, 9, 9])).unwrap();
        take_log();
        let before = g.state.clone();
        FAKE.with_borrow_mut(|f| f.fail_at = Some(1)); // the 88 frame
        assert!(g.set("brightness", &Value::Number(10.0)).is_err());
        assert_eq!(g.state, before);
        assert!(g.bus.is_none());
        take_log();
        g.set("brightness", &Value::Number(10.0)).unwrap();
        let retried = take_log();
        assert_eq!(retried[0], IDENTIFY.to_vec(), "after reopening");
        let mut look = before;
        apply_value(&mut look, "brightness", &Value::Number(10.0)).unwrap();
        assert_eq!(retried[1..], commands(&look).unwrap());
        // a failed Save changes no lighting
        FAKE.with_borrow_mut(|f| f.fail_at = Some(0));
        assert!(g.set("save", &Value::Trigger).is_err());
        assert_eq!(g.state, look);
    }

    #[test]
    fn raw_colour_writes_nothing_until_mode_and_colour_are_known() {
        let mut g = gpu();
        g.set("raw_color", &Value::Bool(true)).unwrap();
        assert!(take_log().is_empty());
        assert_eq!(FAKE.with_borrow(|f| f.opens), 0);
        g.set("color", &Value::Color([0xFF, 0, 0])).unwrap();
        g.set("raw_color", &Value::Bool(false)).unwrap();
        assert_eq!(take_log().last().unwrap(), &vec![0x40, 0x99, 0x00, 0x00]);
        // nothing visible changes in Cycle or Off
        for mode in [4, OFF] {
            g.set("mode", &Value::Index(mode)).unwrap();
            take_log();
            g.set("raw_color", &Value::Bool(true)).unwrap();
            assert!(take_log().is_empty());
        }
    }

    #[test]
    fn save_needs_a_trigger_and_sends_aa_only_then() {
        let mut g = gpu();
        assert!(g.set("save", &Value::Bool(true)).is_err());
        assert!(take_log().is_empty());
        g.set("save", &Value::Trigger).unwrap();
        assert_eq!(take_log(), vec![IDENTIFY.to_vec(), SAVE.to_vec()]);
    }

    #[test]
    fn save_is_off_after_a_failed_change_until_one_is_written_in_full() {
        let save = |g: &mut Gpu| {
            let mut list = g.controls().unwrap().into_iter();
            list.find(|c| c.id == "save").unwrap()
        };
        let mut g = gpu();
        g.set("color", &Value::Color([0xFF, 0, 0])).unwrap();
        // prepare, mode or colour: each may leave a part of the change on the card
        for frame in 0..3 {
            g.set("color", &Value::Color([0xFF, 0, 0])).unwrap();
            assert!(save(&mut g).enabled);
            take_log();
            FAKE.with_borrow_mut(|f| f.fail_at = Some(frame));
            g.set("mode", &Value::Index(1)).unwrap_err();
            take_log();
            assert_eq!(save(&mut g).unavailable.as_deref(), Some(SAVE_OFF));
            // nor does what never reaches the card turn it on again
            g.set("speed", &Value::Number(99.0)).unwrap_err();
            let refused = g.set("save", &Value::Trigger).unwrap_err();
            assert_eq!(refused.to_string(), SAVE_OFF);
            assert!(take_log().is_empty(), "nothing sent, not even identify");
            g.set("mode", &Value::Index(4)).unwrap();
            assert!(save(&mut g).enabled);
            take_log();
            g.set("save", &Value::Trigger).unwrap();
            assert_eq!(take_log(), [SAVE.to_vec()]);
        }
        // a failed Save changes no lighting, so it can be pressed again
        FAKE.with_borrow_mut(|f| f.fail_at = Some(0));
        g.set("save", &Value::Trigger).unwrap_err();
        g.set("save", &Value::Trigger).unwrap();
        assert_eq!(take_log(), [IDENTIFY.to_vec(), SAVE.to_vec()]);
    }

    #[test]
    fn a_line_above_save_says_whether_the_look_is_saved() {
        let status = |g: &mut Gpu| {
            let list = g.controls().unwrap();
            let save = list.iter().position(|c| c.id == "save").unwrap();
            assert_eq!(list[save - 1].id, "status", "in sight with the button");
            match &list[save - 1].kind {
                Kind::Readout(s) => s.clone(),
                k => panic!("{k:?}"),
            }
        };
        let mut g = gpu();
        assert_eq!(status(&mut g), "Not known", "the card can't be read");
        g.set("color", &Value::Color([0xFF, 0, 0])).unwrap();
        assert_eq!(status(&mut g), "Not saved");
        g.set("save", &Value::Trigger).unwrap();
        assert_eq!(status(&mut g), "Saved");
        take_log();
        FAKE.with_borrow_mut(|f| f.fail_at = Some(1));
        g.set("mode", &Value::Index(1)).unwrap_err();
        assert_eq!(status(&mut g), "Not known", "the change may be half there");
        g.set("mode", &Value::Index(1)).unwrap();
        assert_eq!(status(&mut g), "Not saved");
    }

    #[test]
    fn the_saved_look_chosen_again_is_saved() {
        const RAINBOW: Value = Value::Index(4);
        const BREATHING: Value = Value::Index(1);
        let status = |g: &mut Gpu| {
            let list = g.controls().unwrap();
            let status = list.into_iter().find(|c| c.id == "status").unwrap();
            match status.kind {
                Kind::Readout(s) => s,
                k => panic!("{k:?}"),
            }
        };
        let after = |g: &mut Gpu, control: &str, value: Value| {
            g.set(control, &value).unwrap();
            status(g)
        };
        let mut g = gpu();
        // a Save before any change stores a look the app doesn't know
        assert_eq!(after(&mut g, "save", Value::Trigger), "Saved");
        assert_eq!(after(&mut g, "mode", Value::Index(0)), "Not saved");
        assert_eq!(after(&mut g, "mode", RAINBOW), "Not saved");
        assert_eq!(after(&mut g, "save", Value::Trigger), "Saved");
        assert_eq!(after(&mut g, "mode", RAINBOW), "Saved");
        assert_eq!(after(&mut g, "mode", Value::Index(OFF)), "Not saved");
        assert_eq!(after(&mut g, "mode", RAINBOW), "Saved");
        // a change that failed on the way may have left something else on the card
        take_log();
        FAKE.with_borrow_mut(|f| f.fail_at = Some(1));
        g.set("mode", &BREATHING).unwrap_err();
        assert_eq!(after(&mut g, "mode", RAINBOW), "Not saved");
        assert_eq!(after(&mut g, "save", Value::Trigger), "Saved");
        // nor is the card's memory known after a Save that failed
        take_log();
        FAKE.with_borrow_mut(|f| f.fail_at = Some(0));
        g.set("save", &Value::Trigger).unwrap_err();
        assert_eq!(after(&mut g, "mode", RAINBOW), "Not saved");
        // a speed set for Flash is none of Cycle's or Static's, but Flash keeps it
        const FLASH: Value = Value::Index(2);
        g.set("color", &Value::Color([0xFF, 0, 0])).unwrap();
        for (look, speed) in [(RAINBOW, 3), (Value::Index(0), 4)] {
            g.set("mode", &look).unwrap();
            assert_eq!(after(&mut g, "save", Value::Trigger), "Saved");
            assert_eq!(after(&mut g, "mode", FLASH), "Not saved");
            g.set("speed", &Value::Number(speed.into())).unwrap();
            assert_eq!(after(&mut g, "mode", look.clone()), "Saved");
            take_log();
            assert_eq!(after(&mut g, "mode", FLASH), "Not saved");
            assert!(take_log().contains(&vec![0x88, Mode::Flashing as u8, speed, 0x63]));
            // where the speed is used it counts
            assert_eq!(after(&mut g, "save", Value::Trigger), "Saved");
            assert_eq!(after(&mut g, "speed", Value::Number(5.0)), "Not saved");
        }
    }

    #[test]
    fn save_is_off_after_a_sleep_until_a_change_is_written() {
        thread_local!(static ASLEEP: std::cell::Cell<u64> = const { std::cell::Cell::new(7) });
        let save = |g: &mut Gpu| {
            let mut list = g.controls().unwrap().into_iter();
            list.find(|c| c.id == "save").unwrap()
        };
        let mut g = gpu();
        g.asleep = || Duration::from_secs(ASLEEP.get());
        // nothing written yet: Save keeps what the card shows, whatever it is
        ASLEEP.set(60);
        assert!(save(&mut g).enabled);
        g.set("color", &Value::Color([0xFF, 0, 0])).unwrap();
        assert!(save(&mut g).enabled);
        ASLEEP.set(120);
        take_log();
        assert_eq!(save(&mut g).unavailable.as_deref(), Some(SAVE_OFF_SLEPT));
        let refused = g.set("save", &Value::Trigger).unwrap_err();
        assert_eq!(refused.to_string(), SAVE_OFF_SLEPT);
        assert!(take_log().is_empty(), "nothing sent");
        // one change writes the whole look again
        g.set("speed", &Value::Number(3.0)).unwrap();
        assert!(save(&mut g).enabled);
        g.set("save", &Value::Trigger).unwrap();
        assert_eq!(take_log().last(), Some(&SAVE.to_vec()));
    }

    /// #1095: the PC slept between Save's check and its write.
    #[test]
    fn a_sleep_inside_a_save_leaves_the_saved_look_unknown() {
        thread_local!(static READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });
        let mut g = gpu();
        let red = Value::Color([0xFF, 0, 0]);
        g.set("color", &red).unwrap();
        g.slept = Some(Duration::ZERO);
        g.asleep = || {
            READS.set(READS.get() + 1);
            Duration::from_secs(if READS.get() == 1 { 0 } else { 60 })
        };
        g.set("save", &Value::Trigger).unwrap();
        g.set("color", &red).unwrap();
        assert_eq!(g.saved, Some(false), "not known to be the saved one");
        g.set("save", &Value::Trigger).unwrap();
        g.set("color", &red).unwrap();
        assert_eq!(g.saved, Some(true));
    }

    #[test]
    fn id_uses_adapter_name_not_bus_number() {
        assert_eq!(
            gpu().id(),
            "gigabyte_rtx4060ti:NVIDIA i2c adapter 1 at 1:00.0"
        );
    }

    #[test]
    fn adapter_match_needs_adapter_1_and_the_subsystem_at_any_address() {
        assert!(is_our_adapter(&adapter(ADAPTER_NAME, SUBSYSTEM)));
        assert!(!is_our_adapter(&adapter(
            "NVIDIA i2c adapter 3 at 1:00.0",
            SUBSYSTEM
        )));
        assert!(!is_our_adapter(&adapter(
            "NVIDIA i2c adapter 11 at 1:00.0",
            SUBSYSTEM
        )));
        // the address depends on the PC and the slot
        assert!(is_our_adapter(&adapter(
            "NVIDIA i2c adapter 1 at 7:00.0",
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
            vec![[0xAC, 0x01, 0x00, 0x00], [0x88, 0x01, 0x06, 0x32]]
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
                [0x88, 0x01, 0x06, 0x63],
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
    fn the_colour_comes_back_after_off() {
        let mut g = gpu();
        g.set("color", &Value::Color([0xFF, 0, 0])).unwrap();
        g.set("mode", &Value::Index(OFF)).unwrap();
        let shown: Vec<_> = g.controls().unwrap().into_iter().map(|c| c.id).collect();
        assert_eq!(shown, ["mode", "status", "save", "firmware"]);
        assert_eq!(take_log().last().unwrap(), &vec![0x40, 0x00, 0x00, 0x00]);
        assert_eq!(kind(&g.state, "color"), &Kind::Color(Some([0xFF, 0, 0])));
        g.set("mode", &Value::Index(0)).unwrap();
        assert_eq!(take_log().last().unwrap(), &vec![0x40, 0x99, 0x00, 0x00]);
    }

    #[test]
    fn without_a_known_colour_off_leaves_black() {
        let mut g = gpu();
        g.set("mode", &Value::Index(OFF)).unwrap();
        assert_eq!(kind(&g.state, "color"), &Kind::Color(Some([0, 0, 0])));
        take_log();
        g.set("mode", &Value::Index(0)).unwrap();
        assert_eq!(take_log().last().unwrap(), &vec![0x40, 0x00, 0x00, 0x00]);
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
        let without_speed = [
            "mode",
            "color",
            "brightness",
            "raw_color",
            "status",
            "save",
            "firmware",
        ];
        assert_eq!(ids(&mut g), without_speed, "the effect is unknown");
        set(&mut g.state, "mode", &Value::Index(0)).unwrap();
        assert_eq!(ids(&mut g), without_speed);
        set(&mut g.state, "mode", &Value::Index(1)).unwrap();
        assert_eq!(
            ids(&mut g),
            [
                "mode",
                "color",
                "speed",
                "raw_color",
                "status",
                "save",
                "firmware"
            ]
        );
        set(&mut g.state, "mode", &Value::Index(4)).unwrap();
        assert_eq!(
            ids(&mut g),
            ["mode", "brightness", "status", "save", "firmware"]
        );
        assert_eq!(MODE_VALUES[4], Mode::ColorCycle);
        let fw = g.controls().unwrap().pop().unwrap().kind;
        assert_eq!(fw, Kind::Readout("Unknown until first change".into()));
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

    /// Live gates, then identify. `None` unless `RGBGUI_LIVE_WRITE` names this test, so a
    /// blanket `--ignored` run touches nothing. Exits on the first error; nothing is retried.
    fn live_bus(test: &str) -> Option<I2c> {
        let test = format!("devices::gigabyte_rtx4060ti::tests::{test}");
        if !crate::devices::live_write_opt_in(&test) {
            return None;
        }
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
        Some(bus)
    }

    fn send_live(test: &str, frames: [[u8; 4]; 3]) {
        let Some(bus) = live_bus(test) else { return };
        for f in frames {
            println!("write {f:02X?}");
            Bus::write(&bus, &f).unwrap();
        }
    }

    // Live tests. Each needs the orchestrator's approval and a cold boot, and is run on its own:
    // `RGBGUI_LIVE_WRITE=devices::gigabyte_rtx4060ti::tests::<name> cargo test devices::gigabyte_rtx4060ti::tests::<name> -- --exact --ignored --nocapture`

    /// Sends only the identify command.
    #[test]
    #[ignore]
    fn identify_live() {
        live_bus("identify_live");
    }

    /// Approved step a: GCC-scaled static red. The user should see the logo turn red.
    #[test]
    #[ignore]
    fn red_live() {
        send_live(
            "red_live",
            [PREPARE, [0x88, 0x01, 0x06, 0x63], [0x40, 0x99, 0x00, 0x00]],
        );
    }

    /// Approved step b: restore OpenRGB's cyan bytes. No save.
    #[test]
    #[ignore]
    fn restore_cyan_live() {
        send_live(
            "restore_cyan_live",
            [PREPARE, [0x88, 0x01, 0x06, 0x63], [0x40, 0x00, 0xFB, 0xFF]],
        );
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
    fn identify_rejects_bad_replies() {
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
