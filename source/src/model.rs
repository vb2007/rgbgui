//! Device model: every driver describes what its device can do as a list of typed controls.

use std::io;

pub type Rgb = [u8; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKind {
    Keyboard,
    Mouse,
    Headset,
    Motherboard,
    Gpu,
    Ram,
    Other,
}

/// One key of a per-key layout, positioned in key units.
#[derive(Clone, Debug, PartialEq)]
pub struct Key {
    pub label: String,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub led_index: usize,
}

/// A control's type, its constraints and its current value.
/// A lighting mode is a `Choice`; its parameters are ordinary controls that follow it,
/// and the driver returns a different list when the mode changes.
///
/// Most of this hardware can't report its state, so colours, choices, toggles, slider and
/// per-key values, and LED colours can be unknown until the user sets them: `None`, or NaN
/// for numbers. Never invent a value the device didn't report.
#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Color(Option<Rgb>),
    Choice {
        options: Vec<String>,
        index: Option<usize>,
    },
    Slider {
        /// NaN when unknown.
        value: f32,
        min: f32,
        max: f32,
        step: f32,
        unit: String,
    },
    Toggle(Option<bool>),
    Action,
    Readout(String),
    /// `colors` is indexed by `led_index`.
    PerKey {
        keys: Vec<Key>,
        colors: Vec<Option<Rgb>>,
    },
    /// One number per key, indexed by `led_index` (actuation point, rapid-trigger sensitivity).
    /// NaN means unknown (write-only firmware). With `options`, values are option indices
    /// (a per-key mode) and `min`, `max` and `step` are ignored.
    PerKeyValue {
        keys: Vec<Key>,
        values: Vec<f32>,
        min: f32,
        max: f32,
        step: f32,
        unit: String,
        options: Vec<String>,
    },
    Strip {
        led_count: usize,
        max_leds: usize,
        colors: Vec<Option<Rgb>>,
    },
    /// `buttons[i] = (name, index into actions)`.
    ButtonMap {
        buttons: Vec<(String, usize)>,
        actions: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Control {
    /// Stable and unique within its device.
    pub id: String,
    pub label: String,
    /// Section heading in the UI.
    pub group: Option<String>,
    pub enabled: bool,
    pub kind: Kind,
}

impl Control {
    pub fn new(id: &str, label: &str, kind: Kind) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            group: None,
            enabled: true,
            kind,
        }
    }

    pub fn group(mut self, group: &str) -> Self {
        self.group = Some(group.into());
        self
    }

    /// Checks `value` against this control's constraints and stores it.
    /// Drivers that cache state can call this before writing to the device.
    pub fn apply(&mut self, value: &Value) -> io::Result<()> {
        match (&mut self.kind, value) {
            (Kind::Color(c), Value::Color(v)) => *c = Some(*v),
            (Kind::Choice { options, index }, Value::Index(i)) if *i < options.len() => {
                *index = Some(*i)
            }
            (
                Kind::Slider {
                    value,
                    min,
                    max,
                    step,
                    ..
                },
                Value::Number(v),
            ) if snap(*v, *min, *max, *step).is_some() => {
                *value = snap(*v, *min, *max, *step).unwrap()
            }
            (
                Kind::PerKeyValue {
                    values,
                    min,
                    max,
                    step,
                    options,
                    ..
                },
                Value::KeyValue(i, v),
            ) if *i < values.len() => {
                values[*i] = if options.is_empty() {
                    snap(*v, *min, *max, *step)
                } else {
                    (*v >= 0.0 && v.fract() == 0.0 && (*v as usize) < options.len()).then_some(*v)
                }
                .ok_or_else(|| invalid(format!("{value:?} is not valid for control {}", self.id)))?
            }
            (Kind::Toggle(b), Value::Bool(v)) => *b = Some(*v),
            (Kind::Action, Value::Trigger) => {}
            (Kind::PerKey { colors, .. } | Kind::Strip { colors, .. }, Value::LedColor(i, c))
                if *i < colors.len() =>
            {
                colors[*i] = Some(*c)
            }
            (
                Kind::Strip {
                    led_count,
                    max_leds,
                    colors,
                },
                Value::LedCount(n),
            ) if *n <= *max_leds => {
                *led_count = *n;
                colors.resize(*n, None); // new LEDs are unknown
            }
            (Kind::ButtonMap { buttons, actions }, Value::Binding(b, a))
                if *b < buttons.len() && *a < actions.len() =>
            {
                buttons[*b].1 = *a
            }
            _ => {
                return Err(invalid(format!(
                    "{value:?} is not valid for control {}",
                    self.id
                )));
            }
        }
        Ok(())
    }
}

/// A change sent from the UI: the dynamic part of a `Kind`.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Color(Rgb),
    Index(usize),
    Number(f32),
    Bool(bool),
    Trigger,
    /// For `PerKey` the index is the key's `led_index`.
    LedColor(usize, Rgb),
    /// (led_index, value) for `PerKeyValue`.
    KeyValue(usize, f32),
    LedCount(usize),
    /// (button index, action index)
    Binding(usize, usize),
}

/// A finite value in `min..=max`, snapped to `step` from `min`.
fn snap(v: f32, min: f32, max: f32, step: f32) -> Option<f32> {
    if !v.is_finite() || v < min || v > max {
        return None;
    }
    let snapped = if step > 0.0 {
        min + ((v - min) / step).round() * step
    } else {
        v
    };
    Some(snapped.min(max))
}

