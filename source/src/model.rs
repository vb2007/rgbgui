//! Device model: every driver describes what its device can do as a list of typed controls.

use std::io;
use std::time::Duration;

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
        /// 0: the count is fixed, and the driver refuses every `Value::LedCount`.
        max_leds: usize,
        colors: Vec<Option<Rgb>>,
    },
    /// What each key or button does: a keyboard layer, or a mouse's buttons in a simple
    /// layout. Indexed by position in `keys`; `led_index` is ignored here.
    KeyMap {
        keys: Vec<Key>,
        /// Parallel to `keys`; `None` = unknown.
        actions: Vec<Option<Action>>,
        /// The device's named actions. Keep the names short and unique: they show on 1u keys.
        /// Include codes read from the device that have no name ("System 0D 02 01"), so they
        /// show and survive. `Action::Named` is a position in this list and writes are queued,
        /// so the list is append-only for the life of the device: never remove or reorder.
        options: Vec<String>,
        /// Most usages one `Action::Keys` may hold.
        max_keys: usize,
    },
    /// The device's macro slots.
    Macros {
        macros: Vec<Macro>,
        /// The step types this device can store.
        steps: Vec<StepKind>,
        /// Mouse buttons a `Step::Button` may name: 1..=buttons.
        buttons: u8,
        /// Encoded bytes one macro may use.
        max_bytes: usize,
        /// Encoded bytes all macros together may use. Unread slots count as 0 here, so a
        /// driver with a shared pool subtracts their bytes from this itself. 0: no slot can be
        /// read, so none can be changed. `usize::MAX`: no limit but `max_bytes`.
        max_total: usize,
        /// The driver never replaces a slot it couldn't read, so the page takes no steps for it.
        keeps_unread: bool,
        /// The driver refuses to empty a macro that a key or button runs, and says which one, so
        /// the page doesn't ask first.
        keeps_bound: bool,
        /// The driver's encoder size, for a live "N of M bytes" while editing.
        size: MacroSize,
    },
    /// A screen's stored picture slots. Uploads can't be read back, so there is no current
    /// value; `enabled` is false while the device cools down after an upload.
    Picture {
        width: u16,
        height: u16,
        /// One name per stored slot ("Picture 1").
        slots: Vec<String>,
        clearing: Clearing,
    },
    /// A screen's one animation. Like `Picture` it can't be read back. An upload runs for
    /// minutes in the background; `Value::Trigger` cancels it.
    Animation {
        width: u16,
        height: u16,
        /// Most frames one upload may have, and about how long each takes.
        max_frames: usize,
        frame_time: Duration,
        /// While an upload runs: how much is sent, of how much, and how many frames that is.
        progress: Option<(usize, usize, usize)>,
        /// How the last upload ended; empty before the first.
        note: String,
    },
    /// A grid of choices per key, such as a DKS trigger map (rows: actions, columns: stages).
    /// Indexed by position in `keys`; `led_index` is ignored here.
    KeyGrid {
        keys: Vec<Key>,
        rows: Vec<String>,
        cols: Vec<String>,
        /// What a cell can be; cells hold indices into this.
        options: Vec<String>,
        /// Parallel to `cols`: the option indices each column accepts; empty (or missing) = all.
        allowed: Vec<Vec<usize>>,
        /// Parallel to `keys`: `rows × cols` option indices, row-major (`r * cols.len() + c`).
        /// `None` = unknown (write-only firmware).
        values: Vec<Option<Vec<u8>>>,
    },
}

/// What a key or button does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// An index into the control's `options`.
    Named(usize),
    /// HID usages (`page << 16 | id`) pressed together: a chord such as Ctrl+C
    /// (`[0x0007_00E0, 0x0007_0006]`, modifiers are page 7 E0..E7), or one consumer usage
    /// (page 0x0C). A device refuses what it can't encode.
    Keys(Vec<u32>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Macro {
    /// A host-side label ("Macro 3"); neither device stores names.
    pub name: String,
    /// Times to play; `None` when the device has no repeat count (never "unknown": an unread
    /// macro has `steps: None`).
    pub repeat: Option<u16>,
    /// `None` = not read from the device.
    pub steps: Option<Vec<Step>>,
    /// Whether any key or button is bound to this macro, so the UI can warn before emptying it.
    /// `false` also when the driver hasn't read its keymaps yet.
    pub bound: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// A HID usage, `page << 16 | id`: page 7 (0x04..=0xE7) for keys, page 0x0C for consumer
    /// keys. Anything else is refused (`valid_usage`).
    Key { usage: u32, down: bool },
    /// HID Button page numbering: 1 = primary (left), 2 = secondary (right), 3 = middle,
    /// 4 = back, 5 = forward.
    Button { button: u8, down: bool },
    /// Milliseconds.
    Delay(u32),
    /// Relative pointer motion, HID signs: `dx` > 0 moves right, `dy` > 0 moves down.
    Move { dx: i16, dy: i16 },
    /// HID wheel signs: `dy` > 0 scrolls up (away from the user), `dx` > 0 scrolls right.
    Scroll { dx: i8, dy: i8 },
}

/// Whether a HID usage is one this model handles: a page-7 key (0x04 A ..= 0xE7 R Win, the
/// range keyboards encode) or a page-0x0C consumer key. Drivers write page-7 ids as raw code
/// bytes, where 0x00..=0x03 and 0xE8.. mean other records (delays, mouse events).
pub fn valid_usage(usage: u32) -> bool {
    match usage >> 16 {
        0x07 => (0x04..=0xE7).contains(&(usage & 0xFFFF)),
        0x0C => true,
        _ => false,
    }
}

/// The step types a device supports. `Consumer` is a `Step::Key` on page 0x0C.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepKind {
    Key,
    Consumer,
    Button,
    Delay,
    Move,
    Scroll,
}

