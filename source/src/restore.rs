//! Restoring the settings a device forgets when it powers off (#82). The worker records each
//! value the user set (or a scene applied) on a control the driver lists in
//! `Device::volatile_controls`, saves them in `config::SETTINGS` while the device's toggle is
//! on, and replays them through `set` when the driver reports a `Reconnect`, or when asked
//! (`rgbgui --apply`, a resume from suspend). Never on a timer, but for a reconnect that came
//! too soon after the last restore and for the one retry of a restore that didn't stick.

use crate::config::{self, Settings};
use crate::model::{Control, Kind, Reconnect, Value};
use std::io;
use std::time::{Duration, Instant};

/// The worker's toggle on each device that can restore, and its key in the saved section.
/// Prefixed, so it can't clash with a driver's own control ids.
pub const TOGGLE: &str = "rgbgui:restore";
/// At most one restore per device in this time, so a flapping link writes once.
const MIN_GAP: Duration = Duration::from_secs(10);
/// A restore that didn't stick is tried once more after this, for a device that took a
/// moment longer to wake than its event suggested.
const SECOND_TRY: Duration = Duration::from_secs(3);

/// One device's restore state.
#[derive(Debug, Default)]
pub struct Restore {
    pub on: bool,
    /// The values applied, keyed by control id, saved and in memory alike. Kept while the
    /// toggle is off, so turning it on saves this session's changes at once.
    saved: Settings,
    /// For a write-only device: what each control showed after the last write to its scope that
    /// succeeded, or the last restore, encoded like `saved`. What differs from it is new.
    shown: Settings,
    /// Changed since the last successful save.
    dirty: bool,
    /// The last save failed: the next one waits for the next command, or the exit.
    failed: bool,
    /// The user was told about it, and changed nothing since: a retry that fails says nothing.
    told: bool,
    /// The section in the file, as last read or saved; empty while the toggle is off there.
    filed: Settings,
    /// A `Diverged` restores only while armed. A user write, a power-on and a restore that
    /// stuck arm it; a restore disarms it. So a value that won't stick is restored once, and
    /// retried once.
    armed: bool,
    last: Option<Instant>,
    /// A reconnect held back by `MIN_GAP`, retried at the next check after it.
    pending: Option<Reconnect>,
    /// When the one retry of a restore that didn't stick is due.
    second_try: Option<Instant>,
    /// That retry is used up, until something arms the restore again.
    tried_twice: bool,
    /// Asked to restore (`ask`), at the next check.
    asked: bool,
    /// `missed`, and not read since.
    missed: bool,
}

impl Restore {
    pub fn load(device_id: &str) -> Self {
        let mut saved = config::load_in(config::SETTINGS, device_id);
        let filed = saved.clone();
        let on = saved.remove(TOGGLE).as_deref() == Some("on");
        Self {
            on,
            filed: if on { filed } else { Settings::new() },
            saved,
            ..Self::default()
        }
    }

