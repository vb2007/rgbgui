//! Fake devices covering every control type, for UI work, CI and e2e tests (`RGBGUI_MOCK=1`).

use super::g733_sound::{self, Eq, Status};
use crate::model::{
    Action, Control, Device, DeviceKind, Key, Kind, Macro, MacroSize, Rgb, Scene, ScenePlan, Step,
    StepKind, Value, apply, refusal,
};
use std::io;

pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    Ok(mocks()
        .into_iter()
        .map(|m| Box::new(m) as Box<dyn Device>)
        .chain([Box::new(MockSound(Eq::default())) as Box<dyn Device>])
        .collect())
}

/// The headset equalizer's page, without the sound.
struct MockSound(Eq);

impl Device for MockSound {
    fn id(&self) -> String {
        "mock:sound".into()
    }
    fn name(&self) -> String {
        "Mock sound (on this PC)".into()
    }
    fn kind(&self) -> DeviceKind {
        DeviceKind::Headset
    }
    fn has_lighting(&self) -> bool {
        false
    }
    fn controls(&mut self) -> io::Result<Vec<Control>> {
        Ok(g733_sound::page(&self.0, Status::On, None, None))
    }
    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        apply(&mut self.controls()?, control, value)?;
        g733_sound::change(&mut self.0, control, value);
        Ok(())
    }
}

fn mocks() -> Vec<Mock> {
    vec![
        Mock::new(
            "mock:keyboard",
            "Mock Keyboard",
            DeviceKind::Keyboard,
            keyboard(),
        ),
        Mock::new("mock:mouse", "Mock Mouse", DeviceKind::Mouse, mouse()),
        Mock::new(
            "mock:motherboard",
            "Mock Motherboard",
            DeviceKind::Motherboard,
            motherboard(),
        ),
        Mock {
            denied: true,
            ..Mock::new("mock:ram", "Mock RAM (no access)", DeviceKind::Ram, vec![])
        },
    ]
}

struct Mock {
    id: &'static str,
    name: &'static str,
    kind: DeviceKind,
    state: Vec<Control>,
    /// Fails every call like a node without read/write permission.
    denied: bool,
    /// When the last picture upload went out: like the AK820, the screen takes no other for a
    /// while (`COOLDOWN`), and its control reads as disabled meanwhile.
    uploaded: Option<std::time::Instant>,
    /// An animation upload in progress: when it began and its frames. It runs in idle time,
    /// `ANIMATION_FRAME` a frame.
    animation: Option<(std::time::Instant, usize)>,
    /// Changed since "Save to device", see `Device::unsaved`.
    unsaved: bool,
}

/// The mock mouse is unplugged: the window tests set it.
pub static MOUSE_GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

const ANIMATION_FRAME: std::time::Duration = std::time::Duration::from_secs(1);

const COOLDOWN: std::time::Duration = std::time::Duration::from_secs(1);

impl Mock {
    fn new(id: &'static str, name: &'static str, kind: DeviceKind, state: Vec<Control>) -> Self {
        Self {
            id,
            name,
            kind,
            state,
            denied: false,
            uploaded: None,
            animation: None,
            unsaved: false,
        }
    }

    fn animation_note(&mut self, text: String) {
        for c in &mut self.state {
            if let Kind::Animation { note, .. } = &mut c.kind {
                *note = text.clone();
            }
        }
    }

    fn check(&self) -> io::Result<()> {
        if self.id == "mock:mouse" && MOUSE_GONE.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        if self.denied {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Permission denied (os error 13)", // as a real device says it
            ));
        }
        Ok(())
    }
}

impl Device for Mock {
    fn id(&self) -> String {
        self.id.into()
    }
    fn name(&self) -> String {
        self.name.into()
    }
    fn kind(&self) -> DeviceKind {
        self.kind
    }