impl Step {
    /// `Key` steps on page 0x0C are `Consumer`. The kind says nothing about validity: `apply`
    /// also checks usages and button numbers.
    pub fn kind(&self) -> StepKind {
        match self {
            Step::Key { usage, .. } if usage >> 16 == 0x0C => StepKind::Consumer,
            Step::Key { .. } => StepKind::Key,
            Step::Button { .. } => StepKind::Button,
            Step::Delay(_) => StepKind::Delay,
            Step::Move { .. } => StepKind::Move,
            Step::Scroll { .. } => StepKind::Scroll,
        }
    }
}

/// A driver's encoded-size function. Compared by address, so `Kind` can stay `PartialEq`.
#[derive(Clone, Copy)]
pub struct MacroSize(pub fn(&[Step]) -> usize);

impl PartialEq for MacroSize {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::fn_addr_eq(self.0, other.0)
    }
}

impl std::fmt::Debug for MacroSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MacroSize")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Control {
    /// Stable and unique within its device.
    pub id: String,
    /// Short, one or two lines in the label column: explanations go in `help`.
    pub label: String,
    /// Section heading in the UI.
    pub group: Option<String>,
    pub enabled: bool,
    /// Why a disabled control is off, in lowercase like an error message. The UI shows each
    /// reason once, at the top of the group; screen readers also hear it in the name of each
    /// color, choice, slider, toggle and action. A key map shows it in the line under its keys
    /// instead; readouts and the other large editors only get the note at the top of the group.
    pub unavailable: Option<String>,
    /// What the control does or costs, in sentences: shown in full under its row.
    pub help: Option<String>,
    pub kind: Kind,
    /// For an irreversible Action: what it does that can't be undone. The UI asks before it
    /// sends the trigger.
    pub confirm: Option<String>,
}

