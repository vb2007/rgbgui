//! Macro editing for the glue: the macro being edited, its checks, and conversions between the
//! model's steps and the UI's.

use crate::{MacroEdit, MacroStep};
use rgbgui::model::{self, Kind, Macro, Step, StepKind, Value};
use rgbgui::worker::{self, Status, Update};
use slint::{ModelRc, SharedString, VecModel};
use std::collections::HashMap;

/// Step kinds in the order the UI numbers them (`MacroStep::kind`).
pub const KINDS: [StepKind; 6] = [
    StepKind::Key,
    StepKind::Consumer,
    StepKind::Button,
    StepKind::Delay,
    StepKind::Move,
    StepKind::Scroll,
];

pub fn kind_index(kind: StepKind) -> i32 {
    KINDS.iter().position(|k| *k == kind).unwrap_or(0) as i32
}

pub fn to_ui(step: &Step) -> MacroStep {
    let kind = kind_index(step.kind());
    match *step {
        Step::Key { usage, down } => MacroStep {
            kind,
            usage: usage as i32,
            down,
            ..Default::default()
        },
        Step::Button { button, down } => MacroStep {
            kind,
            button: button.into(),
            down,
            ..Default::default()
        },
        Step::Delay(ms) => MacroStep {
            kind,
            ms: ms.min(i32::MAX as u32) as i32,
            ..Default::default()
        },
        Step::Move { dx, dy } => MacroStep {
            kind,
            dx: dx.into(),
            dy: dy.into(),
            ..Default::default()
        },
        Step::Scroll { dx, dy } => MacroStep {
            kind,
            dx: dx.into(),
            dy: dy.into(),
            ..Default::default()
        },
    }
}

/// The model's step for a UI row; numbers outside a field's range are clamped to it.
pub fn from_ui(s: &MacroStep) -> Step {
    let clamp16 = |v: i32| v.clamp(i16::MIN.into(), i16::MAX.into()) as i16;
    let clamp8 = |v: i32| v.clamp(i8::MIN.into(), i8::MAX.into()) as i8;
    match KINDS
        .get(s.kind as usize)
        .copied()
        .unwrap_or(StepKind::Delay)
    {
        StepKind::Key | StepKind::Consumer => Step::Key {
            usage: s.usage.max(0) as u32,
            down: s.down,
        },
        StepKind::Button => Step::Button {
            button: s.button.clamp(0, 255) as u8,
            down: s.down,
        },
        StepKind::Delay => Step::Delay(s.ms.max(0) as u32),
        StepKind::Move => Step::Move {
            dx: clamp16(s.dx),
            dy: clamp16(s.dy),
        },
        StepKind::Scroll => Step::Scroll {
            dx: clamp8(s.dx),
            dy: clamp8(s.dy),
        },
    }
}

/// A new step of `kind`: a key press of the first usage the kind takes, the left button,
/// 50 ms, or no movement.
/// A step kind's name, by its index in KINDS.
pub fn kind_name(kind: i32) -> &'static str {
    [
        "Key",
        "Consumer key",
        "Mouse button",
        "Delay",
        "Move",
        "Scroll",
    ]
    .get(kind as usize)
    .copied()
    .unwrap_or("")
}

pub fn new_step(kind: StepKind) -> Step {
    let first = |page: u32| {
        model::USAGES
            .iter()
            .map(|(u, _)| *u)
            .find(|u| u >> 16 == page && model::valid_usage(*u))
            .unwrap_or(page << 16)
    };
    match kind {
        StepKind::Key => Step::Key {
            usage: first(0x07),
            down: true,
        },
        StepKind::Consumer => Step::Key {
            usage: first(0x0C),
            down: true,
        },
        StepKind::Button => Step::Button {
            button: 1,
            down: true,
        },
        StepKind::Delay => Step::Delay(50),
        StepKind::Move => Step::Move { dx: 0, dy: 0 },
        StepKind::Scroll => Step::Scroll { dx: 0, dy: 0 },
    }
}