/// Finds control `id` and applies `value` to it.
pub fn apply(controls: &mut [Control], id: &str, value: &Value) -> io::Result<()> {
    controls
        .iter_mut()
        .find(|c| c.id == id)
        .ok_or_else(|| invalid(format!("no control {id}")))?
        .apply(value)
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

/// One connected device. Drivers are created by `devices::detect` and then used only
/// from the I/O worker thread.
pub trait Device: Send {
    /// Stable id: `"<driver>:<vid:pid or adapter>"`.
    fn id(&self) -> String;
    fn name(&self) -> String;
    fn kind(&self) -> DeviceKind;
    /// The current controls, read back from the device where it can report them.
    /// Open the device node here or in `set`, not in `probe`, so that a permission
    /// error shows on the device instead of hiding it.
    fn controls(&mut self) -> io::Result<Vec<Control>>;
    /// Writes one change. The worker calls `controls` afterwards.
    fn set(&mut self, control: &str, value: &Value) -> io::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slider() -> Control {
        let kind = Kind::Slider {
            value: 800.0,
            min: 100.0,
            max: 25600.0,
            step: 50.0,
            unit: "dpi".into(),
        };
        Control::new("dpi", "DPI", kind)
    }

    #[test]
    fn slider_snaps_to_step_and_rejects_out_of_range() {
        let mut c = slider();
        c.apply(&Value::Number(1234.0)).unwrap();
        assert_eq!(c.kind, slider_with(1250.0));
        assert!(c.apply(&Value::Number(25601.0)).is_err());
        assert!(c.apply(&Value::Number(f32::NAN)).is_err());
        assert_eq!(c.kind, slider_with(1250.0));
    }

    fn slider_with(v: f32) -> Kind {
        Kind::Slider {
            value: v,
            min: 100.0,
            max: 25600.0,
            step: 50.0,
            unit: "dpi".into(),
        }
    }

    #[test]
    fn strip_count_resizes_colors_and_bounds_indices() {
        let mut c = Control::new(
            "s",
            "Strip",
            Kind::Strip {
                led_count: 2,
                max_leds: 4,
                colors: vec![Some([1, 1, 1]), None],
            },
        );
        assert!(c.apply(&Value::LedColor(2, [9, 9, 9])).is_err());
        c.apply(&Value::LedCount(4)).unwrap();
        c.apply(&Value::LedColor(2, [9, 9, 9])).unwrap();
        // unknown LEDs stay unknown, new ones start unknown, set ones become known
        assert_eq!(
            c.kind,
            Kind::Strip {
                led_count: 4,
                max_leds: 4,
                colors: vec![Some([1, 1, 1]), None, Some([9, 9, 9]), None]
            }
        );
        assert!(c.apply(&Value::LedCount(5)).is_err());
    }

    #[test]
    fn wrong_value_type_and_read_only_are_refused() {
        let mut controls = vec![
            slider(),
            Control::new("fw", "Firmware", Kind::Readout("1.0".into())),
        ];
        assert!(apply(&mut controls, "dpi", &Value::Bool(true)).is_err());
        assert!(apply(&mut controls, "fw", &Value::Trigger).is_err());
        assert!(apply(&mut controls, "nope", &Value::Trigger).is_err());
    }

    #[test]
    fn per_key_value_snaps_or_takes_option_index() {
        let kind = |options: &[&str]| Kind::PerKeyValue {
            keys: vec![],
            values: vec![f32::NAN; 2],
            min: 0.1,
            max: 4.0,
            step: 0.1,
            unit: "mm".into(),
            options: options.iter().map(|s| s.to_string()).collect(),
        };
        let mut c = Control::new("act", "Actuation", kind(&[]));
        c.apply(&Value::KeyValue(1, 2.04)).unwrap();
        let Kind::PerKeyValue { values, .. } = &c.kind else {
            panic!()
        };
        assert!(values[0].is_nan() && (values[1] - 2.0).abs() < 1e-6);
        assert!(c.apply(&Value::KeyValue(1, 4.1)).is_err());
        assert!(c.apply(&Value::KeyValue(2, 1.0)).is_err());

        let mut c = Control::new("mode", "Key mode", kind(&["Normal", "RT", "DKS"]));
        c.apply(&Value::KeyValue(0, 2.0)).unwrap();
        assert!(c.apply(&Value::KeyValue(0, 3.0)).is_err());
        assert!(c.apply(&Value::KeyValue(0, 0.5)).is_err());
    }

    #[test]
    fn unknown_values_become_known_when_set() {
        let mut controls = vec![
            Control::new("c", "Colour", Kind::Color(None)),
            Control::new(
                "m",
                "Mode",
                Kind::Choice {
                    options: vec!["A".into(), "B".into()],
                    index: None,
                },
            ),
            Control::new("t", "On", Kind::Toggle(None)),
        ];
        apply(&mut controls, "c", &Value::Color([1, 2, 3])).unwrap();
        apply(&mut controls, "m", &Value::Index(1)).unwrap();
        apply(&mut controls, "t", &Value::Bool(false)).unwrap();
        assert_eq!(controls[0].kind, Kind::Color(Some([1, 2, 3])));
        assert_eq!(
            controls[1].kind,
            Kind::Choice {
                options: vec!["A".into(), "B".into()],
                index: Some(1)
            }
        );
        assert_eq!(controls[2].kind, Kind::Toggle(Some(false)));
    }
}