impl Control {
    pub fn new(id: &str, label: &str, kind: Kind) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            group: None,
            enabled: true,
            unavailable: None,
            help: None,
            kind,
            confirm: None,
        }
    }

    pub fn group(mut self, group: &str) -> Self {
        self.group = Some(group.into());
        self
    }

    pub fn help(mut self, help: &str) -> Self {
        self.help = Some(help.into());
        self
    }

    /// Disables the control when there is a reason to.
    pub fn unavailable(mut self, why: Option<&str>) -> Self {
        if let Some(why) = why {
            self.enabled = false;
            self.unavailable = Some(why.into());
        }
        self
    }

    pub fn confirm(mut self, consequence: &str) -> Self {
        self.confirm = Some(consequence.into());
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
                .ok_or_else(|| invalid(bad_value(&self.label)))?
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
            (
                Kind::KeyMap {
                    keys,
                    actions,
                    options,
                    max_keys,
                },
                Value::Action(i, action),
            ) if *i < keys.len()
                && *i < actions.len()
                && match action {
                    Action::Named(n) => *n < options.len(),
                    Action::Keys(usages) => {
                        (1..=*max_keys).contains(&usages.len())
                            && usages.iter().all(|u| valid_usage(*u))
                    }
                } =>
            {
                actions[*i] = Some(action.clone())
            }
            (
                Kind::Macros {
                    macros,
                    steps,
                    buttons,
                    max_bytes,
                    max_total,
                    keeps_unread,
                    keeps_bound: _,
                    size,
                },
                Value::Macro(i, new),
            ) if *i < macros.len() => {
                let bad_step = |s: &Step| match s {
                    Step::Key { usage, .. } if !valid_usage(*usage) => {
                        Some(format!("usage {usage:#x} isn't a key or consumer key"))
                    }
                    Step::Button { button, .. } if *button == 0 || button > buttons => {
                        Some(format!(
                            "the app can only store mouse buttons 1 to {buttons}; change or \
                             delete the step with button {button}"
                        ))
                    }
                    s if !steps.contains(&s.kind()) => {
                        Some(format!("{:?} steps aren't supported", s.kind()))
                    }
                    // A zero scroll encodes to nothing (the G502 drops it); a zero move is a
                    // real op on both devices, so it stays allowed.
                    Step::Scroll { dx: 0, dy: 0 } => {
                        Some("a scroll step needs a distance".to_string())
                    }
                    _ => None,
                };
                // validate everything before the driver's size fn sees the steps
                let problem = match (
                    &new.steps,
                    new.repeat.is_some(),
                    macros[*i].repeat.is_some(),
                ) {
                    (None, ..) => Some("a macro without steps".to_string()),
                    (_, true, false) => Some("a repeat count this device doesn't have".to_string()),
                    (_, false, true) => {
                        Some("no repeat count, which this device needs".to_string())
                    }
                    (Some(new_steps), ..) => new_steps.iter().find_map(bad_step).or_else(|| {
                        let bytes = size.0(new_steps);
                        let others: usize = macros
                            .iter()
                            .enumerate()
                            .filter(|(j, _)| j != i)
                            .filter_map(|(_, m)| m.steps.as_deref().map(size.0))
                            .fold(0usize, usize::saturating_add);
                        // saturating: a driver's size fn must not be able to panic apply
                        let total = others.saturating_add(bytes);
                        if *max_total == 0 {
                            Some(
                                "the app can't read any macro on this device, so it changes none"
                                    .to_string(),
                            )
                        } else if *keeps_unread && macros[*i].steps.is_none() {
                            Some("it holds a macro the app can't show, so it stays".to_string())
                        } else if bytes > *max_bytes {
                            Some(format!("{bytes} bytes, the limit is {max_bytes}"))
                        } else if total > *max_total {
                            Some(format!(
                                "{total} bytes in all macros, the limit is {max_total}"
                            ))
                        } else {
                            None
                        }
                    }),
                };
                if let Some(problem) = problem {
                    return Err(invalid(format!(
                        "macro {i} for control {}: {problem}",
                        self.id
                    )));
                }
                // `bound` comes from the driver's keymaps, not from the UI
                macros[*i] = Macro {
                    bound: macros[*i].bound,
                    ..new.clone()
                };
            }
            // write-only: checked here, stored only on the device
            (
                Kind::Picture {
                    width,
                    height,
                    slots,
                    ..
                },
                Value::Picture(slot, pixels),
            ) if *slot < slots.len() && pixels.len() == *width as usize * *height as usize => {}
            (
                Kind::Animation {
                    width,
                    height,
                    max_frames,
                    ..
                },
                Value::Animation(frames, delay),
            ) => {
                let size = usize::from(*width) * usize::from(*height);
                if !(2..=*max_frames).contains(&frames.len())
                    || *delay == 0
                    || frames.iter().any(|f| f.len() != size)
                {
                    return Err(invalid(format!(
                        "control {} takes 2 to {max_frames} frames of {width} × {height}",
                        self.id
                    )));
                }
            }
            (Kind::Animation { .. }, Value::Trigger) => {}
            (
                Kind::KeyGrid {
                    keys,
                    rows,
                    cols,
                    options,
                    allowed,
                    values,
                },
                Value::KeyGrid(i, cells),
            ) if *i < keys.len()
                && *i < values.len()
                && cells.len() == rows.len() * cols.len()
                && cells.iter().enumerate().all(|(n, &c)| {
                    let c = usize::from(c);
                    let column = allowed.get(n % cols.len()).map_or(&[][..], Vec::as_slice);
                    c < options.len() && (column.is_empty() || column.contains(&c))
                }) =>
            {
                values[*i] = Some(cells.clone())
            }
            _ => {
                return Err(invalid(bad_value(&self.label)));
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
    /// (key index in `KeyMap::keys`, action)
    Action(usize, Action),
    /// Replaces one macro slot.
    Macro(usize, Macro),
    /// (slot, width × height pixels, row-major `y * width + x`, already scaled) for `Picture`.
    Picture(usize, Vec<Rgb>),
    /// (frames, each like `Picture`'s pixels; ms from one to the next) for `Animation`.
    Animation(Vec<Vec<Rgb>>, u8),
    /// (key index in `KeyGrid::keys`, `rows × cols` option indices, row-major)
    KeyGrid(usize, Vec<u8>),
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

/// Short unique names for HID usages (`page << 16 | id`): keyboard keys (page 7) and common
/// consumer keys (page 0x0C). For key pickers, chords and macro steps.
pub const USAGES: &[(u32, &str)] = &[
    (0x0007_0004, "A"),
    (0x0007_0005, "B"),
    (0x0007_0006, "C"),
    (0x0007_0007, "D"),
    (0x0007_0008, "E"),
    (0x0007_0009, "F"),
    (0x0007_000A, "G"),
    (0x0007_000B, "H"),
    (0x0007_000C, "I"),
    (0x0007_000D, "J"),
    (0x0007_000E, "K"),
    (0x0007_000F, "L"),
    (0x0007_0010, "M"),
    (0x0007_0011, "N"),
    (0x0007_0012, "O"),
    (0x0007_0013, "P"),
    (0x0007_0014, "Q"),
    (0x0007_0015, "R"),
    (0x0007_0016, "S"),
    (0x0007_0017, "T"),
    (0x0007_0018, "U"),
    (0x0007_0019, "V"),
    (0x0007_001A, "W"),
    (0x0007_001B, "X"),
    (0x0007_001C, "Y"),
    (0x0007_001D, "Z"),
    (0x0007_001E, "1"),
    (0x0007_001F, "2"),
    (0x0007_0020, "3"),
    (0x0007_0021, "4"),
    (0x0007_0022, "5"),
    (0x0007_0023, "6"),
    (0x0007_0024, "7"),
    (0x0007_0025, "8"),
    (0x0007_0026, "9"),
    (0x0007_0027, "0"),
    (0x0007_0028, "Enter"),
    (0x0007_0029, "Esc"),
    (0x0007_002A, "Bksp"),
    (0x0007_002B, "Tab"),
    (0x0007_002C, "Space"),
    (0x0007_002D, "-"),
    (0x0007_002E, "="),
    (0x0007_002F, "["),
    (0x0007_0030, "]"),
    (0x0007_0031, "\\"),
    (0x0007_0032, "Non-US #"),
    (0x0007_0033, ";"),
    (0x0007_0034, "'"),
    (0x0007_0035, "`"),
    (0x0007_0036, ","),
    (0x0007_0037, "."),
    (0x0007_0038, "/"),
    (0x0007_0039, "Caps"),
    (0x0007_003A, "F1"),
    (0x0007_003B, "F2"),
    (0x0007_003C, "F3"),
    (0x0007_003D, "F4"),
    (0x0007_003E, "F5"),
    (0x0007_003F, "F6"),
    (0x0007_0040, "F7"),
    (0x0007_0041, "F8"),
    (0x0007_0042, "F9"),
    (0x0007_0043, "F10"),
    (0x0007_0044, "F11"),
    (0x0007_0045, "F12"),
    (0x0007_0046, "PrtSc"),
    (0x0007_0047, "ScrLk"),
    (0x0007_0048, "Pause"),
    (0x0007_0049, "Ins"),
    (0x0007_004A, "Home"),
    (0x0007_004B, "PgUp"),
    (0x0007_004C, "Del"),
    (0x0007_004D, "End"),
    (0x0007_004E, "PgDn"),
    (0x0007_004F, "Right"),
    (0x0007_0050, "Left"),
    (0x0007_0051, "Down"),
    (0x0007_0052, "Up"),
    (0x0007_0053, "NumLk"),
    (0x0007_0054, "KP /"),
    (0x0007_0055, "KP *"),
    (0x0007_0056, "KP -"),
    (0x0007_0057, "KP +"),
    (0x0007_0058, "KP Enter"),
    (0x0007_0059, "KP 1"),
    (0x0007_005A, "KP 2"),
    (0x0007_005B, "KP 3"),
    (0x0007_005C, "KP 4"),
    (0x0007_005D, "KP 5"),
    (0x0007_005E, "KP 6"),
    (0x0007_005F, "KP 7"),
    (0x0007_0060, "KP 8"),
    (0x0007_0061, "KP 9"),
    (0x0007_0062, "KP 0"),
    (0x0007_0063, "KP ."),
    (0x0007_0064, "Non-US \\"),
    (0x0007_0065, "Menu"),
    (0x0007_0068, "F13"),
    (0x0007_0069, "F14"),
    (0x0007_006A, "F15"),
    (0x0007_006B, "F16"),
    (0x0007_006C, "F17"),
    (0x0007_006D, "F18"),
    (0x0007_006E, "F19"),
    (0x0007_006F, "F20"),
    (0x0007_0070, "F21"),
    (0x0007_0071, "F22"),
    (0x0007_0072, "F23"),
    (0x0007_0073, "F24"),
    (0x0007_00E0, "L Ctrl"),
    (0x0007_00E1, "L Shift"),
    (0x0007_00E2, "L Alt"),
    (0x0007_00E3, "L Win"),
    (0x0007_00E4, "R Ctrl"),
    (0x0007_00E5, "R Shift"),
    (0x0007_00E6, "R Alt"),
    (0x0007_00E7, "R Win"),
    (0x000C_006F, "Bright +"),
    (0x000C_0070, "Bright -"),
    (0x000C_00B5, "Next"),
    (0x000C_00B6, "Prev"),
    (0x000C_00B7, "Stop"),
    (0x000C_00CD, "Play"),
    (0x000C_00E2, "Mute"),
    (0x000C_00E9, "Vol +"),
    (0x000C_00EA, "Vol -"),
    (0x000C_0183, "Media"),
    (0x000C_018A, "Mail"),
    (0x000C_0192, "Calc"),
    (0x000C_0194, "Files"),
    (0x000C_0221, "Search"),
    (0x000C_0223, "Web"),
    (0x000C_0224, "Back"),
    (0x000C_0225, "Forward"),
];

/// The short name of a HID usage, if `USAGES` has one.
pub fn usage_name(usage: u32) -> Option<&'static str> {
    USAGES
        .iter()
        .find(|(u, _)| *u == usage)
        .map(|(_, name)| *name)
}

/// Finds control `id` and applies `value` to it.
pub fn apply(controls: &mut [Control], id: &str, value: &Value) -> io::Result<()> {
    controls
        .iter_mut()
        .find(|c| c.id == id)
        .ok_or_else(|| invalid(format!("no control {id}")))?
        .apply(value)
}

/// Without the value: a macro's has every key in it, a picture's every pixel (#572).
fn bad_value(label: &str) -> String {
    format!("{label} can't take this value")
}

fn invalid(msg: String) -> io::Error {
    refusal(io::ErrorKind::InvalidInput, msg)
}

/// Marks an error as a refusal: the change wasn't made, and the device is fine (#511).
#[derive(Debug)]
struct Refusal(String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refusal {}

/// The error for a change a driver refuses. The page shows it as "Not changed", not as a device
/// error, so use it only where nothing was written to the device for this change yet; after a
/// write, see `after_write`. The last guards below a driver (which opcode or register may be
/// written at all) don't use it: one that trips means a bug, and can come after a write.
pub fn refusal(kind: io::ErrorKind, why: impl Into<String>) -> io::Error {
    io::Error::new(kind, Refusal(why.into()))
}

/// Whether `refusal` made `e`. Its kind says nothing: the system's own errors have the same.
pub fn is_refusal(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|e| e.is::<Refusal>())
}

/// `e` where something was already written for the same change: no longer a refusal.
pub fn after_write(e: io::Error) -> io::Error {
    match is_refusal(&e) {
        true => io::Error::new(e.kind(), e.to_string()),
        false => e,
    }
}

/// A lighting scene shown on every device at once (#76). `TwoColour` is a loop between two
/// colours.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Scene {
    Off,
    Static(Rgb),
    Rainbow,
    TwoColour(Rgb, Rgb),
}