/// Each slot as the slot picker lists it: "Macro 1 — 3 steps · bound to a key".
pub fn summaries(macros: &[Macro]) -> Vec<SharedString> {
    macros
        .iter()
        .map(|m| {
            let steps = match m.steps.as_deref() {
                None => "—".to_string(),
                Some([]) => "empty".into(),
                Some([_]) => "1 step".into(),
                Some(s) => format!("{} steps", s.len()),
            };
            let bound = if m.bound { " · bound to a key" } else { "" };
            format!("{} — {steps}{bound}", m.name).into()
        })
        .collect()
}

/// The macro being edited. The glue keeps it, so a device switch or a rebuilt row doesn't
/// lose the edits; it's checked against the device's control each time it's shown.
pub struct Editor {
    pub device: String,
    pub control: String,
    pub slot: usize,
    pub steps: Vec<Step>,
    pub repeat: Option<u16>,
    pub dirty: bool,
    /// The number of the Save command still in flight, if any.
    pub saving: Option<u64>,
}

impl Editor {
    /// Starts editing `slot` from what the device reports (no steps if it couldn't be read).
    pub fn open(device: &str, control: &str, kind: &Kind, slot: usize) -> Option<Editor> {
        let Kind::Macros { macros, .. } = kind else {
            return None;
        };
        let m = macros.get(slot)?;
        Some(Editor {
            device: device.into(),
            control: control.into(),
            slot,
            steps: m.steps.clone().unwrap_or_default(),
            repeat: m.repeat,
            dirty: false,
            saving: None,
        })
    }

    /// What Save sends.
    pub fn value(&self, kind: &Kind) -> Option<Value> {
        let Kind::Macros { macros, .. } = kind else {
            return None;
        };
        let m = macros.get(self.slot)?;
        Some(Value::Macro(
            self.slot,
            Macro {
                name: m.name.clone(),
                repeat: self.repeat,
                steps: Some(self.steps.clone()),
                bound: m.bound,
            },
        ))
    }

    /// The editor as the UI shows it, checked against the device's current control.
    pub fn view(&self, kind: &Kind) -> MacroEdit {
        let Kind::Macros { macros, size, .. } = kind else {
            return MacroEdit::default();
        };
        let Some(m) = macros.get(self.slot) else {
            return MacroEdit::default();
        };
        let bytes = size.0(&self.steps);
        let others: usize = macros
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != self.slot)
            .map(|(_, m)| m.steps.as_deref().map_or(0, |s| size.0(s)))
            .sum();
        // the device model's own checks, so Save is blocked exactly when it would be refused
        let problem = self.value(kind).and_then(|v| {
            model::Control::new("macros", "Macros", kind.clone())
                .apply(&v)
                .err()
                // just the reason: "macro 0 for control macros: " counts from 0 and names an id
                .map(|e| {
                    let e = e.to_string();
                    // only that prefix: other messages carry values that contain ": "
                    let why = e
                        .find(" for control ")
                        .filter(|_| e.starts_with("macro "))
                        .and_then(|i| e[i..].find(": ").map(|j| e[i + j + 2..].to_string()));
                    why.unwrap_or(e)
                })
        });
        MacroEdit {
            open: true,
            device: self.device.as_str().into(),
            control: self.control.as_str().into(),
            slot: self.slot as i32,
            name: m.name.as_str().into(),
            bound: m.bound,
            unread: m.steps.is_none(),
            steps: ModelRc::new(VecModel::from_iter(self.steps.iter().map(to_ui))),
            repeat: self.repeat.map_or(-1, i32::from),
            bytes: bytes as i32,
            total: (others + bytes) as i32,
            problem: SharedString::from(problem.unwrap_or_default()),
            dirty: self.dirty,
            saving: self.saving.is_some(),
        }
    }

    pub fn set(&mut self, i: usize, step: Step) {
        if let Some(s) = self.steps.get_mut(i) {
            *s = step;
            self.dirty = true;
        }
    }

    pub fn insert(&mut self, i: usize, step: Step) {
        self.steps.insert(i.min(self.steps.len()), step);
        self.dirty = true;
    }

    pub fn remove(&mut self, i: usize) {
        if i < self.steps.len() {
            self.steps.remove(i);
            self.dirty = true;
        }
    }

    pub fn shift(&mut self, i: usize, delta: i32) {
        let j = i as i64 + delta as i64;
        if i < self.steps.len() && (0..self.steps.len() as i64).contains(&j) {
            self.steps.swap(i, j as usize);
            self.dirty = true;
        }
    }

    pub fn set_repeat(&mut self, n: i32) {
        if self.repeat.is_some() {
            self.repeat = Some(n.clamp(1, u16::MAX.into()) as u16);
            self.dirty = true;
        }
    }
}