    fn controls(&mut self) -> io::Result<Vec<Control>> {
        self.check()?;
        // Mode parameters: "color" applies to Static and Breathing, "speed" to Breathing and Wave.
        let mode = self.state.iter().find_map(|c| match (&*c.id, &c.kind) {
            ("mode", Kind::Choice { index, .. }) => *index,
            _ => None,
        });
        let shown = |c: &&Control| {
            !matches!(
                (&*c.id, mode),
                ("color", Some(2 | 3)) | ("speed", Some(0 | 3))
            )
        };
        let cooling = self.uploaded.is_some_and(|t| t.elapsed() < COOLDOWN);
        let mut controls: Vec<Control> = self.state.iter().filter(shown).cloned().collect();
        for c in controls
            .iter_mut()
            .filter(|c| matches!(c.kind, Kind::Picture { .. } | Kind::Animation { .. }))
        {
            c.enabled = !cooling;
        }
        for c in &mut controls {
            if let Kind::Animation { progress, .. } = &mut c.kind {
                *progress = self.animation.map(|(start, frames)| {
                    let all = ANIMATION_FRAME * frames as u32;
                    (
                        start.elapsed().min(all).as_millis() as usize,
                        all.as_millis() as usize,
                        frames,
                    )
                });
            }
        }
        Ok(controls)
    }

    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        self.check()?;
        if let Value::Picture(..) = value {
            if self.uploaded.is_some_and(|t| t.elapsed() < COOLDOWN) {
                return Err(refusal(
                    io::ErrorKind::WouldBlock,
                    "wait a second between uploads",
                ));
            }
            self.uploaded = Some(std::time::Instant::now());
        }
        // Fn stays Fn, as on many real boards: a refusal for one key of a key-map batch.
        if let Value::Action(i, _) = value
            && self.state.iter().any(|c| {
                c.id == control
                    && matches!(&c.kind, Kind::KeyMap { keys, .. } if keys.get(*i).is_some_and(|k| k.label == "Fn"))
            })
        {
            return Err(refusal(
                io::ErrorKind::InvalidInput,
                "Fn can't be remapped on this keyboard",
            ));
        }
        // the mock refuses any key mode on Fn (the AK820 takes only Normal or rapid trigger on
        // Esc and Fn), so a multi-key apply has one refusal to show
        if let Value::KeyValue(i, _) = value
            && self.state.iter().any(|c| {
                c.id == control
                    && control == "key-mode"
                    && matches!(&c.kind, Kind::PerKeyValue { keys, .. } if keys.iter().any(|k| k.led_index == *i && k.label == "Fn"))
            })
        {
            return Err(refusal(
                io::ErrorKind::InvalidInput,
                "Fn's key mode is fixed on this keyboard",
            ));
        }
        // as on the AK820: every row's hold must end
        if let (true, Value::KeyGrid(_, cells)) = (control == "dks", value)
            && super::ajazz_ak820_max::dks_maps(cells).is_none()
        {
            return Err(refusal(
                io::ErrorKind::InvalidInput,
                super::ajazz_ak820_max::HOLD_MUST_END,
            ));
        }
        apply(&mut self.state, control, value)?;
        if control == "animation" {
            let note = match value {
                Value::Animation(frames, _) => {
                    self.animation = Some((std::time::Instant::now(), frames.len()));
                    String::new()
                }
                _ if self.animation.take().is_some() => {
                    "Upload stopped. The animation on the keyboard is incomplete. Upload again to replace it.".into()
                }
                _ => return Ok(()),
            };
            self.animation_note(note);
            return Ok(());
        }
        // as on the G502, whose lighting doesn't count, and the AK820's key colours
        self.unsaved = match (self.id, control, value) {
            (_, "save", _) => false,
            ("mock:mouse", c, _) if c != "color" => true,
            ("mock:keyboard", _, Value::LedColor(..)) => true,
            _ => self.unsaved,
        };
        let status = if self.unsaved { UNSAVED } else { SAVED };
        for c in self.state.iter_mut().filter(|c| c.id == "status") {
            c.kind = Kind::Readout(status.into());
        }
        // Count presses in a readout, so tests can see that no press was lost.
        if *value == Value::Trigger {
            // as slow as a real save to flash, so later commands queue up behind it
            std::thread::sleep(std::time::Duration::from_millis(100));
            for c in &mut self.state {
                if let ("presses", Kind::Readout(n)) = (&*c.id, &mut c.kind) {
                    *n = (n.parse::<u32>().unwrap_or(0) + 1).to_string();
                }
            }
        }
        Ok(())
    }

    fn background(&mut self, _: std::time::Duration, stop: &dyn Fn() -> bool) -> io::Result<bool> {
        let Some((start, frames)) = self.animation else {
            return Ok(false);
        };
        if !stop() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if start.elapsed() >= ANIMATION_FRAME * frames as u32 {
            self.animation = None;
            self.animation_note(format!("Sent {frames} frames in the last upload."));
        }
        Ok(true)
    }

    fn unsaved(&self) -> Option<String> {
        self.unsaved.then(|| match self.kind {
            DeviceKind::Mouse => "changes not saved to the mouse".into(),
            _ => "key colours not applied".into(),
        })
    }

    /// The mouse's logo colour, so the restore switch (#82) shows and can be tested.
    fn volatile_controls(&self) -> &'static [&'static str] {
        match self.id {
            "mock:mouse" => &["color"],
            _ => &[],
        }
    }

    /// Scene plans like a real driver's: native modes first, per-LED colours for the strip.
    fn scene(&self, scene: &Scene) -> ScenePlan {
        let set = |id: &str, v: Value| (id.to_string(), v);
        match (self.id, *scene) {
            ("mock:keyboard", Scene::Off) => ScenePlan::exact(vec![set("mode", Value::Index(3))]),
            ("mock:keyboard", Scene::Static(c)) => ScenePlan::exact(vec![
                set("mode", Value::Index(0)),
                set("color", Value::Color(c)),
            ]),
            ("mock:keyboard", Scene::Rainbow) => ScenePlan::close(
                vec![set("mode", Value::Index(2))],
                "as a wave in the keyboard's own colours",
            ),
            ("mock:keyboard", Scene::TwoColour(a, _)) => ScenePlan::close(
                vec![set("mode", Value::Index(1)), set("color", Value::Color(a))],
                "breathing in the first colour",
            ),
            ("mock:mouse", Scene::Static(c)) => {
                ScenePlan::exact(vec![set("color", Value::Color(c))])
            }
            ("mock:mouse", Scene::Off) => ScenePlan::close(
                vec![set("color", Value::Color([0, 0, 0]))],
                "the mouse has no off switch: the logo is set to black",
            ),
            ("mock:mouse", _) => {
                ScenePlan::unsupported("the logo has a single colour and no effects")
            }
            ("mock:motherboard", Scene::Off) => {
                ScenePlan::exact(vec![set("enabled", Value::Bool(false))])
            }
            ("mock:motherboard", scene) => {
                let leds = self.strip_len("dled1");
                let (effect, chipset, strip): (usize, Rgb, Box<dyn Fn(usize) -> Rgb>) = match scene
                {
                    Scene::Static(c) => (0, c, Box::new(move |_| c)),
                    Scene::Rainbow => (
                        2,
                        [255, 0, 0],
                        Box::new(move |i| hue(i * 360 / leds.max(1))),
                    ),
                    Scene::TwoColour(a, b) => {
                        (1, a, Box::new(move |i| if i % 2 == 0 { a } else { b }))
                    }
                    Scene::Off => unreachable!(),
                };
                let mut changes = vec![
                    set("enabled", Value::Bool(true)),
                    set("effect", Value::Index(effect)),
                    set("chipset", Value::Color(chipset)),
                ];
                changes.extend((0..leds).map(|i| set("dled1", Value::LedColor(i, strip(i)))));
                match scene {
                    Scene::Static(_) => ScenePlan::exact(changes),
                    Scene::Rainbow => ScenePlan::close(
                        changes,
                        "the chipset cycles; the strip shows a still rainbow",
                    ),
                    _ => {
                        ScenePlan::close(changes, "the chipset pulses; the strip alternates, still")
                    }
                }
            }
            _ => ScenePlan::unsupported("no lighting controls"),
        }
    }
}