/// How close a device's plan comes to a scene.
#[derive(Clone, Debug, PartialEq)]
pub enum Fit {
    Exact,
    /// What differs and why, for the user.
    Close(String),
    /// Why the device can't show it.
    Unsupported(String),
}

/// The control changes that show a scene on one device, in order.
#[derive(Clone, Debug, PartialEq)]
pub struct ScenePlan {
    pub changes: Vec<(String, Value)>,
    pub fit: Fit,
    /// About how long the device paces this plan's writes (zero for one that doesn't): a
    /// scene applies the cheaper plans first, so a quick device never waits behind a slow one.
    pub cost: Duration,
}

impl ScenePlan {
    pub fn exact(changes: Vec<(String, Value)>) -> Self {
        Self {
            changes,
            fit: Fit::Exact,
            cost: Duration::ZERO,
        }
    }
    pub fn close(changes: Vec<(String, Value)>, why: &str) -> Self {
        Self {
            fit: Fit::Close(why.into()),
            ..Self::exact(changes)
        }
    }
    pub fn unsupported(why: &str) -> Self {
        Self {
            fit: Fit::Unsupported(why.into()),
            ..Self::exact(Vec::new())
        }
    }
}

/// What a read found that this app didn't write (`Device::take_changed`), the graver one last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Changed {
    /// Something stored on the device isn't what its page showed.
    Contents,
    /// Another unit is connected now, or one that can't be told from another.
    OtherDevice,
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
    /// Whether the device behind the open handle was unplugged: that handle never works again,
    /// even with the device back (#367). Sends and opens nothing. Without an open handle it's true
    /// for a driver that `tells_changes`: `set` would open whatever is connected by now.
    /// The worker asks before a scene and before a change that takes effect at once, and calls
    /// `controls` first when it's true; a save or press fails instead (`worker::at_once`).
    fn gone(&self) -> bool {
        false
    }
    /// Writes one change. The worker calls `controls` afterwards.
    fn set(&mut self, control: &str, value: &Value) -> io::Result<()>;
    /// What quitting the app now would lose, as shown to the user after the device's name:
    /// edits kept until a save or apply. Lighting doesn't count, or a scene on a mouse would
    /// raise the question each time (#447). Reads nothing from the device, which may be gone.
    fn unsaved(&self) -> Option<String> {
        None
    }
    /// The changes that show `scene` here, through `set`. Never an `Action` control (save,
    /// apply, reset) and never a write to flash: a scene is a look, not a saved setting.
    fn scene(&self, _scene: &Scene) -> ScenePlan {
        ScenePlan::unsupported("no scene support yet")
    }
    /// Shows a scene's planned changes (#198). Default: one `set` per change, in order, stopping
    /// at the first failure. A driver that can write a whole look at once overrides it, with the
    /// same contract: on `Err((i, e))`, exactly `changes[..i]` reached the device, and `e` is the
    /// device's own error. Presses never reach it (`scene::run` refuses them first).
    fn apply_scene(&mut self, changes: &[(String, Value)]) -> Result<(), (usize, io::Error)> {
        for (i, (control, value)) in changes.iter().enumerate() {
            self.set(control, value).map_err(|e| (i, e))?;
        }
        Ok(())
    }
    /// Whether the device has lights at all. Scenes leave out a device without them (the
    /// sensors), rather than listing it as "not shown".
    fn has_lighting(&self) -> bool {
        true
    }
    /// Whether reading the controls takes long (a second or more): at startup such a device is
    /// read after the others, so it doesn't hold them up (#226). The list keeps its order.
    fn slow_read(&self) -> bool {
        false
    }
    /// The controls whose state the device loses when it powers off, in the order to restore
    /// them (#82): an effect before its colour. Only these are saved and restored, so never
    /// list a setting the device keeps itself (restoring it would only wear its flash).
    fn volatile_controls(&self) -> &'static [&'static str] {
        &[]
    }
    /// Whether the device came back, or lost what was written, since the last call, and how.
    /// The worker asks after each read and may then restore the saved settings.
    fn take_reconnected(&mut self) -> Option<Reconnect> {
        None
    }
    /// Whether this driver reports through `take_changed`. The worker then reads before any
    /// change sent to a dead or closed handle, not only before one that takes effect at once.
    /// The AK820 doesn't: it compares a key, macro or picture right before replacing it (#411).
    fn tells_changes(&self) -> bool {
        false
    }
    /// What the reads since the last call found changed on the device. The driver's own writes
    /// don't count, nor does what is loaded for the first time. The worker asks after each read,
    /// also a failed one, and refuses the commands sent before the page showed the change (#411).
    fn take_changed(&mut self) -> Option<Changed> {
        None
    }
    /// A blocking wait for the device's next pushed event, such as a headset coming back on
    /// (#98). The worker calls it over and over on a thread of its own and reads the device
    /// after each `Ok`, so it must use its own handle, never the one the worker reads through,
    /// and return only for an event that changes what a read shows. A handle on the same node
    /// also gets the replies to the worker's own requests: skip them, or every read would wake
    /// the worker again. An error ends the watching: the device is then read only at the UI's
    /// timed refresh. Most devices push nothing, and have no watcher.
    fn watcher(&mut self) -> Option<Watcher> {
        None
    }
    /// One slice of idle-time work (#239), such as loading keymaps that take minutes. The
    /// worker calls it only while no command is queued and no scene runs, after the queue has
    /// been quiet for half a second, taking turns between the devices with work left. Return
    /// about when `budget` is used (finish a unit that can't be split), and return at once,
    /// between two transfers, when `stop()` is true: a command is waiting. `Ok(true)`: it did
    /// work, so the worker reads `controls`, sends the state and calls again. That read can't
    /// be stopped, so it must not repeat transfers for state the driver already holds (no
    /// loading there). `Ok(false)`: it did nothing; not called again until after the next
    /// command or pushed event. A slice cut short by `stop()` that did any work still returns
    /// `Ok(true)`: the worker reads it on the device's next idle turn, after the command, the
    /// quiet time and one more call. An error is logged and counts as nothing done.
    fn background(&mut self, _budget: Duration, _stop: &dyn Fn() -> bool) -> io::Result<bool> {
        Ok(false)
    }
}