/// The glue's macro state: each Macros control's latest model kind (for checks and sizes),
/// and the one macro being edited. Shared with the worker's reply closure, hence Send.
#[derive(Default)]
pub struct MacroState {
    kinds: HashMap<(String, String), Kind>,
    pub editor: Option<Editor>,
}

impl MacroState {
    /// Keeps each Macros control's kind current, and settles a Save once its reply has come:
    /// on success the editor starts again from what the device now has; on a refusal it keeps
    /// the staged edits, so the user can fix them (the banner says why).
    pub fn observe(&mut self, update: &Update) {
        let states: Vec<&worker::DeviceState> = match update {
            Update::Devices(all) => all.iter().collect(),
            Update::Device(d) => vec![d],
            // a scene's device changes come as Device updates of their own
            Update::Scene { .. } => vec![],
        };
        for d in &states {
            for c in &d.controls {
                if matches!(c.kind, Kind::Macros { .. }) {
                    self.kinds
                        .insert((d.id.clone(), c.id.clone()), c.kind.clone());
                }
            }
        }
        let Update::Device(d) = update else { return };
        let Some(e) = &mut self.editor else { return };
        if e.device == d.id && e.saving.is_some_and(|n| d.seq >= n) {
            e.saving = None;
            if d.status == Status::Ok {
                let (device, control, slot) = (e.device.clone(), e.control.clone(), e.slot);
                self.open(&device, &control, slot);
            }
        }
    }

    pub fn open(&mut self, device: &str, control: &str, slot: usize) {
        let key = (device.to_string(), control.to_string());
        self.editor = self
            .kinds
            .get(&key)
            .and_then(|k| Editor::open(device, control, k, slot));
    }

    fn kind(&self) -> Option<&Kind> {
        let e = self.editor.as_ref()?;
        self.kinds.get(&(e.device.clone(), e.control.clone()))
    }

    /// What Save sends: (device, control, value), unless the model would refuse it.
    pub fn save_value(&self) -> Option<(String, String, Value)> {
        let (e, kind) = (self.editor.as_ref()?, self.kind()?);
        let view = e.view(kind);
        (view.problem.is_empty() && e.saving.is_none())
            .then(|| {
                e.value(kind)
                    .map(|v| (e.device.clone(), e.control.clone(), v))
            })
            .flatten()
    }

