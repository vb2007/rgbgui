//! Restoring the settings a device forgets when it powers off (#82). The worker records each
//! value the user set (or a scene applied) on a control the driver lists in
//! `Device::volatile_controls`, saves them in `config::SETTINGS` while the device's toggle is
//! on, and replays them through `set` when the driver reports a `Reconnect`. Never on a timer.

use crate::config::{self, Settings};
use crate::model::{Control, Kind, Reconnect, Value};
use std::io;
use std::time::{Duration, Instant};

/// The worker's toggle on each device that can restore, and its key in the saved section.
/// Prefixed, so it can't clash with a driver's own control ids.
pub const TOGGLE: &str = "rgbgui:restore";
/// At most one restore per device in this time, so a flapping link writes once.
const MIN_GAP: Duration = Duration::from_secs(10);

/// One device's restore state.
#[derive(Debug, Default)]
pub struct Restore {
    pub on: bool,
    /// The values applied, keyed by control id, saved and in memory alike. Kept while the
    /// toggle is off, so turning it on saves this session's changes at once.
    saved: Settings,
    /// Changed since the last save.
    pub dirty: bool,
    /// A `Diverged` restores only while armed: a user write or a power-on arms it, a restore
    /// disarms it. So a value that won't stick, or another program's change, is restored once.
    armed: bool,
    last: Option<Instant>,
}

impl Restore {
    pub fn load(device_id: &str) -> Self {
        let mut saved = config::load_in(config::SETTINGS, device_id);
        let on = saved.remove(TOGGLE).as_deref() == Some("on");
        Self {
            on,
            saved,
            ..Self::default()
        }
    }

    /// Records a value `set` accepted, if `control` is one the device forgets. `controls` is
    /// the list the value was chosen from, for a choice's label.
    pub fn record(
        &mut self,
        volatile: &[&str],
        control: &str,
        value: &Value,
        controls: &[Control],
    ) {
        if !volatile.contains(&control) {
            return;
        }
        let Some(text) = encode(value, controls.iter().find(|c| c.id == control)) else {
            return;
        };
        self.saved.insert(control.to_string(), text);
        self.dirty |= self.on;
        self.armed = true;
    }

    pub fn set_on(&mut self, on: bool) {
        self.dirty |= self.on != on;
        self.on = on;
    }

    /// Writes the section when it changed: the values and the toggle while on, none while off.
    pub fn save(&mut self, device_id: &str) {
        if !std::mem::take(&mut self.dirty) {
            return;
        }
        let mut section = Settings::new();
        if self.on {
            section = self.saved.clone();
            section.insert(TOGGLE.into(), "on".into());
        }
        if let Err(e) = config::save_in(config::SETTINGS, device_id, &section) {
            eprintln!("{device_id}: {e}");
        }
    }

    /// Whether to restore now, for a device that reported `why` at `now`.
    pub fn due(&mut self, why: Reconnect, now: Instant) -> bool {
        let armed = std::mem::replace(&mut self.armed, why == Reconnect::PoweredOn);
        let recent = self.last.is_some_and(|t| now.duration_since(t) < MIN_GAP);
        if !self.on || self.saved.is_empty() || recent || !armed && why == Reconnect::Diverged {
            return false;
        }
        self.last = Some(now);
        true
    }

    /// The saved changes in `volatile` order, as `set` takes them. A value that no longer
    /// decodes (a choice whose label is gone, a hand-edited file) is left out.
    pub fn changes(&self, volatile: &[&str], controls: &[Control]) -> Vec<(String, Value)> {
        volatile
            .iter()
            .filter_map(|&id| {
                let control = controls.iter().find(|c| c.id == id);
                Some((id.to_string(), decode(self.saved.get(id)?, control)?))
            })
            .collect()
    }
}

/// Whether a restore goes on after `e`: past a value the device refuses, but not past a
/// device that is gone or not answering.
pub fn keep_going(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::InvalidInput
}

fn encode(value: &Value, control: Option<&Control>) -> Option<String> {
    Some(match value {
        Value::Color([r, g, b]) => format!("color:{r:02x}{g:02x}{b:02x}"),
        Value::Number(v) if v.is_finite() => format!("number:{v}"),
        Value::Bool(b) => format!("bool:{b}"),
        // by label: option lists can change between versions or with the device's state
        Value::Index(i) => match &control?.kind {
            Kind::Choice { options, .. } => format!("choice:{}", options.get(*i)?),
            _ => return None,
        },
        // shortcut: LED, key and binding values aren't kept; add them when a strip or keyboard
        // driver lists volatile controls.
        _ => return None,
    })
}