/// See `Device::watcher`.
pub type Watcher = Box<dyn FnMut() -> io::Result<()> + Send>;

/// Whether a screen's stored pictures are being emptied, in the background (#552).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Clearing {
    No,
    Running,
    /// The last one ended whole, and nothing was uploaded in the background since.
    Done,
}

/// Why a device may need its saved settings back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reconnect {
    /// It came on, or was first seen on: what it forgets is at its factory state.
    PoweredOn,
    /// What it reads back no longer matches the last write: it rebooted between two reads,
    /// or another program changed it.
    Diverged,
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
    fn a_refusal_doesnt_repeat_the_value() {
        let macros = Kind::Macros {
            macros: vec![],
            steps: vec![StepKind::Key],
            buttons: 5,
            max_bytes: 64,
            max_total: 0,
            keeps_unread: false,
            keeps_bound: false,
            size: MacroSize(|s| s.len()),
        };
        let mut controls = vec![Control::new("macros", "Macros", macros), slider()];
        let typed = Macro {
            name: "Macro 1".into(),
            repeat: None,
            steps: Some(vec![Step::Key {
                usage: 0x0007_0004,
                down: true,
            }]),
            bound: false,
        };
        // a slot that isn't there any more
        let e = apply(&mut controls, "macros", &Value::Macro(0, typed)).unwrap_err();
        assert_eq!(e.to_string(), "Macros can't take this value");
        let picture = Value::Picture(0, vec![[1, 2, 3]; 128 * 128]);
        let e = apply(&mut controls, "dpi", &picture).unwrap_err();
        assert!(e.to_string().len() < 100);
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

    fn keymap(keys: usize) -> Control {
        let key = |i: usize| Key {
            label: format!("K{i}"),
            x: i as f32,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            led_index: 0,
        };
        Control::new(
            "layer",
            "Layer 1",
            Kind::KeyMap {
                keys: (0..keys).map(key).collect(),
                actions: vec![None; keys],
                options: vec!["Default".into(), "Macro 1".into()],
                max_keys: 3,
            },
        )
    }

    #[test]
    fn keymap_takes_named_actions_and_chords_within_limits() {
        let mut c = keymap(2);
        let ctrl_c = Action::Keys(vec![0x0007_00E0, 0x0007_0006]);
        c.apply(&Value::Action(1, ctrl_c.clone())).unwrap();
        c.apply(&Value::Action(0, Action::Named(1))).unwrap();
        let Kind::KeyMap { actions, .. } = &c.kind else {
            panic!()
        };
        assert_eq!(actions, &vec![Some(Action::Named(1)), Some(ctrl_c)]);
        for bad in [
            Value::Action(2, Action::Named(0)),
            Value::Action(0, Action::Named(2)),
            Value::Action(0, Action::Keys(vec![])),
            Value::Action(0, Action::Keys(vec![0x0007_0004; 4])),
            Value::Action(0, Action::Keys(vec![0x0007_00F0])), // raw F0 is a mouse record
            Value::Action(0, Action::Keys(vec![0x0007_0000])), // raw 00 starts a delay
        ] {
            assert!(c.apply(&bad).is_err(), "{bad:?}");
        }
    }

    fn size(steps: &[Step]) -> usize {
        4 * steps.len()
    }

    fn macro_slots() -> Control {
        let slot = |steps: Option<Vec<Step>>, bound| Macro {
            name: "M".into(),
            repeat: Some(1),
            steps,
            bound,
        };
        let one = vec![
            Step::Key {
                usage: 0x0007_0004,
                down: true
            };
            2
        ]; // 8 bytes
        Control::new(
            "macros",
            "Macros",
            Kind::Macros {
                macros: vec![slot(Some(one), true), slot(None, false)],
                steps: vec![StepKind::Key, StepKind::Delay, StepKind::Button],
                buttons: 3,
                max_bytes: 16,
                max_total: 20,
                keeps_unread: false,
                keeps_bound: false,
                size: MacroSize(size),
            },
        )
    }

    #[test]
    fn a_zero_scroll_is_refused_and_a_zero_move_allowed() {
        let mut c = macro_slots();
        if let Kind::Macros { steps, .. } = &mut c.kind {
            steps.extend([StepKind::Move, StepKind::Scroll]);
        }
        let m = |step| Macro {
            name: "New".into(),
            repeat: Some(1),
            steps: Some(vec![step]),
            bound: false,
        };
        let e = c
            .apply(&Value::Macro(1, m(Step::Scroll { dx: 0, dy: 0 })))
            .unwrap_err()
            .to_string();
        assert!(e.contains("needs a distance"), "{e}");
        // A zero move is a real op (61 00 00 00 00 on the G502, an F9 record on the AK820).
        c.apply(&Value::Macro(1, m(Step::Move { dx: 0, dy: 0 })))
            .unwrap();
        // Where Scroll isn't a step kind at all, that's what the editor says.
        if let Kind::Macros { steps, .. } = &mut c.kind {
            steps.retain(|k| *k != StepKind::Scroll);
        }
        let e = c
            .apply(&Value::Macro(1, m(Step::Scroll { dx: 0, dy: 0 })))
            .unwrap_err()
            .to_string();
        assert!(e.contains("Scroll steps aren't supported"), "{e}");
    }

    /// #500: not "8 bytes in all macros, the limit is 0".
    #[test]
    fn macros_that_cant_be_read_are_the_reason_not_a_limit_of_0() {
        let mut c = macro_slots();
        if let Kind::Macros {
            macros, max_total, ..
        } = &mut c.kind
        {
            macros[0].steps = None;
            *max_total = 0;
        }
        for steps in [vec![], vec![Step::Delay(1)], vec![Step::Delay(1); 9]] {
            let new = Macro {
                name: "New".into(),
                repeat: Some(1),
                steps: Some(steps),
                bound: false,
            };
            let e = c.apply(&Value::Macro(1, new)).unwrap_err().to_string();
            assert!(e.contains("can't read any macro"), "{e}");
            assert!(!e.contains("limit"), "{e}");
        }
    }

    #[test]
    fn macros_check_kinds_sizes_repeat_and_keep_bound() {
        let mut c = macro_slots();
        let new = |steps: Vec<Step>, repeat| Macro {
            name: "New".into(),
            repeat,
            steps: Some(steps),
            bound: false,
        };
        let three = vec![Step::Delay(10); 3]; // 12 bytes: fits alone, and 8 + 12 = 20 in all
        c.apply(&Value::Macro(1, new(three.clone(), Some(2))))
            .unwrap();
        // replacing slot 0 keeps its driver-computed `bound`
        c.apply(&Value::Macro(0, new(vec![Step::Delay(1)], Some(1))))
            .unwrap();
        let Kind::Macros { macros, .. } = &c.kind else {
            panic!()
        };
        assert_eq!(
            (macros[0].bound, macros[1].steps.as_ref()),
            (true, Some(&three))
        );
        assert_eq!(macros[1].repeat, Some(2));
        c.apply(&Value::Macro(
            1,
            new(
                vec![Step::Button {
                    button: 3,
                    down: true,
                }],
                Some(1),
            ),
        ))
        .unwrap();

        let mut c = macro_slots();
        let refused = [
            (0, new(vec![Step::Delay(1); 5], Some(1))), // 20 > 16 per macro; 20 in all fits
            (1, new(vec![Step::Delay(1); 4], Some(1))), // 16 fits, but 8 + 16 > 20 in all
            (
                1,
                new(
                    vec![Step::Key {
                        usage: 0x000C_00E2,
                        down: true,
                    }],
                    Some(1),
                ),
            ), // no consumer
            (
                1,
                new(
                    vec![Step::Key {
                        usage: 0x0001_0030,
                        down: true,
                    }],
                    Some(1),
                ),
            ), // other page
            (
                1,
                new(
                    vec![Step::Key {
                        usage: 0x0007_0104,
                        down: true,
                    }],
                    Some(1),
                ),
            ), // id > 0xFF
            (
                1,
                new(
                    vec![Step::Button {
                        button: 0,
                        down: true,
                    }],
                    Some(1),
                ),
            ), // buttons are 1-based
            (
                1,
                new(
                    vec![Step::Button {
                        button: 4,
                        down: true,
                    }],
                    Some(1),
                ),
            ), // device has 3
            (1, new(vec![Step::Move { dx: 1, dy: 1 }], Some(1))), // unsupported kind
            (1, new(vec![Step::Delay(1)], None)),       // repeat missing
            (2, new(vec![Step::Delay(1)], Some(1))),    // no such slot
            (
                1,
                Macro {
                    steps: None,
                    ..new(vec![], Some(1))
                },
            ), // no steps
        ];
        for (i, m) in refused {
            assert!(c.apply(&Value::Macro(i, m.clone())).is_err(), "{i} {m:?}");
        }
    }

    #[test]
    fn usage_names_are_unique_and_found() {
        let mut names: Vec<_> = USAGES.iter().map(|(_, n)| *n).collect();
        names.sort();
        let before = names.len();
        names.dedup();
        assert_eq!(names.len(), before, "duplicate usage names");
        assert_eq!(usage_name(0x0007_00E0), Some("L Ctrl"));
        assert_eq!(usage_name(0x000C_00E9), Some("Vol +"));
        assert_eq!(usage_name(0x0007_00FF), None);
        assert_eq!(
            Step::Key {
                usage: 0x000C_00E9,
                down: true
            }
            .kind(),
            StepKind::Consumer
        );
    }

    #[test]
    fn a_short_actions_list_is_an_error_not_a_panic() {
        let mut c = keymap(2);
        let Kind::KeyMap { actions, .. } = &mut c.kind else {
            panic!()
        };
        actions.pop(); // a driver bug: fewer actions than keys
        assert!(c.apply(&Value::Action(1, Action::Named(0))).is_err());
        assert!(
            c.apply(&Value::Action(0, Action::Keys(vec![0x0001_0001])))
                .is_err()
        ); // bad usage
    }

    #[test]
    fn repeat_errors_name_the_right_direction() {
        let mut c = macro_slots();
        let Kind::Macros { macros, .. } = &mut c.kind else {
            panic!()
        };
        macros[1].repeat = None; // this slot has no repeat count
        let m = |repeat| Macro {
            name: String::new(),
            repeat,
            steps: Some(vec![Step::Delay(1)]),
            bound: false,
        };
        let extra = c
            .apply(&Value::Macro(1, m(Some(1))))
            .unwrap_err()
            .to_string();
        let missing = c.apply(&Value::Macro(0, m(None))).unwrap_err().to_string();
        assert!(extra.contains("doesn't have"), "{extra}");
        assert!(missing.contains("needs"), "{missing}");
    }

    #[test]
    fn usage_range_edges_and_consumer_keys() {
        assert!(valid_usage(0x0007_0004) && valid_usage(0x0007_00E7) && valid_usage(0x000C_00E9));
        for bad in [
            0x0007_0000,
            0x0007_0003,
            0x0007_00E8,
            0x0007_00F0,
            0x0007_00FF,
            0x0001_0030,
        ] {
            assert!(!valid_usage(bad), "{bad:#x}");
        }
        // a single consumer usage is a valid binding
        let mut c = keymap(1);
        c.apply(&Value::Action(0, Action::Keys(vec![0x000C_00E9])))
            .unwrap();
    }

    #[test]
    fn a_macro_of_exactly_max_bytes_fits() {
        let mut c = macro_slots();
        let m = Macro {
            name: String::new(),
            repeat: Some(1),
            steps: Some(vec![Step::Delay(1); 4]),
            bound: false,
        };
        c.apply(&Value::Macro(0, m)).unwrap(); // 16 = max_bytes, 16 in all <= 20
    }

    /// Panics on a step `apply` must refuse first, and reports a huge size otherwise.
    fn hostile_size(steps: &[Step]) -> usize {
        assert!(
            !steps
                .iter()
                .any(|s| matches!(s, Step::Button { button: 9, .. })),
            "size fn saw an invalid step"
        );
        usize::MAX
    }

    #[test]
    fn steps_are_validated_before_the_size_fn_and_sizes_cannot_overflow() {
        let mut c = macro_slots();
        let Kind::Macros { size, .. } = &mut c.kind else {
            panic!()
        };
        *size = MacroSize(hostile_size);
        let m = |steps| Macro {
            name: String::new(),
            repeat: Some(1),
            steps: Some(steps),
            bound: false,
        };
        // invalid: refused before the size fn runs (it would panic)
        assert!(
            c.apply(&Value::Macro(
                1,
                m(vec![Step::Button {
                    button: 9,
                    down: true
                }])
            ))
            .is_err()
        );
        // valid but usize::MAX bytes, with another slot also usize::MAX: an error, not an overflow
        assert!(c.apply(&Value::Macro(1, m(vec![Step::Delay(1)]))).is_err());
    }

    #[test]
    fn a_picture_needs_a_real_slot_and_exactly_width_times_height_pixels() {
        let kind = Kind::Picture {
            width: 4,
            height: 2,
            slots: vec!["Picture 1".into(), "Picture 2".into()],
            clearing: Clearing::No,
        };
        let mut c = Control::new("screen", "Screen", kind.clone());
        c.apply(&Value::Picture(1, vec![[1, 2, 3]; 8])).unwrap();
        assert_eq!(c.kind, kind, "write-only: nothing is stored");
        assert!(c.apply(&Value::Picture(2, vec![[0; 3]; 8])).is_err());
        assert!(c.apply(&Value::Picture(0, vec![[0; 3]; 7])).is_err());
        assert!(c.apply(&Value::Picture(0, vec![[0; 3]; 9])).is_err());
    }

    #[test]
    fn a_key_grid_takes_rows_times_cols_valid_cells_for_a_real_key() {
        let key = |label: &str| Key {
            label: label.into(),
            led_index: 0,
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        };
        let mut c = Control::new(
            "dks",
            "DKS",
            Kind::KeyGrid {
                keys: vec![key("A"), key("B")],
                rows: vec!["Row 1".into(), "Row 2".into()],
                cols: vec!["Press".into(), "Bottom".into(), "Release".into()],
                options: vec!["None".into(), "Tap".into(), "Hold".into()],
                // "Release" takes only None or Tap
                allowed: vec![vec![], vec![], vec![0, 1]],
                values: vec![None, None],
            },
        );
        c.apply(&Value::KeyGrid(1, vec![2, 1, 1, 0, 2, 1])).unwrap();
        let Kind::KeyGrid { values, .. } = &c.kind else {
            unreachable!()
        };
        assert_eq!(values, &[None, Some(vec![2, 1, 1, 0, 2, 1])]);
        for bad in [
            Value::KeyGrid(2, vec![0; 6]),             // no such key
            Value::KeyGrid(0, vec![0; 5]),             // too few cells
            Value::KeyGrid(0, vec![0; 7]),             // too many
            Value::KeyGrid(0, vec![0, 0, 0, 0, 0, 3]), // no option 3
            Value::KeyGrid(0, vec![0, 0, 2, 0, 0, 0]), // Hold in "Release", row 1
            Value::KeyGrid(0, vec![0, 0, 0, 0, 0, 2]), // and row 2
        ] {
            assert!(c.apply(&bad).is_err(), "{bad:?}");
        }
        // a driver's values shorter than its keys: refused, not a panic
        let Kind::KeyGrid { values, .. } = &mut c.kind else {
            unreachable!()
        };
        values.pop();
        assert!(c.apply(&Value::KeyGrid(1, vec![0; 6])).is_err());
    }
}
