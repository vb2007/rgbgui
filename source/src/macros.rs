//! Macro editing for the glue: the macro being edited, its checks, and conversions between the
//! model's steps and the UI's.

use crate::record::{self, Recorder};
use crate::{MacroEdit, MacroStep};
use rgbgui::model::{self, Kind, Macro, MacroSize, Step, StepKind, Value};
use rgbgui::worker::{self, Status, Update};
use slint::winit_030::winit::keyboard::PhysicalKey;
use slint::{ModelRc, SharedString, VecModel};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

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

/// A step kind's name, by its index in KINDS.
pub fn kind_name(kind: i32) -> &'static str {
    [
        "Key",
        "Media key",
        "Mouse button",
        "Delay",
        "Move",
        "Scroll",
    ]
    .get(kind as usize)
    .copied()
    .unwrap_or("")
}

fn clamp_i32(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

/// The largest move (each way) one step can hold on this device: devices that store moves
/// as a byte (the AK820) can't encode one of 128, so their size function says usize::MAX.
/// Only probed on a device that stores moves: a size function needn't handle the others.
pub fn move_limit(size: &MacroSize, kinds: &[StepKind]) -> i32 {
    let step = Step::Move { dx: 128, dy: 0 };
    if kinds.contains(&StepKind::Move) && size.0(&[step]) == usize::MAX {
        127
    } else {
        i16::MAX.into()
    }
}

/// A new step of `kind`: a key press of the first usage the kind takes, the left button,
/// 50 ms, or no movement.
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

/// Each slot as the slot picker lists it: "Macro 1 — 3 steps · in use".
pub fn summaries(macros: &[Macro]) -> Vec<SharedString> {
    macros
        .iter()
        .map(|m| {
            let steps = match m.steps.as_deref() {
                None => "not read".to_string(),
                Some([]) => "empty".into(),
                Some([_]) => "1 step".into(),
                Some(s) => format!("{} steps", s.len()),
            };
            let bound = if m.bound { " · in use" } else { "" };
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
    /// The steps and repeat count the editing started from.
    base: (Option<Vec<Step>>, Option<u16>),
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
            base: (m.steps.clone(), m.repeat),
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
        let Kind::Macros {
            macros,
            size,
            steps: kinds,
            keeps_unread,
            keeps_bound,
            ..
        } = kind
        else {
            return MacroEdit::default();
        };
        let Some(m) = macros.get(self.slot) else {
            return MacroEdit::default();
        };
        // the driver's size function only sees steps it stores, as in the model's own check
        // (an unstored kind is the problem shown instead)
        let stored = self.steps.iter().all(|s| kinds.contains(&s.kind()));
        let bytes = if stored { size.0(&self.steps) } else { 0 };
        let others = macros
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != self.slot)
            .map(|(_, m)| m.steps.as_deref().map_or(0, |s| size.0(s)))
            .fold(0usize, usize::saturating_add);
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
            device_name: SharedString::new(), // the glue knows it
            control: self.control.as_str().into(),
            slot: self.slot as i32,
            name: m.name.as_str().into(),
            asks_empty: m.bound && !keeps_bound,
            // not over steps that stay while the slot loads again: see `observe`
            unread: m.steps.is_none() && (self.dirty || !self.stays(kind)),
            kept: match m.steps.is_none() && *keeps_unread {
                false => "",
                true if macros.iter().all(|m| m.steps.is_none()) => {
                    "The app can't read the macros on this device, so it changes none."
                }
                true => {
                    "This slot holds a macro the app can't show, so it stays as it is. Pick \
                     another slot."
                }
            }
            .into(),
            changed: self.dirty
                && m.steps.is_some()
                && (&m.steps, m.repeat) != (&self.base.0, self.base.1)
                && (m.steps.as_ref(), m.repeat) != (Some(&self.steps), self.repeat),
            steps: ModelRc::new(VecModel::from_iter(self.steps.iter().map(to_ui))),
            repeat: self.repeat.map_or(-1, i32::from),
            // a step the device can't encode sizes as usize::MAX: clamp, so it reads as over
            bytes: clamp_i32(bytes),
            total: clamp_i32(others.saturating_add(bytes)),
            problem: SharedString::from(problem.unwrap_or_default()),
            dirty: self.dirty,
            saving: self.saving.is_some(),
            // the state fills these in
            recording: false,
            record_note: SharedString::default(),
        }
    }

    /// Whether the slot was read and no longer is, on a device that reads it again soon.
    fn stays(&self, kind: &Kind) -> bool {
        let Kind::Macros {
            macros,
            keeps_unread,
            ..
        } = kind
        else {
            return false;
        };
        let unread = macros.get(self.slot).is_some_and(|m| m.steps.is_none());
        unread && !keeps_unread && self.base.0.is_some()
    }

    /// Whether `steps` fit in this slot, as the model checks it.
    fn fits(&self, kind: &Kind, steps: &[Step]) -> bool {
        let Kind::Macros {
            macros,
            size,
            max_bytes,
            max_total,
            ..
        } = kind
        else {
            return false;
        };
        let bytes = size.0(steps);
        let slots = macros.iter().enumerate().filter(|(i, _)| *i != self.slot);
        let total = slots
            .filter_map(|(_, m)| m.steps.as_deref().map(size.0))
            .fold(bytes, usize::saturating_add);
        // 0: nothing can be saved now, which the page says already
        bytes <= *max_bytes && (*max_total == 0 || total <= *max_total)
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
    /// Slots (device, control, slot) whose last Save failed. The device may hold half of a macro
    /// there, which the mouse reports as an empty one.
    failed: HashSet<(String, String, usize)>,
    recording: Option<Recording>,
    /// Keys whose press the app didn't get. It doesn't get their repeats and their release
    /// either, also when the recording has ended meanwhile.
    withheld: Vec<PhysicalKey>,
    /// How the last recording ended.
    note: String,
    /// The last key typed straight on after a recording had ended by itself, or that end.
    quiet: Option<Instant>,
}

/// After a recording has ended by itself, the user may type on: keys that follow each other
/// faster than this don't reach the app, where Space or Enter would press "Record keys" again.
const QUIET: Duration = Duration::from_secs(1);

struct Recording {
    recorder: Recorder,
    /// The editor when it started: how many steps, and whether they were edited.
    start: usize,
    dirty: bool,
}

impl MacroState {
    /// Keeps each Macros control's kind current, and settles a Save once its reply has come:
    /// on success the editor starts again from what the device now has; on a refusal it keeps
    /// the staged edits, so the user can fix them (the banner says why).
    pub fn observe(&mut self, update: &Update) {
        let states: Vec<&worker::DeviceState> = match update {
            Update::Devices(all) => all.iter().collect(),
            Update::Device(d) | Update::Pushed(d) => vec![d],
            // a scene's device changes come as Device updates of their own
            Update::Scene { .. } => vec![],
        };
        // an error can be an earlier change's, on a device that answers
        let gone = |e: &Editor, d: &worker::DeviceState| {
            d.id == e.device && d.status == Status::Disconnected
        };
        let editor = self.editor.as_ref();
        if editor.is_some_and(|e| states.iter().any(|d| gone(e, d))) {
            self.stop(" because the device doesn't answer");
        }
        for d in &states {
            for c in &d.controls {
                if matches!(c.kind, Kind::Macros { .. }) {
                    self.kinds
                        .insert((d.id.clone(), c.id.clone()), c.kind.clone());
                }
            }
        }
        let Some(e) = &mut self.editor else { return };
        if let Update::Device(d) = update
            && e.device == d.id
            && e.saving.is_some_and(|n| d.seq >= n)
        {
            e.saving = None;
            let slot = (e.device.clone(), e.control.clone(), e.slot);
            match d.status {
                Status::Ok => self.failed.remove(&slot),
                Status::Refused(_) => false, // nothing was written
                _ => self.failed.insert(slot),
            };
            if d.status != Status::Ok {
                return; // keep the staged edits: the banner says why
            }
            e.dirty = false; // saved: reopened from the device below
            self.note.clear();
        }
        // With nothing staged, the editor follows the device: an unread slot ("not read") that has
        // loaded since, or a saved one, shows what the device holds, so a later Save never
        // overwrites steps the user never saw. Steps that were read stay while the slots load
        // again, as after a replug, and the page with them (#1124).
        let key = (e.device.clone(), e.control.clone());
        if self.kinds.get(&key).is_some_and(|k| e.stays(k)) {
            return;
        }
        let updated = states.iter().any(|d| d.id == e.device);
        if updated && !e.dirty && e.saving.is_none() {
            let (device, control, slot) = (e.device.clone(), e.control.clone(), e.slot);
            self.editor = None;
            let note = std::mem::take(&mut self.note);
            self.open(&device, &control, slot);
            self.note = note;
        }
    }

    /// Drops the staged edits and starts again from what the device holds. Not through
    /// `open`, which refuses while there are unsaved edits.
    pub fn discard(&mut self) {
        if self.editable().is_none() {
            return;
        }
        let Some(e) = self.editor.take() else {
            return;
        };
        self.open(&e.device, &e.control, e.slot);
    }

    /// Opens a slot for editing, unless another macro has unsaved edits (the UI disables the
    /// slot pickers then; this holds for assistive tech too).
    pub fn open(&mut self, device: &str, control: &str, slot: usize) {
        if self.editor.as_ref().is_some_and(|e| e.dirty) {
            return;
        }
        self.note.clear();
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
        (view.problem.is_empty() && e.saving.is_none() && self.recording.is_none())
            .then(|| {
                e.value(kind)
                    .map(|v| (e.device.clone(), e.control.clone(), v))
            })
            .flatten()
    }

    pub fn view(&self) -> MacroEdit {
        match (self.editor.as_ref(), self.kind()) {
            (Some(e), Some(k)) => MacroEdit {
                recording: self.recording.is_some(),
                // as before the recording: the page says "Save or discard the changes" while there
                // are edits, and neither works until it ends
                dirty: self.recording.as_ref().map_or(e.dirty, |r| r.dirty),
                record_note: self.note.as_str().into(),
                ..e.view(k)
            },
            _ => MacroEdit::default(),
        }
    }

    /// The editor, unless its steps can't be edited just now.
    pub fn editable(&mut self) -> Option<&mut Editor> {
        let free = self.recording.is_none();
        self.editor.as_mut().filter(|e| free && e.saving.is_none())
    }

    /// Runs an edit. Steps changed back to what the device holds are no edit any more (#1119);
    /// a slot that isn't read has none to compare with, so its edits stay. An empty macro stays
    /// one after a failed Save: saving it is a repair (#1169).
    pub fn edit(&mut self, f: impl FnOnce(&mut Editor)) {
        let Some(e) = self.editable() else { return };
        f(e);
        let as_held = match (&self.editor, self.kind()) {
            (Some(e), Some(Kind::Macros { macros, .. })) => macros
                .get(e.slot)
                .is_some_and(|m| (m.steps.as_ref(), m.repeat) == (Some(&e.steps), e.repeat)),
            _ => false,
        };
        if as_held && let Some(e) = &mut self.editor {
            let slot = (e.device.clone(), e.control.clone(), e.slot);
            e.dirty = e.steps.is_empty() && self.failed.contains(&slot);
        }
    }

    /// Starts recording keys at the end of the steps (#550).
    pub fn record(&mut self, pauses: bool) {
        let Some(e) = self.editable() else { return };
        let (start, dirty) = (e.steps.len(), e.dirty);
        // from the start: an update must not replace the editor meanwhile (`observe`)
        e.dirty = true;
        self.recording = Some(Recording {
            recorder: Recorder::new(pauses),
            start,
            dirty,
        });
        self.note.clear();
        self.quiet = None;
    }

    /// Ends the recording. Whether there was one; `why` goes on after "Recording stopped".
    pub fn stop(&mut self, why: &str) -> bool {
        let (Some(r), Some(e)) = (self.recording.take(), self.editor.as_mut()) else {
            return false;
        };
        r.recorder.finish(&mut e.steps);
        let added = e.steps.len().saturating_sub(r.start);
        e.dirty = r.dirty || added > 0;
        let steps = match added {
            0 => "Nothing was added".into(),
            1 => "1 step was added".into(),
            n => format!("{n} steps were added"),
        };
        self.note = format!("Recording stopped{why}. {steps}.");
        self.quiet = (!why.is_empty()).then(Instant::now);
        true
    }

    /// The window lost the keyboard: it won't hear when a held key is released. Whether that
    /// ended a recording.
    pub fn unfocused(&mut self) -> bool {
        self.withheld.clear();
        let ended = self.stop(" because this window lost the keyboard");
        self.quiet = None;
        ended
    }

    /// A key of the window's went down (or repeats) or up. Whether to keep that from the app:
    /// while recording, until the keys pressed meanwhile are released, and while the user types
    /// straight on after a recording that ended by itself.
    pub fn key(&mut self, key: PhysicalKey, down: bool, repeat: bool, at: Instant) -> bool {
        let known = self.withheld.contains(&key);
        if !down {
            self.withheld.retain(|k| *k != key);
        }
        if self.recording.is_none() {
            let since = self.quiet.map(|t| at.saturating_duration_since(t));
            if !down || since.is_none_or(|t| t >= QUIET) {
                return known;
            }
            self.quiet = Some(at);
            if !known && !repeat {
                self.withheld.push(key);
            }
            return true;
        }
        if !known && !down {
            return false;
        }
        if repeat {
            return true;
        }
        if down && !known {
            self.withheld.push(key);
        }
        let editor = self.editor.as_mut();
        let kind = editor.as_ref().and_then(|e| {
            let id = (e.device.clone(), e.control.clone());
            self.kinds.get(&id)
        });
        let (Some(r), Some(e), Some(kind)) = (&mut self.recording, editor, kind) else {
            return true;
        };
        if let Some(usage) = record::usage(key) {
            let mut steps = std::mem::take(&mut e.steps);
            let fits = |s: &[Step]| e.fits(kind, s);
            let fitted = r.recorder.key(&mut steps, usage, down, at, fits);
            e.steps = steps;
            if !fitted {
                self.stop(" because the macro is full");
            }
        }
        true
    }

    /// Ends the recording if Escape, pressed at `since`, is still held and nothing came after
    /// it. Asked `record::STOP_HOLD` later.
    pub fn held_escape(&mut self, since: Instant) {
        if let (Some(r), Some(e)) = (&mut self.recording, &mut self.editor)
            && r.recorder.held_escape(&mut e.steps, since)
        {
            self.stop("");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use model::MacroSize;

    /// The slot list serves keyboards and mice, and the README speaks of media keys.
    #[test]
    fn names_fit_every_device() {
        let Kind::Macros { macros, .. } = kind() else {
            panic!()
        };
        assert_eq!(summaries(&macros)[0], "Macro 1 — 2 steps · in use");
        assert_eq!(kind_name(kind_index(StepKind::Consumer)), "Media key");
    }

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
            keeps_unread: false,
            keeps_bound: false,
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
        // only a driver that never replaces such a slot closes the editor for it (#761, #802)
        assert_eq!(e.view(&k).kept, "");
        let mut stays = kind();
        if let Kind::Macros { keeps_unread, .. } = &mut stays {
            *keeps_unread = true;
        }
        assert!(e.view(&stays).kept.contains("Pick another slot"));
        let readable = Editor::open("d", "macros", &stays, 0).unwrap();
        assert_eq!(readable.view(&stays).kept, "");
        if let Kind::Macros { macros, .. } = &mut stays {
            macros[0].steps = None;
        }
        let none = e.view(&stays).kept;
        assert!(none.contains("changes none"), "no other slot works: {none}");
        e.insert(0, Step::Delay(1));
        e.insert(1, Step::Delay(2));
        e.shift(1, -1);
        assert_eq!(e.steps, vec![Step::Delay(2), Step::Delay(1)]);
        e.shift(0, -1); // nothing above
        e.shift(1, 1); // nothing below
        assert_eq!(e.steps, vec![Step::Delay(2), Step::Delay(1)]);
    }

    #[test]
    fn only_a_driver_that_would_empty_a_macro_in_use_asks_first() {
        let mut k = kind();
        let used = Editor::open("d", "macros", &k, 0).unwrap();
        let unused = Editor::open("d", "macros", &k, 1).unwrap();
        assert!(used.view(&k).asks_empty && !unused.view(&k).asks_empty);
        if let Kind::Macros { keeps_bound, .. } = &mut k {
            *keeps_bound = true;
        }
        assert!(!used.view(&k).asks_empty);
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
            unsent: false,
            unsaved: None,
            controls: vec![model::Control::new("macros", "Macros", kind)],
            seq,
            version: 0,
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
        // refused because the slot had changed: the edits stay, it's said, and Save works again;
        // while a save runs, not even Discard frees it
        s.editor.as_mut().unwrap().saving = Some(7);
        s.discard();
        assert!(s.save_value().is_none());
        let mut other = kind();
        if let Kind::Macros { macros, .. } = &mut other {
            macros[0].steps = Some(vec![Step::Delay(1)]);
        }
        s.observe(&reply(7, Status::Error("changed".into()), other));
        assert!(s.view().changed && s.editor.as_ref().unwrap().steps.len() == 3);
        assert!(s.save_value().is_some());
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

    #[test]
    fn an_open_macro_stays_while_its_slots_load_again() {
        let steps = |s: &MacroState| s.editor.as_ref().unwrap().steps.len();
        let with = |to: Option<Vec<Step>>| {
            let mut k = kind();
            if let Kind::Macros { macros, .. } = &mut k {
                macros[0].steps = to;
            }
            reply(1, Status::Ok, k)
        };
        let mut s = state_with(kind());
        s.open("d", "macros", 0);
        s.observe(&with(None));
        assert!(steps(&s) == 2 && !s.view().unread && !s.view().dirty);
        s.observe(&with(Some(vec![Step::Delay(1)]))); // changed meanwhile
        assert_eq!(steps(&s), 1);
        // changed while it loads: that it isn't read is said, and it stays an edit
        s.observe(&with(None));
        s.edit(|e| e.insert(0, Step::Delay(5)));
        assert!(s.view().unread && s.view().dirty);
    }

    #[test]
    fn a_macro_changed_back_by_hand_is_no_edit() {
        let mut s = state_with(kind());
        let dirty = |s: &MacroState| s.view().dirty;
        s.open("d", "macros", 0);
        s.edit(|e| e.insert(2, Step::Delay(5)));
        assert!(dirty(&s));
        s.edit(|e| e.remove(2));
        assert!(!dirty(&s));
        s.edit(|e| e.set_repeat(2));
        assert!(dirty(&s));
        s.edit(|e| e.set_repeat(1));
        assert!(!dirty(&s));
        // a refused save that left other steps on the device: the old ones are an edit now
        s.edit(|e| e.insert(2, Step::Delay(5)));
        s.editor.as_mut().unwrap().saving = Some(7);
        let mut other = kind();
        if let Kind::Macros { macros, .. } = &mut other {
            macros[0].steps = Some(vec![Step::Delay(1)]);
        }
        s.observe(&reply(7, Status::Error("cut off".into()), other));
        s.edit(|e| e.remove(2));
        assert!(dirty(&s));
        // nor is an empty macro what a slot that isn't read holds
        s.discard();
        s.open("d", "macros", 1);
        s.edit(|e| e.insert(0, Step::Delay(5)));
        s.edit(|e| e.remove(0));
        assert!(s.view().unread && dirty(&s));
    }

    /// The mouse shows a macro that a save left incomplete as an empty one: saving it empty is a
    /// repair, so that stays an edit (#1169).
    #[test]
    fn an_empty_macro_stays_an_edit_after_a_failed_save() {
        let mut k = kind();
        if let Kind::Macros { macros, .. } = &mut k {
            macros[1].steps = Some(vec![]);
        }
        let mut s = state_with(k.clone());
        s.open("d", "macros", 1);
        // saves one step, takes it out again after the reply, and says whether that's an edit
        let mut emptied = |status: Status| {
            s.edit(|e| e.insert(0, Step::Delay(5)));
            s.editor.as_mut().unwrap().saving = Some(7);
            s.observe(&reply(7, status, k.clone()));
            s.edit(|e| e.insert(0, Step::Delay(5)));
            s.edit(|e| e.steps.clear());
            let dirty = s.view().dirty;
            assert!(s.save_value().is_some());
            s.discard();
            dirty
        };
        assert!(
            !emptied(Status::Refused("no".into())),
            "nothing was written"
        );
        for failed in [
            Status::Error("cut off".into()),
            Status::PermissionDenied("no".into()),
            Status::Disconnected,
        ] {
            assert!(emptied(failed));
            // still so after Discard, and a refusal repairs nothing
            assert!(emptied(Status::Refused("no".into())));
            assert!(!emptied(Status::Ok), "saved since");
        }
    }

    #[test]
    fn a_recording_keeps_its_keys_from_the_app_until_they_are_released() {
        use slint::winit_030::winit::keyboard::KeyCode::{AudioVolumeUp, Enter, KeyA, KeyB, Space};
        let mut s = state_with(kind());
        s.open("d", "macros", 0);
        let key = |s: &mut MacroState, code, down, repeat| {
            s.key(PhysicalKey::Code(code), down, repeat, Instant::now())
        };
        assert!(!key(&mut s, Enter, true, false), "nothing records");
        s.record(false);
        // an update doesn't replace the editor, and nothing else edits or saves the steps
        s.observe(&reply(1, Status::Ok, kind()));
        s.discard();
        assert!(s.view().recording && !s.view().dirty);
        assert!(s.editable().is_none() && s.save_value().is_none());
        // the Enter that pressed "Record keys", held a little long, doesn't press it again
        assert!(key(&mut s, Enter, true, true));
        assert!(!key(&mut s, Enter, false, false), "the app saw its press");
        // a key no step can hold
        assert!(key(&mut s, AudioVolumeUp, true, false));
        assert!(key(&mut s, KeyA, true, false));
        assert!(s.stop(""));
        assert!(!s.stop(""), "ended already");
        let steps = |s: &MacroState| s.editor.as_ref().unwrap().steps.clone();
        assert_eq!(
            steps(&s)[2..],
            steps(&s)[..2],
            "A goes down and up after the A there"
        );
        assert!(s.view().dirty && s.view().record_note.ends_with("2 steps were added."));
        // still down: the app hears of A's next press only
        assert!(key(&mut s, KeyA, true, true) && key(&mut s, KeyA, false, false));
        assert!(!key(&mut s, KeyA, true, false));
        // one more step and its release would be 28 bytes of 24
        s.record(false);
        assert!(key(&mut s, KeyB, true, false));
        assert!(!s.view().recording && steps(&s).len() == 4);
        assert!(s.view().record_note.contains("the macro is full"));
        assert!(s.view().dirty, "the edits from before");
        // typed straight on, Space doesn't press "Record keys" again, nor does a held Enter
        let note = s.view().record_note;
        let end = s.quiet.unwrap();
        let mut at = |code, down, repeat, ms| {
            let at = end + Duration::from_millis(ms);
            s.key(PhysicalKey::Code(code), down, repeat, at)
        };
        assert!(at(Space, true, false, 900) && at(Enter, true, true, 1000));
        assert!(at(Space, false, false, 1100) && !at(Enter, false, false, 1200));
        assert!(at(Space, true, false, 1900) && at(Space, false, false, 3500));
        assert!(!at(Space, true, false, 3600), "a new press, later");
        assert_eq!(s.view().record_note, note);
        // the user's own stop keeps nothing back
        s.record(false);
        s.stop("");
        assert!(!key(&mut s, Enter, true, false));
    }

    #[test]
    fn a_recording_ends_with_the_device_or_the_keyboard() {
        let mut s = state_with(kind());
        s.open("d", "macros", 0);
        s.record(true);
        s.observe(&reply(1, Status::Refused("no".into()), kind()));
        s.observe(&reply(1, Status::Error("an earlier change".into()), kind()));
        assert!(s.view().recording, "the device is there");
        s.observe(&reply(2, Status::Disconnected, kind()));
        assert!(!s.view().recording && !s.view().dirty);
        assert!(s.view().record_note.contains("doesn't answer"));
        s.record(true);
        assert!(s.unfocused() && !s.view().recording);
        assert!(s.view().record_note.contains("Nothing was added"));
        assert!(!s.unfocused(), "nothing to end");
        s.observe(&reply(3, Status::Ok, kind()));
        assert!(s.view().record_note.contains("lost the keyboard"));
        s.open("d", "macros", 0);
        assert_eq!(s.view().record_note, "");
    }

    /// From the #141 review: a device that can't encode a step (the AK820's moves past
    /// ±127) sizes it as usize::MAX; the view clamps instead of overflowing, and blocks Save.
    #[test]
    fn a_step_the_device_cant_encode_reads_as_over_the_limit() {
        fn bytewise(steps: &[Step]) -> usize {
            if steps
                .iter()
                .any(|s| matches!(s, Step::Move { dx, .. } if dx.unsigned_abs() > 127))
            {
                usize::MAX
            } else {
                4 * steps.len() + 4
            }
        }
        let Kind::Macros { size, .. } = kind() else {
            unreachable!()
        };
        assert_eq!(move_limit(&size, &[StepKind::Move]), i32::from(i16::MAX));
        let mut k = kind();
        if let Kind::Macros { size, .. } = &mut k {
            *size = MacroSize(bytewise);
        }
        let Kind::Macros { size, .. } = &k else {
            unreachable!()
        };
        assert_eq!(move_limit(size, &[StepKind::Move]), 127);
        assert_eq!(
            move_limit(size, &[StepKind::Key]),
            i32::from(i16::MAX),
            "probed without moves"
        );
        let mut e = Editor::open("d", "macros", &k, 0).unwrap();
        e.insert(0, Step::Move { dx: 300, dy: 0 });
        let v = e.view(&k);
        assert_eq!((v.bytes, v.total), (i32::MAX, i32::MAX));
        assert!(!v.problem.is_empty());
    }

    #[test]
    fn save_value_refuses_what_the_model_refuses() {
        let mut s = state_with(kind());
        s.open("d", "macros", 0);
        s.editor
            .as_mut()
            .unwrap()
            .insert(0, Step::Scroll { dx: 0, dy: 1 }); // not stored
        assert!(s.save_value().is_none());
    }

    #[test]
    fn an_untouched_editor_follows_the_device_and_a_dirty_one_doesnt() {
        use slint::Model;
        let mut s = state_with(kind());
        s.open("d", "macros", 1); // unread
        assert!(s.view().unread);
        let read = |steps| {
            let mut k = kind();
            if let Kind::Macros { macros, .. } = &mut k {
                macros[1].steps = Some(steps);
            }
            k
        };
        s.observe(&reply(1, Status::Ok, read(vec![Step::Delay(9)])));
        let v = s.view();
        assert!(
            !v.unread && v.steps.row_count() == 1,
            "didn't follow the device"
        );
        // with edits staged it stays, and opening another slot is refused
        s.editor.as_mut().unwrap().insert(0, Step::Delay(1));
        s.observe(&reply(2, Status::Ok, read(vec![])));
        assert_eq!(s.view().steps.row_count(), 2);
        // the device has other steps by now: said, until they're what is staged, or discarded
        assert!(s.view().changed);
        s.observe(&reply(
            3,
            Status::Ok,
            read(vec![Step::Delay(1), Step::Delay(9)]),
        ));
        assert!(!s.view().changed);
        s.observe(&reply(4, Status::Ok, read(vec![Step::Delay(9)])));
        assert!(!s.view().changed, "what the editing started from");
        s.observe(&reply(5, Status::Ok, read(vec![])));
        assert!(s.view().changed);
        s.open("d", "macros", 0);
        assert_eq!(
            s.editor.as_ref().unwrap().slot,
            1,
            "opened over unsaved edits"
        );
        s.discard();
        assert!(!s.view().changed && s.view().steps.row_count() == 0);
    }
}