/// The value `text` encodes, checked against `control` when the device shows it now, since
/// the file can be edited by hand. A choice needs the control, to find its label.
fn decode(text: &str, control: Option<&Control>) -> Option<Value> {
    let (kind, arg) = text.split_once(':')?;
    let value = match kind {
        "color" if arg.len() == 6 => {
            let n = u32::from_str_radix(arg, 16).ok()?.to_be_bytes();
            Value::Color([n[1], n[2], n[3]])
        }
        "number" => Value::Number(arg.parse::<f32>().ok().filter(|v| v.is_finite())?),
        "bool" => Value::Bool(arg.parse().ok()?),
        "choice" => match &control?.kind {
            Kind::Choice { options, .. } => Value::Index(options.iter().position(|o| o == arg)?),
            _ => return None,
        },
        _ => return None,
    };
    match control {
        Some(c) => c.clone().apply(&value).ok().map(|()| value),
        None => Some(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice() -> Control {
        let options = ["Off", "Static", "Colour cycle"].map(String::from).to_vec();
        Control::new(
            "logo.effect",
            "Effect",
            Kind::Choice {
                options,
                index: None,
            },
        )
    }

    fn slider() -> Control {
        let kind = Kind::Slider {
            value: f32::NAN,
            min: 1.0,
            max: 20.0,
            step: 0.5,
            unit: "s".into(),
        };
        Control::new("logo.period", "Period", kind)
    }

    #[test]
    fn values_round_trip_and_choices_go_by_label() {
        let effect = choice();
        let period = slider();
        for (value, control) in [
            (Value::Color([0x00, 0x5f, 0xff]), None),
            (Value::Number(2.5), Some(&period)),
            (Value::Bool(true), None),
            (Value::Index(1), Some(&effect)),
        ] {
            let text = encode(&value, control).unwrap();
            assert_eq!(decode(&text, control), Some(value), "{text}");
        }
        assert_eq!(
            encode(&Value::Index(1), Some(&effect)).unwrap(),
            "choice:Static"
        );
        assert_eq!(
            encode(&Value::Color([0, 0x5f, 0xff]), None).unwrap(),
            "color:005fff"
        );
        // the list changed: the label is found where it is now, or skipped when it's gone
        let mut moved = choice();
        moved.kind = Kind::Choice {
            options: ["Static", "Off"].map(String::from).to_vec(),
            index: None,
        };
        assert_eq!(decode("choice:Static", Some(&moved)), Some(Value::Index(0)));
        assert_eq!(decode("choice:Breathing", Some(&effect)), None);
    }

    #[test]
    fn values_that_cant_be_kept_or_trusted_are_left_out() {
        assert_eq!(encode(&Value::Trigger, None), None);
        assert_eq!(encode(&Value::LedCount(60), None), None);
        assert_eq!(encode(&Value::Number(f32::NAN), None), None);
        assert_eq!(encode(&Value::Index(0), None), None);
        let period = slider();
        for text in [
            "number:NaN",
            "number:inf",
            "number:99",
            "color:12345",
            "color:zzzzzz",
            "x:1",
            "choice:Off",
        ] {
            assert_eq!(decode(text, Some(&period)), None, "{text}");
        }
    }

    #[test]
    fn changes_follow_the_drivers_order_not_the_files() {
        let mut r = Restore::default();
        let volatile = ["logo.effect", "logo.color", "logo.period"];
        let controls = [choice(), slider()];
        r.record(&volatile, "logo.period", &Value::Number(4.0), &controls);
        r.record(&volatile, "logo.color", &Value::Color([1, 2, 3]), &controls);
        r.record(&volatile, "logo.effect", &Value::Index(2), &controls);
        r.record(&volatile, "sidetone", &Value::Number(50.0), &controls);
        let ids: Vec<_> = r
            .changes(&volatile, &controls)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, volatile);
    }

    #[test]
    fn a_restore_is_due_on_power_on_and_on_divergence_only_once_armed() {
        let t = Instant::now();
        let s = |secs| t + Duration::from_secs(secs);
        let mut r = Restore::default();
        assert!(!r.due(Reconnect::PoweredOn, s(0)), "nothing saved");
        r.record(&["a"], "a", &Value::Bool(true), &[]);
        assert!(!r.due(Reconnect::PoweredOn, s(0)), "toggle off");
        r.set_on(true);
        assert!(r.due(Reconnect::PoweredOn, s(0)));
        assert!(!r.due(Reconnect::PoweredOn, s(5)), "within 10 s");
        // a power-on arms the divergence check once; the restore it allows disarms it
        assert!(r.due(Reconnect::Diverged, s(20)));
        assert!(!r.due(Reconnect::Diverged, s(40)));
        assert!(!r.due(Reconnect::Diverged, s(60)));
        // a user write arms it again
        r.record(&["a"], "a", &Value::Bool(false), &[]);
        assert!(r.due(Reconnect::Diverged, s(80)));
        assert!(!r.due(Reconnect::Diverged, s(100)));
    }

    #[test]
    fn the_toggle_saves_the_values_and_off_removes_them() {
        let id = "test:restore-toggle";
        let mut r = Restore::load(id);
        r.record(&["a"], "a", &Value::Bool(true), &[]);
        assert!(!r.dirty, "nothing is saved while off");
        r.set_on(true);
        r.save(id);
        let loaded = Restore::load(id);
        assert!(loaded.on);
        assert_eq!(loaded.saved.get("a").map(String::as_str), Some("bool:true"));
        r.set_on(false);
        r.save(id);
        assert!(config::load_in(config::SETTINGS, id).is_empty());
    }
}