    /// Records a value `set` accepted, if `control` is one the device forgets. `controls` is
    /// the list the value was chosen from, for a choice's label. A zone's parameter
    /// ("primary.period") also records the effect shown for its zone ("primary.effect"), which
    /// it belongs to: after a power-on that isn't the saved one (#290, #551).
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
        if let Some((zone, _)) = control.split_once('.') {
            let id = format!("{zone}.effect");
            // a chosen effect isn't replaced by the one shown before it
            if control != id
                && volatile.contains(&&*id)
                && let Some(c) = controls.iter().find(|c| c.id == id)
                && let Kind::Choice { index: Some(i), .. } = c.kind
                && let Some(text) = encode(&Value::Index(i), Some(c))
            {
                self.saved.insert(id, text);
            }
        }
        self.dirty |= self.on;
        self.told = false;
        self.arm();
    }

    /// `record` for a device that can't be read back (`Device::write_only`), after a write:
    /// `accepted` controls reached it, all of the write when `complete`, and `page` is what it
    /// shows now. Only what the write named or changed is saved, and only in the scopes it wrote,
    /// so a page left on its defaults by a failed restore can't replace a saved look. Of a write
    /// that isn't complete, that goes for the scopes whose mode arrived. A saved value that can't
    /// be read is replaced by what is shown. If nothing is, it's dropped, like a control the mode
    /// doesn't have, but only once the page knows the mode: after a failed write it shows no mode
    /// and few controls. An unknown control keeps its saved value: a failed write deletes nothing.
    pub fn record_shown(
        &mut self,
        volatile: &[&str],
        page: &[Control],
        accepted: &[&str],
        complete: bool,
    ) {
        let unreadable = self.unreadable(volatile, page);
        for &id in volatile {
            let (named, bad) = (accepted.contains(&id), unreadable.contains(&id));
            let mode = |a: &str| scope(a) == scope(id) && a.ends_with("mode");
            let new_mode = accepted.iter().any(|a| mode(a));
            let known = page
                .iter()
                .any(|c| mode(&c.id) && encode_shown(c).is_some());
            let arrived = match complete {
                true => accepted.iter().any(|a| scope(a) == scope(id)),
                false => new_mode && known,
            };
            if !named && !arrived {
                continue;
            }
            let control = page.iter().find(|c| c.id == id);
            let changed = match control.and_then(encode_shown) {
                Some(text) => {
                    let new = self.shown.insert(id.into(), text.clone()).as_ref() != Some(&text);
                    let text = keep_leds(text, self.saved.get(id));
                    (named || new || bad)
                        && self.saved.insert(id.into(), text.clone()) != Some(text)
                }
                None if (control.is_none() || bad) && complete && known => {
                    let shown = self.shown.remove(id).is_some();
                    (shown || bad || new_mode) && self.saved.remove(id).is_some()
                }
                None => false,
            };
            self.dirty |= self.on && changed;
            self.told &= !changed;
        }
        self.arm();
    }

    /// After a restore of a write-only device, however it went: what `page` shows now is no
    /// news to the next `record_shown`.
    pub fn settle(&mut self, volatile: &[&str], page: &[Control]) {
        let shown = page.iter().filter(|c| volatile.contains(&&*c.id));
        self.shown = shown
            .filter_map(|c| Some((c.id.clone(), encode_shown(c)?)))
            .collect();
    }

    /// Drops every saved value: the device was reset.
    pub fn clear(&mut self) {
        self.dirty |= self.on && !self.saved.is_empty();
        self.told &= self.saved.is_empty();
        self.saved.clear();
        self.shown.clear();
    }

    pub fn set_on(&mut self, on: bool) {
        self.dirty |= self.on != on;
        self.told = false;
        self.on = on;
    }

    /// Whether an idle save is due: changed, and the last save didn't just fail.
    pub fn wants_save(&self) -> bool {
        self.dirty && !self.failed
    }

    /// After a command: a failed save may be tried again at the next idle.
    pub fn retry(&mut self) {
        self.failed = false;
    }

    /// Writes the section when it changed: the values and the toggle while on, none while off.
    /// A failed save puts the toggle back to what the file has; while that is on, the save
    /// stays due. The file isn't read again for it: it may be unreadable just then.
    pub fn save(&mut self, device_id: &str) {
        if !self.dirty {
            return;
        }
        let mut section = Settings::new();
        if self.on {
            section = self.saved.clone();
            section.insert(TOGGLE.into(), "on".into());
        }
        if section == self.filed {
            // switched or changed back: nothing to write or to tell
            self.dirty = false;
            return config::dismiss_unsaved(device_id);
        }
        match config::save_in(config::SETTINGS, device_id, &section) {
            Ok(()) => (self.dirty, self.filed) = (false, section),
            Err(e) => {
                eprintln!("{device_id}: {e}");
                self.failed = true;
                let on = std::mem::replace(&mut self.on, !self.filed.is_empty());
                section.insert(TOGGLE.into(), "on".into());
                section.extend(self.saved.clone());
                // as in the file: nothing is due, and the notice stays until it's dismissed
                self.dirty = self.on && section != self.filed;
                if !std::mem::replace(&mut self.told, true) {
                    let what = match on == self.on {
                        true => "Your latest changes work until RGB GUI closes, but aren't kept",
                        false => "The restore switch couldn't be changed",
                    };
                    config::note_unsaved(device_id, format!("{what}: {e}"));
                }
            }
        }
    }

    /// A user write, a power-on, or a restore that stuck: the next reconnect restores, and
    /// gets its own retry.
    fn arm(&mut self) {
        self.armed = true;
        self.tried_twice = false;
    }

    /// Restore at the next check, like after a power-on (`rgbgui --apply`, a resume). Within
    /// the gap after a restore it is dropped instead of waiting, and arms nothing: that
    /// restore just ran.
    pub fn ask(&mut self) {
        self.asked = true;
    }

    /// The machine slept: whatever the last restore wrote may be gone, so it holds back nothing.
    pub fn slept(&mut self) {
        self.last = None;
    }

    /// A write-only device couldn't be read after a wake, and no event says when it is back:
    /// its next read that works asks.
    pub fn missed(&mut self) {
        self.missed = true;
    }

    /// The device was read.
    pub fn readable(&mut self) {
        self.asked |= std::mem::take(&mut self.missed);
    }

    /// When the retry of a restore that didn't stick is due.
    pub fn second_try(&self) -> Option<Instant> {
        self.second_try
    }

    /// When the worker must check again by itself: for that retry, or for a reconnect held back
    /// by the gap (#676).
    pub fn next_check(&self) -> Option<Instant> {
        let held = self.pending.and(self.last).map(|t| t + MIN_GAP);
        self.second_try.into_iter().chain(held).min()
    }

    /// Whether to restore now, for a device that reported `why` (or nothing) at `now`. The
    /// retry of a restore that didn't stick is due at its time, past the gap and the latch.
    pub fn due(&mut self, why: Option<Reconnect>, now: Instant) -> bool {
        let why = why.or(self.pending.take());
        let asked = std::mem::take(&mut self.asked);
        if why == Some(Reconnect::PoweredOn) {
            self.arm();
        }
        let retry = self.second_try.is_some_and(|t| now >= t);
        if retry {
            self.second_try = None;
        }
        let reason = retry || asked || self.armed && why.is_some();
        if !self.on || self.saved.is_empty() || !reason {
            return false;
        }
        if !retry && self.last.is_some_and(|t| now.duration_since(t) < MIN_GAP) {
            self.pending = why;
            return false;
        }
        if asked {
            // with a retry of its own, like a power-on; a dropped ask gets none
            self.tried_twice = false;
        }
        self.last = Some(now);
        self.armed = false;
        true
    }

    /// After a restore at `now`, with what the read that followed it reported: nothing means
    /// it stuck, so a later unseen reboot is restored too; a power-on during it waits its
    /// turn; diverged means it didn't stick, and it is tried once more `SECOND_TRY` later.
    pub fn restored(&mut self, after: Option<Reconnect>, now: Instant) {
        match after {
            None => self.arm(),
            Some(Reconnect::PoweredOn) => self.pending = Some(Reconnect::PoweredOn),
            Some(Reconnect::Diverged) if !self.tried_twice => {
                self.tried_twice = true;
                self.second_try = Some(now + SECOND_TRY);
            }
            Some(Reconnect::Diverged) => {}
        }
    }

    /// The saved changes in `volatile` order, as `set` takes them. A value that no longer
    /// decodes (a choice whose label is gone, a hand-edited file) is left out.
    pub fn changes(&self, volatile: &[&str], controls: &[Control]) -> Vec<(String, Value)> {
        volatile
            .iter()
            .filter_map(|&id| {
                let control = controls.iter().find(|c| c.id == id);
                let text = self.saved.get(id)?;
                let values = match text.strip_prefix("strip:") {
                    Some(leds) => decode_strip(leds),
                    None => vec![decode(text, control)?],
                };
                Some(values.into_iter().map(|v| (id.to_string(), v)))
            })
            .flatten()
            .collect()
    }

    /// The saved controls whose value can't be read: a hand-edited or damaged file, a choice
    /// whose label is gone. A choice the device doesn't show now can't be judged.
    pub fn unreadable<'a>(&self, volatile: &[&'a str], controls: &[Control]) -> Vec<&'a str> {
        let bad = |id: &str| {
            let control = controls.iter().find(|c| c.id == id);
            self.saved.get(id).is_some_and(|text| {
                if let Some(leds) = text.strip_prefix("strip:") {
                    let known = leds.split(',').filter(|led| *led != "-").count();
                    return decode_strip(leds).len() != known;
                }
                !(control.is_none() && text.starts_with("choice:"))
                    && decode(text, control).is_none()
            })
        };
        volatile.iter().copied().filter(|id| bad(id)).collect()
    }
}