impl Mock {
    fn strip_len(&self, id: &str) -> usize {
        self.state
            .iter()
            .find_map(|c| match &c.kind {
                Kind::Strip { led_count, .. } if c.id == id => Some(*led_count),
                _ => None,
            })
            .unwrap_or(0)
    }
}

/// Full-saturation colour at `deg` degrees of hue.
fn hue(deg: usize) -> Rgb {
    let x = ((deg % 60) * 255 / 60) as u8;
    match (deg % 360) / 60 {
        0 => [255, x, 0],
        1 => [255 - x, 255, 0],
        2 => [0, 255, x],
        3 => [0, 255 - x, 255],
        4 => [x, 0, 255],
        _ => [255, 0, 255 - x],
    }
}

fn choice(options: &[&str], index: usize) -> Kind {
    Kind::Choice {
        options: options.iter().map(|s| s.to_string()).collect(),
        index: Some(index),
    }
}

fn slider(value: f32, min: f32, max: f32, step: f32, unit: &str) -> Kind {
    Kind::Slider {
        value,
        min,
        max,
        step,
        unit: unit.into(),
    }
}

fn keyboard() -> Vec<Control> {
    let keys = layout_60();
    // per-key colours are write-only on real keyboards: unknown until set
    let colors = vec![None; keys.len()];
    vec![
        Control::new(
            "mode",
            "Effect",
            // 11, more than Fluent's list showed (#232); the first four's indices are the scenes'
            choice(
                &[
                    "Static",
                    "Breathing",
                    "Wave",
                    "Off",
                    "Ripple",
                    "Reactive",
                    "Spectrum",
                    "Rain",
                    "Starlight",
                    "Snake",
                    "Flash",
                ],
                0,
            ),
        )
        .group("Lighting"),
        Control::new("color", "Colour", Kind::Color(Some([0, 128, 255]))).group("Lighting"),
        Control::new("speed", "Speed", slider(3.0, 1.0, 5.0, 1.0, "")).group("Lighting"),
        Control::new(
            "brightness",
            "Brightness",
            slider(100.0, 0.0, 100.0, 1.0, "%"),
        )
        .group("Lighting"),
        Control::new(
            "keys",
            "Per-key colour",
            Kind::PerKey {
                keys: keys.clone(),
                colors,
            },
        )
        .group("Lighting"),
        Control::new(
            "actuation",
            "Actuation point",
            Kind::PerKeyValue {
                values: vec![2.0; keys.len()],
                keys: keys.clone(),
                min: 0.1,
                max: 4.0,
                step: 0.1,
                unit: "mm".into(),
                options: vec![],
            },
        )
        .group("Keys"),
        Control::new(
            "key-mode",
            "Key mode",
            Kind::PerKeyValue {
                // unknown until written, like write-only firmware
                values: vec![f32::NAN; keys.len()],
                keys,
                min: 0.0,
                max: 0.0,
                step: 0.0,
                unit: String::new(),
                options: ["Normal", "Rapid trigger", "DKS"]
                    .map(String::from)
                    .to_vec(),
            },
        )
        .group("Keys")
        .help("DKS (dynamic keystroke) gives a key up to 4 actions along its travel."),
        Control::new("nkro", "N-key rollover", Kind::Toggle(Some(true))).group("Keyboard"),
        Control::new("save", "Save to device", Kind::Action),
        Control::new("reset", "Factory reset", Kind::Action).confirm(
            "Every setting on the keyboard goes back to its default. This can't be undone.",
        ),
        Control::new("presses", "Presses", Kind::Readout("0".into())).group("Info"),
        Control::new("firmware", "Firmware", Kind::Readout("1.0.4".into())).group("Info"),
        Control::new("layer1", "Layer 1", keymap()).group("Keymap"),
        Control::new("dks", "DKS actions", key_grid()).group("Keymap"),
        Control::new("macros", "Macros", macros()).group("Keymap"),
        // above the screen, whose path field the e2e test focuses while this one asks (#435)
        Control::new(
            "animation",
            "Animation",
            Kind::Animation {
                width: 128,
                height: 128,
                max_frames: 25,
                frame_time: ANIMATION_FRAME,
                progress: None,
                note: String::new(),
            },
        )
        .group("Screen")
        .confirm(
            "It replaces the animation on the keyboard, which can't be read back. \
             Keep the cable plugged in until the upload is done.",
        ),
        Control::new(
            "screen",
            "Screen picture",
            Kind::Picture {
                width: 128,
                height: 128,
                slots: (1..=5).map(|n| format!("Picture {n}")).collect(),
            },
        )
        .group("Screen"),
    ]
}