    pub fn view(&self) -> MacroEdit {
        match (self.editor.as_ref(), self.kind()) {
            (Some(e), Some(k)) => e.view(k),
            _ => MacroEdit::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::MacroSize;

    fn kind() -> Kind {
        fn size(steps: &[Step]) -> usize {
            4 * steps.len() + 4
        }
        let a = 0x0007_0004;
        Kind::Macros {
            macros: vec![
                Macro {
                    name: "Macro 1".into(),
                    repeat: Some(1),
                    steps: Some(vec![
                        Step::Key {
                            usage: a,
                            down: true,
                        },
                        Step::Key {
                            usage: a,
                            down: false,
                        },
                    ]),
                    bound: true,
                },
                Macro {
                    name: "Macro 2".into(),
                    repeat: Some(1),
                    steps: None,
                    bound: false,
                },
            ],
            steps: vec![
                StepKind::Key,
                StepKind::Button,
                StepKind::Delay,
                StepKind::Move,
            ],
            buttons: 5,
            max_bytes: 24,
            max_total: 40,
            size: MacroSize(size),
        }
    }

    #[test]
    fn every_step_kind_survives_the_ui_round_trip() {
        for step in [
            Step::Key {
                usage: 0x0007_0004,
                down: true,
            },
            Step::Key {
                usage: 0x000C_00E9,
                down: false,
            },
            Step::Button {
                button: 3,
                down: true,
            },
            Step::Delay(250),
            Step::Move { dx: -5, dy: 7 },
            Step::Scroll { dx: 0, dy: -1 },
        ] {
            assert_eq!(from_ui(&to_ui(&step)), step);
        }
        let wide = MacroStep {
            kind: 5,
            dx: 1000,
            dy: -1000,
            ..Default::default()
        };
        assert_eq!(
            from_ui(&wide),
            Step::Scroll { dx: 127, dy: -128 },
            "clamped to i8"
        );
    }

    #[test]
    fn the_view_counts_bytes_and_blocks_what_the_model_refuses() {
        let k = kind();
        let mut e = Editor::open("d", "macros", &k, 0).unwrap();
        let v = e.view(&k);
        assert_eq!((v.bytes, v.total, v.problem.as_str()), (12, 12, ""));
        // a button past `buttons` is refused by the model, so Save is blocked
        e.insert(
            2,
            Step::Button {
                button: 6,
                down: true,
            },
        );
        assert!(!e.view(&k).problem.is_empty());
        e.set(
            2,
            Step::Button {
                button: 2,
                down: true,
            },
        );
        assert_eq!(e.view(&k).problem.as_str(), "");
        // an unsupported kind
        e.insert(0, Step::Scroll { dx: 0, dy: 1 });
        assert_eq!(e.view(&k).problem.as_str(), "Scroll steps aren't supported");
        e.remove(0);
        // over max_bytes (24 = 5 steps)
        for _ in 0..3 {
            e.insert(0, Step::Delay(10));
        }
        let v = e.view(&k);
        assert_eq!(v.bytes, 28);
        assert!(!v.problem.is_empty(), "over the per-macro limit");
        assert!(v.dirty);
    }

    #[test]
    fn an_unread_slot_opens_empty_and_shift_stays_in_range() {
        let k = kind();
        let mut e = Editor::open("d", "macros", &k, 1).unwrap();
        assert!(e.steps.is_empty() && e.view(&k).unread);
        e.insert(0, Step::Delay(1));
        e.insert(1, Step::Delay(2));
        e.shift(1, -1);
        assert_eq!(e.steps, vec![Step::Delay(2), Step::Delay(1)]);
        e.shift(0, -1); // nothing above
        e.shift(1, 1); // nothing below
        assert_eq!(e.steps, vec![Step::Delay(2), Step::Delay(1)]);
    }

    fn state_with(kind: Kind) -> MacroState {
        let mut s = MacroState::default();
        s.kinds.insert(("d".into(), "macros".into()), kind);
        s
    }

    fn reply(seq: u64, status: Status, kind: Kind) -> Update {
        Update::Device(worker::DeviceState {
            id: "d".into(),
            name: "D".into(),
            kind: model::DeviceKind::Keyboard,
            status,
            controls: vec![model::Control::new("macros", "Macros", kind)],
            seq,
        })
    }

    #[test]
    fn a_refused_save_keeps_the_edits_and_a_saved_one_reopens_from_the_device() {
        let mut s = state_with(kind());
        s.open("d", "macros", 0);
        s.editor.as_mut().unwrap().insert(0, Step::Delay(5));
        let (_, _, value) = s.save_value().expect("a valid macro saves");
        s.editor.as_mut().unwrap().saving = Some(7);
        assert!(
            s.save_value().is_none(),
            "no second save while one is in flight"
        );
        // an older reply settles nothing
        s.observe(&reply(6, Status::Ok, kind()));
        assert!(s.editor.as_ref().unwrap().saving.is_some());
        // refused: the staged edit stays
        s.observe(&reply(7, Status::Error("refused".into()), kind()));
        let e = s.editor.as_ref().unwrap();
        assert!(e.saving.is_none() && e.dirty && e.steps.len() == 3);
        // saved: the editor starts again from what the device now holds
        let Value::Macro(_, saved) = value else {
            panic!()
        };
        let mut after = kind();
        if let Kind::Macros { macros, .. } = &mut after {
            macros[0] = saved;
        }
        s.editor.as_mut().unwrap().saving = Some(8);
        s.observe(&reply(8, Status::Ok, after));
        let e = s.editor.as_ref().unwrap();
        assert!(!e.dirty && e.saving.is_none() && e.steps.len() == 3);
    }
}