/// The part of a write-only device one write puts on it as a whole: a Z790 zone
/// (`accent.color`), or all of the RAM (`color`).
pub fn scope(id: &str) -> &str {
    id.split_once('.').map_or("", |(zone, _)| zone)
}

/// `text`, with each LED a strip doesn't know taken from the saved strip: unknown isn't a
/// colour the user chose.
fn keep_leds(text: String, saved: Option<&String>) -> String {
    let strip = |s: &str| s.strip_prefix("strip:").map(str::to_owned);
    let (Some(new), Some(old)) = (strip(&text), saved.and_then(|s| strip(s))) else {
        return text;
    };
    let mut old = old.split(',');
    let leds = new.split(',').map(|led| match (led, old.next()) {
        ("-", Some(kept)) if decode(&format!("color:{kept}"), None).is_some() => kept,
        _ => led,
    });
    format!("strip:{}", leds.collect::<Vec<_>>().join(","))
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
        // driver that can be read back lists volatile controls (`encode_shown` keeps strips).
        _ => return None,
    })
}

/// The value `control` shows, as `encode` writes it, or None while it is unknown. A strip is
/// `strip:` and a colour per LED, `-` for an unknown one.
fn encode_shown(control: &Control) -> Option<String> {
    let value = match &control.kind {
        Kind::Color(c) => Value::Color((*c)?),
        Kind::Slider { value, .. } => Value::Number(*value),
        Kind::Toggle(on) => Value::Bool((*on)?),
        Kind::Choice { index, .. } => Value::Index((*index)?),
        Kind::Strip { colors, .. } if colors.iter().any(Option::is_some) => {
            let led = |c: &Option<crate::model::Rgb>| match c {
                Some([r, g, b]) => format!("{r:02x}{g:02x}{b:02x}"),
                None => "-".to_string(),
            };
            let leds: Vec<String> = colors.iter().map(led).collect();
            return Some(format!("strip:{}", leds.join(",")));
        }
        _ => return None,
    };
    encode(&value, Some(control))
}