/// The mouse's Status line, as on the G502.
const SAVED: &str = "Saved";
const UNSAVED: &str = "Unsaved changes";

fn mouse() -> Vec<Control> {
    let names = ["Left", "Right", "Middle", "Back", "Forward", "DPI shift"];
    let actions = [
        "Left click",
        "Right click",
        "Middle click",
        "Back",
        "Forward",
        "DPI up",
        "DPI down",
        "Disabled",
    ];
    // one wide key per button, as the G502's
    let keys = names
        .iter()
        .enumerate()
        .map(|(i, n)| Key {
            label: n.to_string(),
            x: 0.0,
            y: i as f32,
            w: 4.0,
            h: 1.0,
            led_index: 0,
        })
        .collect();
    vec![
        Control::new("dpi", "DPI", slider(1600.0, 100.0, 25600.0, 50.0, "dpi")).group("Sensor"),
        Control::new(
            "rate",
            "Report rate",
            choice(&["125 Hz", "250 Hz", "500 Hz", "1000 Hz"], 3),
        )
        .group("Sensor"),
        Control::new("color", "Logo colour", Kind::Color(Some([0, 255, 0]))).group("Lighting"),
        Control::new(
            "buttons",
            "Buttons",
            Kind::KeyMap {
                keys,
                actions: (0..names.len()).map(|i| Some(Action::Named(i))).collect(),
                options: actions.map(String::from).to_vec(),
                max_keys: 9,
            },
        )
        .group("Buttons"),
        Control::new("battery", "Battery", Kind::Readout("85 %".into())).group("Info"),
        Control::new("status", "Status", Kind::Readout(SAVED.into())).group("Info"),
        // last, so the e2e focus walks above it keep their Tab order
        Control::new("save", "Save to mouse", Kind::Action),
    ]
}

fn motherboard() -> Vec<Control> {
    vec![
        // a write-only controller: nothing is known until the user sets it
        Control::new("chipset", "Chipset accent", Kind::Color(None)).group("Zones"),
        Control::new(
            "effect",
            "Effect",
            Kind::Choice {
                // the last one long, like real devices' ("Never (drains the battery)")
                options: ["Static", "Pulse", "Cycle", "Colour cycle across every zone"]
                    .map(String::from)
                    .to_vec(),
                index: None,
            },
        )
        .group("Zones"),
        Control::new(
            "speed",
            "Effect speed",
            Kind::Slider {
                value: f32::NAN,
                min: 1.0,
                max: 10.0,
                step: 1.0,
                unit: String::new(),
            },
        )
        .group("Zones"),
        Control::new("enabled", "Lighting on", Kind::Toggle(None)).group("Zones"),
        Control::new("fan", "Fan header LED", Kind::Toggle(None)).group("Zones"),
        Control::new(
            "dled1",
            "D_LED1",
            Kind::Strip {
                led_count: 30,
                max_leds: 120,
                colors: vec![None; 30],
            },
        )
        .group("Zones"),
        Control::new("save", "Save to device", Kind::Action),
        // last, so the e2e focus walks above it keep their Tab order
        Control::new("aux", "Aux LED", Kind::Toggle(None)),
    ]
}

/// Write-only like the AK820's DKS map: every key starts unknown.
fn key_grid() -> Kind {
    let keys = layout_60();
    let strings = |s: &[&str]| s.iter().map(|s| s.to_string()).collect();
    Kind::KeyGrid {
        values: vec![None; keys.len()],
        keys,
        rows: strings(&["Row 1", "Row 2", "Row 3", "Row 4"]),
        cols: strings(&["Press", "Bottom out", "Release from bottom", "Release"]),
        options: strings(&["None", "Tap", "Hold to next", "Keep holding"]),
        // as on the AK820: a hold that starts at the last stage has nothing to end it, nor a
        // Keep holding just before it
        allowed: vec![vec![], vec![], vec![0, 1, 2], vec![0, 1]],
    }
}