/// The known LEDs of a saved strip, one change each; the driver refuses an LED it doesn't have.
fn decode_strip(leds: &str) -> Vec<Value> {
    let led = |(i, hex): (usize, &str)| match decode(&format!("color:{hex}"), None)? {
        Value::Color(c) => Some(Value::LedColor(i, c)),
        _ => None,
    };
    leds.split(',').enumerate().filter_map(led).collect()
}

/// The value `text` encodes, checked against `control` when the device shows it now, since
/// the file can be edited by hand. A choice needs the control, to find its label.
fn decode(text: &str, control: Option<&Control>) -> Option<Value> {
    let (kind, arg) = text.split_once(':')?;
    let value = match kind {
        "color" if arg.len() == 6 && arg.bytes().all(|b| b.is_ascii_hexdigit()) => {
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
        assert_eq!(
            decode("number:99", Some(&period)),
            None,
            "out of the shown range"
        );
        assert_eq!(decode("choice:Off", Some(&period)), None, "not a choice");
        // a control that isn't shown now (a colour under the cycle): decode's own checks
        let bad = [
            "number:NaN",
            "number:inf",
            "color:12345",
            "color:+12345",
            "color:zzzzzz",
            "x:1",
        ];
        for text in bad {
            assert_eq!(decode(text, None), None, "{text}");
        }
    }

    #[test]
    fn a_zones_parameter_records_the_effect_shown() {
        let volatile = ["top.effect", "top.period", "speed"];
        let controls = |shown| {
            [
                Control::new(
                    "top.effect",
                    "Effect",
                    Kind::Choice {
                        options: ["Static", "Cycle"].map(String::from).to_vec(),
                        index: shown,
                    },
                ),
                Control::new("top.period", "Period", slider().kind),
            ]
        };
        let saved = |shown| {
            let mut r = Restore::default();
            r.record(
                &volatile,
                "top.period",
                &Value::Number(1.0),
                &controls(shown),
            );
            r
        };
        let mut r = saved(Some(1));
        assert_eq!(r.saved["top.effect"], "choice:Cycle");
        r.record(
            &volatile,
            "top.period",
            &Value::Number(2.0),
            &controls(Some(0)),
        );
        assert_eq!(r.saved["top.effect"], "choice:Static", "not the saved one");
        // an effect the user chose stays, whatever was shown before
        r.record(
            &volatile,
            "top.effect",
            &Value::Index(1),
            &controls(Some(0)),
        );
        assert_eq!(r.saved["top.effect"], "choice:Cycle");
        assert!(!saved(None).saved.contains_key("top.effect"), "not known");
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
    fn a_shown_state_is_kept_where_known_and_dropped_where_lost() {
        let strip = |colors: Vec<Option<[u8; 3]>>| {
            let (led_count, max_leds) = (colors.len(), colors.len());
            let kind = Kind::Strip {
                led_count,
                max_leds,
                colors,
            };
            Control::new("leds", "LEDs", kind)
        };
        let color = |c| Control::new("color", "Colour", Kind::Color(c));
        let volatile = ["leds", "color", "other"];
        let mut r = Restore::default();
        // from an earlier run, on a control the app doesn't show yet
        r.saved.insert("other".into(), "bool:true".into());
        let first = [strip(vec![Some([255, 0, 0]), None]), color(Some([1, 2, 3]))];
        r.record_shown(&volatile, &first, &["leds", "color"], true);
        assert_eq!(r.saved["leds"], "strip:ff0000,-");
        let ids_and_values = [
            ("leds".into(), Value::LedColor(0, [255, 0, 0])),
            ("color".into(), Value::Color([1, 2, 3])),
            ("other".into(), Value::Bool(true)),
        ];
        assert_eq!(r.changes(&volatile, &[]), ids_and_values, "no unknown LED");
        // a write that failed part-way: the strip is unknown now, the page shows a colour that
        // was never written. Nothing is saved or dropped
        let saved = r.saved.clone();
        let failed = [strip(vec![None, None]), color(Some([9, 9, 9]))];
        r.record_shown(&volatile, &failed, &[], false);
        assert_eq!(r.saved, saved);
        // the next write that works saves what it changed since, and keeps the unknown LED's
        let after = [strip(vec![None, Some([0, 0, 1])]), color(Some([9, 9, 9]))];
        r.record_shown(&volatile, &after, &["leds"], true);
        assert_eq!(r.saved["leds"], "strip:ff0000,000001");
        assert_eq!(r.saved["color"], "color:090909");
        // a new mode that only partly arrived saves and drops nothing it doesn't name
        let saved = r.saved.clone();
        let part = [strip(vec![Some([7, 7, 7]), None])];
        r.record_shown(&volatile, &part, &["mode"], false);
        assert_eq!(r.saved, saved);
        r.record_shown(&volatile, &[], &["color"], false);
        assert_eq!(r.saved, saved, "gone from a page that may be unknown");
        // a change that only waits for the mode, which a failed write left unknown
        let mode = |index| {
            let options = vec!["Per-LED".into()];
            Control::new("mode", "Effect", Kind::Choice { options, index })
        };
        r.record_shown(&volatile, &[mode(None)], &["color"], true);
        assert_eq!(r.saved, saved, "the page doesn't know what the mode has");
        // one that arrived drops what it doesn't have; the strip it shows as unknown stays
        let page = [mode(Some(0)), strip(vec![None, None])];
        r.record_shown(&volatile, &page, &["mode"], true);
        assert_eq!(r.saved.keys().collect::<Vec<_>>(), ["leds"]);
        // a hand-edited strip: only what reads as a colour
        r.saved
            .insert("leds".into(), "strip:,zz,00ff00,+12345".into());
        let leds = r.changes(&["leds"], &[]);
        assert_eq!(leds, [("leds".into(), Value::LedColor(2, [0, 255, 0]))]);
    }

    #[test]
    fn a_write_saves_only_what_it_named_or_changed_in_its_own_scope() {
        let color = |id: &str, c| Control::new(id, "Colour", Kind::Color(Some(c)));
        let volatile = ["a.color", "a.back", "b.color"];
        let white = [255; 3];
        let mut r = Restore::default();
        for id in volatile {
            r.saved.insert(id.into(), "color:ff0000".into());
        }
        // a failed restore left the page on its defaults, which are no news
        let page = volatile.map(|id| color(id, white));
        r.settle(&volatile, &page);
        r.record_shown(&volatile, &page, &["b.color"], true);
        let saved = |r: &Restore| volatile.map(|id| r.saved[id].clone());
        assert_eq!(
            saved(&r),
            ["color:ff0000", "color:ff0000", "color:ffffff"],
            "only what the write named"
        );
        // changed by a write that failed, then a write to the other scope: still not its own
        let page = ["a.color", "a.back", "b.color"].map(|id| color(id, [0, 0, 1]));
        r.record_shown(&volatile, &page, &["b.color"], true);
        assert_eq!(saved(&r)[..2], ["color:ff0000", "color:ff0000"]);
        r.record_shown(&volatile, &page, &["a.color"], true);
        assert_eq!(saved(&r), ["color:000001"; 3], "named, and changed with it");
    }

    /// A scene that failed after zone a: its palette count, which the new mode reset, is saved too.
    #[test]
    fn a_scene_that_failed_part_way_saves_the_whole_look_of_the_zones_it_reached() {
        let volatile = ["a.mode", "a.colors", "a.fade", "b.mode", "b.colors"];
        let mode = |id: &str, index| {
            let options = vec!["Colour cycle".into(), "Pulse".into()];
            Control::new(id, "Effect", Kind::Choice { options, index })
        };
        let colors = |id: &str, value| {
            let (min, max, step, unit) = (0.0, 7.0, 1.0, String::new());
            let kind = Kind::Slider {
                value,
                min,
                max,
                step,
                unit,
            };
            Control::new(id, "Palette colours", kind)
        };
        let cycle = [
            mode("a.mode", Some(0)),
            colors("a.colors", 7.0),
            Control::new("a.fade", "Fade", Kind::Toggle(Some(true))),
            mode("b.mode", Some(0)),
            colors("b.colors", 7.0),
        ];
        let mut r = Restore::default();
        r.record_shown(&volatile, &cycle, &["a.mode", "b.mode"], true);
        let before = r.saved.clone();
        // zone a pulses; what the page shows of b was never written
        let page = |a| {
            let b = [mode("b.mode", Some(1)), colors("b.colors", 0.0)];
            [vec![mode("a.mode", a), colors("a.colors", 0.0)], b.into()].concat()
        };
        r.record_shown(&volatile, &page(None), &["a.mode"], false);
        assert_eq!(r.saved, before, "the mode is unknown again");
        r.record_shown(&volatile, &page(Some(1)), &["a.mode"], false);
        let mut after = before;
        after.insert("a.mode".into(), "choice:Pulse".into());
        after.insert("a.colors".into(), "number:0".into());
        assert_eq!(r.saved, after, "and nothing is dropped");
    }

    #[test]
    fn a_missed_restore_is_due_once_when_the_device_is_read_again() {
        let (t, hour) = (Instant::now(), Duration::from_secs(3600));
        let mut r = Restore {
            on: true,
            ..Default::default()
        };
        r.saved.insert("mode".into(), "choice:Static".into());
        r.missed();
        assert!(!r.due(None, t), "not read yet");
        r.readable();
        assert!(r.due(None, t + hour));
        r.restored(None, t + hour);
        r.readable();
        assert!(!r.due(None, t + 2 * hour));
    }

    #[test]
    fn a_new_look_replaces_what_cant_be_read() {
        let color = Control::new("color", "Colour", Kind::Color(Some([255; 3])));
        let strip = Kind::Strip {
            led_count: 2,
            max_leds: 2,
            colors: vec![None, Some([0, 0, 1])],
        };
        let page = [color, Control::new("leds", "LEDs", strip)];
        let volatile = ["color", "leds"];
        let mut r = Restore::default();
        r.settle(&volatile, &page);
        r.saved.insert("color".into(), "color:ff00".into());
        r.saved.insert("leds".into(), "strip:ff00,00ff00".into());
        let damaged = r.saved.clone();
        r.record_shown(&volatile, &page, &[], false);
        assert_eq!(r.saved, damaged, "a failed write replaces nothing");
        r.record_shown(&volatile, &page, &["mode"], true);
        assert_eq!(r.saved["color"], "color:ffffff");
        assert_eq!(r.saved["leds"], "strip:-,000001");
    }

    #[test]
    fn what_cant_be_read_is_named_and_what_cant_be_judged_is_not() {
        let mut r = Restore::default();
        let ids = ["fx", "fx2", "color", "leds", "leds2", "ok"];
        let texts = [
            "choice:Breathing",
            "choice:Breathing",
            "color:ff00",
            "strip:-,ff00",
            "strip:-,00ff00",
            "number:1",
        ];
        for (id, text) in ids.into_iter().zip(texts) {
            r.saved.insert(id.into(), text.into());
        }
        let mut fx = choice();
        fx.id = "fx".into();
        assert_eq!(r.unreadable(&ids, &[fx]), ["fx", "color", "leds"]);
    }

    #[test]
    fn a_restore_is_due_on_power_on_and_on_divergence_only_once_armed() {
        use Reconnect::{Diverged, PoweredOn};
        let t = Instant::now();
        let s = |secs| t + Duration::from_secs(secs);
        let mut r = Restore::default();
        assert!(!r.due(Some(PoweredOn), s(0)), "nothing saved");
        r.record(&["a"], "a", &Value::Bool(true), &[]);
        assert!(!r.due(Some(PoweredOn), s(0)), "toggle off");
        r.set_on(true);
        assert!(r.due(Some(PoweredOn), s(0)));
        // the restore disarmed it: a value that won't stick reads back diverged, and is tried
        // once more 3 s later, past the gap
        r.restored(Some(Diverged), s(0));
        assert!(!r.due(None, s(2)));
        assert_eq!(r.second_try(), Some(s(3)));
        assert!(r.due(None, s(3)), "the one retry");
        r.restored(Some(Diverged), s(3));
        assert_eq!(r.second_try(), None, "never a second retry");
        assert!(!r.due(Some(Diverged), s(20)));
        assert!(!r.due(None, s(40)));
        // a user write arms it again, with a retry of its own; a restore that stuck keeps it
        // armed
        r.record(&["a"], "a", &Value::Bool(false), &[]);
        assert!(r.due(Some(Diverged), s(60)));
        r.restored(Some(Diverged), s(60));
        assert!(r.due(None, s(63)), "a retry again");
        r.restored(None, s(63));
        assert!(r.due(Some(Diverged), s(80)), "a second unseen reboot");
    }

    #[test]
    fn a_reconnect_within_the_gap_waits_for_it_instead_of_being_dropped() {
        use Reconnect::PoweredOn;
        let t = Instant::now();
        let s = |secs| t + Duration::from_secs(secs);
        let mut r = Restore::default();
        r.record(&["a"], "a", &Value::Bool(true), &[]);
        r.set_on(true);
        assert!(r.due(Some(PoweredOn), s(0)));
        r.restored(None, s(0));
        assert_eq!(r.next_check(), None);
        assert!(!r.due(Some(PoweredOn), s(5)), "within 10 s");
        assert!(!r.due(None, s(8)));
        assert_eq!(r.next_check(), Some(s(10)));
        assert!(r.due(None, s(10)), "retried once the gap has passed");
        // a power-on during that restore waits for the next gap
        r.restored(Some(PoweredOn), s(10));
        assert_eq!(r.next_check(), Some(s(20)));
        assert!(r.due(None, s(20)));
        r.restored(None, s(20));
        assert_eq!(r.next_check(), None);
        assert!(!r.due(None, s(30)), "and only once");
        // switched off while one waits: the check drops it, so the worker doesn't spin
        assert!(r.due(Some(PoweredOn), s(40)));
        assert!(!r.due(Some(PoweredOn), s(45)));
        r.set_on(false);
        assert!(!r.due(None, s(50)));
        assert_eq!(r.next_check(), None);
    }

    #[test]
    fn an_asked_restore_runs_once_and_is_dropped_within_the_gap() {
        use Reconnect::{Diverged, PoweredOn};
        let t = Instant::now();
        let s = |secs| t + Duration::from_secs(secs);
        let mut r = Restore::default();
        r.record(&["a"], "a", &Value::Bool(true), &[]);
        r.set_on(true);
        r.ask();
        assert!(r.due(None, s(0)));
        r.restored(None, s(0));
        assert!(!r.due(None, s(1)), "asked once, restored once");
        // within the gap: a restore just ran, so it is dropped, not held for later
        r.ask();
        assert!(!r.due(None, s(5)));
        assert!(!r.due(None, s(30)));
        // like a power-on, past a restore that didn't stick and its used-up retry, with a
        // retry of its own
        r.ask();
        assert!(r.due(None, s(40)));
        r.restored(Some(Diverged), s(40));
        assert!(r.due(None, s(43)));
        r.restored(Some(Diverged), s(43));
        assert!(!r.due(Some(Diverged), s(60)), "used up");
        r.ask();
        assert!(r.due(None, s(70)), "asked again");
        r.restored(Some(Diverged), s(70));
        assert!(r.due(None, s(73)), "its own retry");
        r.restored(Some(Diverged), s(73));
        // a dropped ask arms nothing: no third write of a value that won't stick
        r.ask();
        assert!(!r.due(None, s(75)));
        assert!(!r.due(Some(Diverged), s(90)));
        // unless the machine slept since: what that restore wrote may be gone
        r.ask();
        r.slept();
        assert!(r.due(None, s(91)));
        // a power-on held back by the gap still waits its turn
        r.ask();
        assert!(r.due(None, s(101)));
        assert!(!r.due(Some(PoweredOn), s(105)));
        assert!(r.due(None, s(111)));
    }

    #[test]
    fn a_failed_save_is_tried_again() {
        let id = "test:restore-failed-save";
        let told = |what: &str| {
            let notices = config::notices();
            let mut lines = notices.lines();
            lines.any(|l| l.contains(what) && l.contains(id))
        };
        let mut r = Restore::default();
        r.record(&["a"], "a", &Value::Bool(true), &[]);
        r.set_on(true);
        r.save(id);
        assert!(!r.dirty);
        // a value the file format refuses: saves fail, but the toggle is on in the file
        r.record(&["b=c"], "b=c", &Value::Bool(true), &[]);
        r.save(id);
        assert!(r.on && told("work until RGB GUI closes"));
        assert!(r.dirty && !r.wants_save(), "kept, but not retried at once");
        // dismissed: a retry says nothing, a new change does
        config::dismiss_unsaved(id);
        r.retry();
        assert!(r.wants_save());
        r.save(id);
        assert!(r.dirty && !told(""));
        r.record(&["a"], "a", &Value::Bool(false), &[]);
        r.save(id);
        assert!(told(""));
        // the same for a write-only device
        let page = [Control::new("a", "A", Kind::Toggle(Some(true)))];
        for new in [true, false] {
            config::dismiss_unsaved(id);
            r.record_shown(&["a"], &page, &["a"], true);
            r.save(id);
            assert_eq!(told(""), new);
        }
        // it works again: saved, and the notice goes
        r.saved.remove("b=c");
        r.save(id);
        assert!(!r.dirty && !told(""));
        assert_eq!(config::load_in(config::SETTINGS, id)["a"], "bool:true");
        // and for its reset, with an id that no save works with
        let bad = "test:restore-failed-reset]";
        r.told = true;
        for new in [true, false] {
            r.clear();
            r.save(bad);
            assert_eq!(config::notices().contains(bad), new);
            config::dismiss_unsaved(bad);
        }
        r.set_on(false);
        r.save(id);
    }

    #[test]
    fn a_failed_save_doesnt_ask_the_file_again() {
        let id = "test:restore-unreadable";
        let mut r = Restore::load(id);
        r.set_on(true);
        r.save(id);
        // stands for a file that can't be read any more: loading it finds the toggle off
        config::save_in(config::SETTINGS, id, &Settings::new()).unwrap();
        assert!(!Restore::load(id).on);
        // a value the file format refuses: the save fails, and the toggle stays on
        r.record(&["b=c"], "b=c", &Value::Bool(true), &[]);
        r.save(id);
        assert!(r.on && r.dirty);
        config::dismiss_unsaved(id);
    }

    #[test]
    fn a_change_taken_back_before_the_save_isnt_told() {
        // no save with this id works, so one that is tried would be told
        let id = "test:restore-taken-back]";
        let mut r = Restore::default();
        r.set_on(true);
        r.set_on(false);
        r.save(id);
        assert!(!r.on && !r.dirty);
        // the same with it on in the file
        r.on = true;
        r.filed = Settings::from([(TOGGLE.into(), "on".into())]);
        r.set_on(false);
        r.set_on(true);
        r.save(id);
        assert!(r.on && !r.dirty);
        assert!(!config::notices().contains(id));
    }

    #[test]
    fn a_toggle_that_cant_be_saved_shows_what_the_file_has() {
        // an id the file format refuses: every save fails, and the file has it off
        let mut r = Restore::default();
        r.set_on(true);
        r.save("bad]id");
        assert!(!r.on && !r.dirty);
    }

    /// #396: on in the file, and switching it off can't be saved.
    #[test]
    fn a_toggle_that_cant_be_switched_off_is_told_until_dismissed() {
        let id = "test:restore-stays-on]"; // no save with this id works
        let told = || config::notices().contains(id);
        let on: Settings = [("a", "bool:true"), (TOGGLE, "on")]
            .map(|(k, v)| (k.into(), v.into()))
            .into();
        let mut r = Restore {
            on: true,
            saved: [("a".into(), "bool:true".into())].into(),
            filed: on,
            ..Restore::default()
        };
        r.set_on(false);
        r.save(id);
        assert!(r.on && !r.dirty && told());
        // the next command, such as a refresh, and then the exit
        r.retry();
        assert!(!r.wants_save());
        r.save(id);
        assert!(told());
        // a value changed as well is still to be saved
        r.record(&["a"], "a", &Value::Bool(false), &[]);
        r.set_on(false);
        r.save(id);
        assert!(r.on && r.dirty && told());
        config::dismiss_unsaved(id);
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