/// One keymap layer: every key does its default, the first key runs Macro 1, and the last
/// key's binding is unknown (not read back).
fn keymap() -> Kind {
    let keys = layout_60();
    let mut actions = vec![Some(Action::Named(0)); keys.len()];
    actions[0] = Some(Action::Named(2));
    *actions.last_mut().unwrap() = None;
    // the last one isn't listed, as what the AK820 always refuses on a layer (#1059)
    let options = [
        "Default", "Disabled", "Macro 1", "Macro 2", "Vol +", "Vol -", "",
    ];
    Kind::KeyMap {
        keys,
        actions,
        options: options.map(String::from).to_vec(),
        max_keys: 3,
    }
}

/// Two macro slots: one read back (and bound to a key), one not read.
fn macros() -> Kind {
    let a = 0x0007_0004;
    let typed_a = vec![
        Step::Key {
            usage: a,
            down: true,
        },
        Step::Delay(50),
        Step::Key {
            usage: a,
            down: false,
        },
    ];
    let slot = |n: usize, steps: Option<Vec<Step>>, bound: bool| Macro {
        name: format!("Macro {n}"),
        repeat: Some(1),
        steps,
        bound,
    };
    Kind::Macros {
        macros: vec![slot(1, Some(typed_a), true), slot(2, None, false)],
        steps: vec![
            StepKind::Key,
            StepKind::Button,
            StepKind::Delay,
            StepKind::Move,
        ],
        buttons: 5,
        max_bytes: 64,
        max_total: 96,
        keeps_unread: false,
        keeps_bound: false,
        size: MacroSize(mock_macro_size),
    }
}

/// The mock's "encoding": 4 bytes per step plus a 4-byte end marker.
fn mock_macro_size(steps: &[Step]) -> usize {
    4 * steps.len() + 4
}

/// A 60 % ANSI layout; `label:width` with width 1 when left out.
fn layout_60() -> Vec<Key> {
    let rows = [
        "Esc 1 2 3 4 5 6 7 8 9 0 - = Bksp:2",
        "Tab:1.5 Q W E R T Y U I O P [ ] \\:1.5",
        "Caps:1.75 A S D F G H J K L ; ' Enter:2.25",
        "Shift:2.25 Z X C V B N M , . / Shift:2.75",
        "Ctrl:1.25 Win:1.25 Alt:1.25 Space:6.25 Alt:1.25 Fn:1.25 Menu:1.25 Ctrl:1.25",
    ];
    let mut keys = Vec::new();
    for (y, row) in rows.iter().enumerate() {
        let mut x = 0.0;
        for token in row.split(' ') {
            let (label, w) = token
                .rsplit_once(':')
                .map_or((token, 1.0), |(l, w)| (l, w.parse().unwrap()));
            let led_index = keys.len();
            keys.push(Key {
                label: label.into(),
                x,
                y: y as f32,
                w,
                h: 1.0,
                led_index,
            });
            x += w;
        }
    }
    keys
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_scene_plan_fits_its_mock_device() {
        use crate::model::Fit;
        use crate::scene::check_plan;
        let scenes = [
            Scene::Off,
            Scene::Static([1, 2, 3]),
            Scene::Rainbow,
            Scene::TwoColour([255, 0, 0], [0, 0, 255]),
        ];
        let mut supported = 0;
        for d in mocks() {
            for s in &scenes {
                let plan = d.scene(s);
                check_plan(&d.state, &plan).unwrap_or_else(|e| panic!("{} {s:?}: {e}", d.id));
                supported += usize::from(!matches!(plan.fit, Fit::Unsupported(_)));
            }
        }
        assert_eq!(supported, 4 + 2 + 4); // keyboard, mouse (static, off), motherboard
    }

    #[test]
    fn the_motherboard_strip_gets_every_led() {
        let d = &mocks()[2];
        let plan = d.scene(&Scene::TwoColour([9, 9, 9], [7, 7, 7]));
        let strip: Vec<&Value> = plan
            .changes
            .iter()
            .filter(|(id, _)| id == "dled1")
            .map(|(_, v)| v)
            .collect();
        assert_eq!(strip.len(), 30);
        assert_eq!(*strip[1], Value::LedColor(1, [7, 7, 7]));
        assert_eq!(hue(0), [255, 0, 0]);
        assert_eq!(hue(120), [0, 255, 0]);
        assert_eq!(hue(240), [0, 0, 255]);
    }

    use super::*;

    #[test]
    fn every_control_type_is_covered_and_rows_are_15_units() {
        let devices = probe().unwrap();
        let mut kinds = Vec::new();
        for mut d in devices {
            for c in d.controls().unwrap_or_default() {
                kinds.push(std::mem::discriminant(&c.kind));
            }
        }
        for k in [
            Kind::Color(None),
            choice(&[], 0),
            slider(0.0, 0.0, 0.0, 0.0, ""),
            Kind::Toggle(None),
            Kind::Action,
            Kind::Readout(String::new()),
            Kind::PerKey {
                keys: vec![],
                colors: vec![],
            },
            Kind::Strip {
                led_count: 0,
                max_leds: 0,
                colors: vec![],
            },
            Kind::PerKeyValue {
                keys: vec![],
                values: vec![],
                min: 0.0,
                max: 0.0,
                step: 0.0,
                unit: String::new(),
                options: vec![],
            },
            keymap(),
            macros(),
            Kind::Picture {
                width: 0,
                height: 0,
                slots: vec![],
            },
            Kind::Animation {
                width: 0,
                height: 0,
                max_frames: 0,
                frame_time: ANIMATION_FRAME,
                progress: None,
                note: String::new(),
            },
            key_grid(),
        ] {
            assert!(kinds.contains(&std::mem::discriminant(&k)), "{k:?} missing");
        }
        let keys = layout_60();
        for y in 0..5 {
            let width: f32 = keys.iter().filter(|k| k.y == y as f32).map(|k| k.w).sum();
            assert_eq!(width, 15.0, "row {y}");
        }
    }

    #[test]
    fn mode_change_changes_parameters() {
        let mut kb = Mock::new("k", "k", DeviceKind::Keyboard, keyboard());
        let ids = |d: &mut Mock| {
            d.controls()
                .unwrap()
                .into_iter()
                .map(|c| c.id)
                .collect::<Vec<_>>()
        };
        assert!(ids(&mut kb).contains(&"color".into()) && !ids(&mut kb).contains(&"speed".into()));
        kb.set("mode", &Value::Index(2)).unwrap();
        assert!(!ids(&mut kb).contains(&"color".into()) && ids(&mut kb).contains(&"speed".into()));
    }

    #[test]
    fn keymap_options_never_change_under_queued_writes() {
        let mut kb = Mock::new("k", "k", DeviceKind::Keyboard, keyboard());
        let options = |d: &mut Mock| {
            d.controls()
                .unwrap()
                .into_iter()
                .find_map(|c| match c.kind {
                    Kind::KeyMap { options, .. } => Some(options),
                    _ => None,
                })
        };
        let before = options(&mut kb);
        kb.set("layer1", &Value::Action(5, Action::Named(4)))
            .unwrap();
        kb.set(
            "layer1",
            &Value::Action(6, Action::Keys(vec![0x0007_00E0, 0x0007_0006])),
        )
        .unwrap();
        assert_eq!(options(&mut kb), before);
    }

    #[test]
    fn the_demo_grid_refuses_a_hold_that_cant_end_as_the_ak820_does() {
        let mut kb = Mock::new("k", "k", DeviceKind::Keyboard, keyboard());
        let mut cells = vec![0u8; 16];
        cells[5] = 3; // Row 2, Bottom out: Keep holding, then nothing
        let e = kb
            .set("dks", &Value::KeyGrid(15, cells.clone()))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        cells[6] = 2; // Release from bottom: Hold to next ends it
        kb.set("dks", &Value::KeyGrid(15, cells)).unwrap();
    }
}
