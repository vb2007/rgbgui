//! Connects the Slint UI to the I/O worker: converts the device model into the UI's
//! structs and turns UI callbacks into worker commands.

use crate::{AppWindow, Backend, Binding, Control, ControlKind, Device, DeviceState, Key};
use rgbgui::model::{self, Kind, Rgb, Value};
use rgbgui::worker::{self, Command, Status, Update};
use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

/// The link to the I/O worker. Call `finish` after the event loop ends, so that writes still
/// queued (the rest of a Fill all, a Save) reach the devices before the process exits.
pub struct Connection {
    // The only Sender: callbacks borrow it, so `finish` can close the channel even while the
    // window, and its callbacks, still exist.
    tx: Rc<RefCell<Option<Sender<Command>>>>,
    _refresh: Timer,
    worker: worker::Worker,
}

impl Connection {
    /// Closes the command channel and lets the worker drain it. After `limit`, the worker
    /// drops what is still queued but finishes the command in flight, so no device is left
    /// with half a write; then this returns.
    pub fn finish(self, limit: Duration) {
        drop(self._refresh);
        self.tx.borrow_mut().take();
        let deadline = Instant::now() + limit;
        while !self.worker.handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if !self.worker.handle.is_finished() {
            eprintln!(
                "rgbgui: device writes still queued after {limit:?}; finishing the current one"
            );
            self.worker.stop.store(true, Ordering::Release);
        }
        let _ = self.worker.handle.join();
    }
}

pub fn connect(ui: &AppWindow) -> Connection {
    let backend = ui.global::<Backend>();
    // A model the glue owns, so updates can edit its rows in place.
    let devices = Rc::new(VecModel::<Device>::default());
    backend.set_devices(devices.clone().into());

    // Arc/Mutex only because the worker's closure must be Send; it runs on the event loop.
    let bounds = std::sync::Arc::new(std::sync::Mutex::new(CountBounds::default()));
    let weak = ui.as_weak();
    let b = bounds.clone();
    let (tx, worker) = worker::spawn(move |update| {
        let Some(ui) = weak.upgrade() else { return };
        let model = ui.global::<Backend>().get_devices();
        let Some(devices) = model.as_any().downcast_ref::<VecModel<Device>>() else {
            return;
        };
        match update {
            Update::Devices(list) => {
                list.iter()
                    .for_each(|d| b.lock().unwrap().observe(d, false));
                sync_devices(devices, list.into_iter().map(device).collect())
            }
            Update::Device(state) => {
                b.lock().unwrap().observe(&state, true);
                let new = device(state);
                if let Some(i) = devices.iter().position(|d| d.id == new.id) {
                    sync_device(devices, i, new, true);
                }
            }
        }
    });

    let tx = Rc::new(RefCell::new(Some(tx)));
    let command = {
        let tx = tx.clone();
        move |c: Command| {
            if let Some(tx) = tx.borrow().as_ref() {
                let _ = tx.send(c);
            }
        }
    };

    // Read-only values (battery and so on) aren't pushed by the worker.
    let refresh = Timer::default();
    let c = command.clone();
    refresh.start(TimerMode::Repeated, Duration::from_secs(30), move || {
        c(Command::Refresh)
    });

    let send = move |device: SharedString, control: SharedString, value: Value| {
        command(Command::Set {
            device: device.into(),
            control: control.into(),
            value,
        })
    };
    let s = send.clone();
    backend.on_set_color(move |d, c, v| s(d, c, Value::Color(rgb(v))));
    let s = send.clone();
    backend.on_set_value(move |d, c, v| s(d, c, Value::Number(v)));
    let s = send.clone();
    backend.on_set_toggle(move |d, c, v| s(d, c, Value::Bool(v)));
    let s = send.clone();
    backend.on_set_choice(move |d, c, i| s(d, c, Value::Index(index(i))));
    let s = send.clone();
    backend.on_trigger(move |d, c| s(d, c, Value::Trigger));
    let s = send.clone();
    backend.on_set_binding(move |d, c, b, a| s(d, c, Value::Binding(index(b), index(a))));
    backend.on_color_hex(|c| hex(c).into());
    backend.set_version(env!("CARGO_PKG_VERSION").into());
    backend.on_ink(|c| ink(rgb(c)));
    backend.on_neighbour(|keys, i, dx, dy| neighbour(&keys.iter().collect::<Vec<_>>(), i, dx, dy));

    // The callbacks below act on what the UI currently shows, so they look the control up.
    let found = {
        let weak = ui.as_weak();
        move |d: &str, c: &str| {
            weak.upgrade()
                .and_then(|ui| find(&ui.global::<Backend>().get_devices(), d, c))
        }
    };
    // LED writes on a strip stop at its count as the device will have it when they run.
    let below = {
        let (f, bounds) = (found.clone(), bounds.clone());
        move |d: &str, c: &str| f(d, c).map(|c| bounds.lock().unwrap().limit(d, &c))
    };
    let (s, b) = (send.clone(), bounds.clone());
    backend.on_set_led_count(move |d, c, n| {
        b.lock().unwrap().queued(&d, &c, index(n));
        s(d, c, Value::LedCount(index(n)))
    });
    let (s, l) = (send.clone(), below.clone());
    backend.on_set_led_color(move |d, c, i, v| {
        if l(&d, &c).is_some_and(|limit| index(i) < limit) {
            s(d, c, Value::LedColor(index(i), rgb(v)));
        }
    });
    let (s, f, l) = (send.clone(), found.clone(), below.clone());
    backend.on_fill_leds(move |d, c, v| {
        let limit = l(&d, &c).unwrap_or(0);
        let leds = f(&d, &c).map(|c| leds(&c)).unwrap_or_default();
        for led in leds.into_iter().filter(|&led| led < limit) {
            s(d.clone(), c.clone(), Value::LedColor(led, rgb(v)));
        }
    });
    let (s, f) = (send.clone(), found.clone());
    backend.on_set_selected_keys(move |d, c, v| {
        let keys = f(&d, &c)
            .map(|c| c.keys.iter().collect())
            .unwrap_or(Vec::<Key>::new());
        for k in keys.iter().filter(|k| k.selected) {
            s(d.clone(), c.clone(), Value::KeyValue(index(k.led), v));
        }
    });
    let f = found.clone();
    backend.on_select_all_keys(move |d, c, on| {
        if let Some(c) = f(&d, &c) {
            for i in 0..c.keys.row_count() {
                let mut k = c.keys.row_data(i).unwrap();
                k.selected = on;
                c.keys.set_row_data(i, k);
            }
        }
    });
    backend.on_set_text(move |d, c, i, text| {
        // A control the driver disabled takes no writes, from assistive tech either.
        let value = found(&d, &c).filter(|c| !c.disabled);
        let value = value.and_then(|c| from_text(&c, index(i), &text));
        let in_range = |led| below(&d, &c).is_some_and(|limit| led < limit);
        match value {
            Some(Value::LedColor(led, _)) if !in_range(led) => {}
            Some(value) => send(d, c, value),
            None => {}
        }
    });
    Connection {
        tx,
        _refresh: refresh,
        worker,
    }
}

fn find(devices: &ModelRc<Device>, device: &str, control: &str) -> Option<Control> {
    devices
        .iter()
        .find(|d| d.id == device)
        .and_then(|d| d.controls.iter().find(|c| c.id == control))
}

/// The LED count last sent to each strip, until a reply reports it. The worker runs commands
/// in order and only merges adjacent writes to the same target, so LED writes queued now run
/// after that count: LEDs past it would be refused. The widget can't keep this itself: it may
/// be rebuilt (another device selected) while the count is still in flight.
#[derive(Default)]
struct CountBounds(HashMap<(String, String), usize>);

impl CountBounds {
    fn queued(&mut self, device: &str, control: &str, count: usize) {
        self.0.insert((device.into(), control.into()), count);
    }

    /// Releases a strip's bound once a reply reports the count last sent, or for every strip
    /// of a device whose write failed (the device keeps its own count, and the row is rebuilt).
    fn observe(&mut self, d: &worker::DeviceState, after_write: bool) {
        if after_write && d.status != Status::Ok {
            self.0.retain(|(device, _), _| *device != d.id);
            return;
        }
        for c in &d.controls {
            if let Kind::Strip { led_count, .. } = c.kind {
                let key = (d.id.clone(), c.id.clone());
                if self.0.get(&key) == Some(&led_count) {
                    self.0.remove(&key);
                }
            }
        }
    }

    /// How many LEDs from the start may be written: for a strip, its count as the device will
    /// have it when the write runs; every LED otherwise.
    fn limit(&self, device: &str, c: &Control) -> usize {
        match c.kind {
            ControlKind::Strip => {
                let queued = self.0.get(&(device.into(), c.id.to_string()));
                queued.map_or(c.value as usize, |&n| n.min(c.value as usize))
            }
            _ => usize::MAX,
        }
    }
}

/// The LED indices of a per-key or strip control.
fn leds(c: &Control) -> Vec<usize> {
    match c.kind {
        ControlKind::PerKey | ControlKind::PerKeyValue => {
            c.keys.iter().map(|k| index(k.led)).collect()
        }
        _ => (0..index(c.value as i32)).collect(),
    }
}

/// A value from text, as accessibility (and e2e) set-value sends it: "#rrggbb" for colours,
/// an option or action name for choices, a number for per-key values. `i` is the LED or button index.
fn from_text(c: &Control, i: usize, text: &str) -> Option<Value> {
    let option = |names: &ModelRc<SharedString>| names.iter().position(|n| n == text.trim());
    Some(match c.kind {
        ControlKind::Color => Value::Color(parse_hex(text)?),
        ControlKind::Choice => Value::Index(option(&c.options)?),
        ControlKind::PerKey | ControlKind::Strip => Value::LedColor(i, parse_hex(text)?),
        ControlKind::PerKeyValue if c.options.row_count() > 0 => {
            Value::KeyValue(i, option(&c.options)? as f32)
        }
        ControlKind::PerKeyValue => Value::KeyValue(i, text.trim().parse().ok()?),
        ControlKind::ButtonMap => Value::Binding(i, option(&c.options)?),
        _ => return None,
    })
}

/// WCAG relative luminance of an sRGB colour, 0 (black) to 1 (white).
fn luminance(c: Rgb) -> f32 {
    let lin = |v: u8| {
        let v = v as f32 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
}

/// Black or white text, whichever contrasts more with `c`. They are equal at a luminance of
/// about 0.179, and the better one always reaches at least 4.58:1.
fn ink(c: Rgb) -> Color {
    if luminance(c) > 0.179 {
        Color::from_rgb_u8(0, 0, 0)
    } else {
        Color::from_rgb_u8(255, 255, 255)
    }
}

/// Accessible text for a colour; transparent is how the UI marks a colour the device can't report.
fn hex(c: Color) -> String {
    if c.alpha() == 0 {
        return "unknown".into();
    }
    format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue())
}

/// The key nearest to `keys[i]` in direction (dx, dy), by key centres: distance along the
/// direction counts most, so Down goes to the next row before it goes sideways.
fn neighbour(keys: &[Key], i: i32, dx: i32, dy: i32) -> i32 {
    let Some(from) = usize::try_from(i).ok().and_then(|i| keys.get(i)) else {
        return 0;
    };
    let centre = |k: &Key| (k.x + k.w / 2.0, k.y + k.h / 2.0);
    let (fx, fy) = centre(from);
    keys.iter()
        .enumerate()
        .filter_map(|(j, k)| {
            let (x, y) = centre(k);
            let (along, across) = if dx != 0 {
                ((x - fx) * dx as f32, (y - fy).abs())
            } else {
                ((y - fy) * dy as f32, (x - fx).abs())
            };
            // ahead, and not a key half a row to the side when moving along a row
            (along > 0.1 && (dx == 0 || across < 0.5)).then_some((j, along * 4.0 + across))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map_or(i, |(j, _)| j as i32)
}

fn parse_hex(text: &str) -> Option<Rgb> {
    let hex = text.trim().strip_prefix('#')?;
    // from_str_radix would accept a leading '+'
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(hex, 16).ok()?;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

// Slint hands over ints; a negative one would be a UI bug, so it maps to an index no control accepts.
fn index(i: i32) -> usize {
    usize::try_from(i).unwrap_or(usize::MAX)
}

fn rgb(c: Color) -> Rgb {
    [c.red(), c.green(), c.blue()]
}

fn color([r, g, b]: Rgb) -> Color {
    Color::from_rgb_u8(r, g, b)
}

/// An unknown colour becomes transparent, which the UI shows as "—".
fn maybe(c: Option<Rgb>) -> Color {
    c.map(color).unwrap_or_default()
}

fn model<T: Clone + 'static>(items: impl IntoIterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from_iter(items))
}

/// Updates rows in place when the same devices come back, so open popups, scroll positions
/// and widget state survive a refresh; replaces the list only when devices come or go.
fn sync_devices(devices: &VecModel<Device>, new: Vec<Device>) {
    let same =
        devices.row_count() == new.len() && devices.iter().zip(&new).all(|(a, b)| a.id == b.id);
    if !same {
        devices.set_vec(new);
        return;
    }
    for (i, d) in new.into_iter().enumerate() {
        sync_device(devices, i, d, false);
    }
}

/// `after_write`: this is the worker's reply to a Set, not a periodic refresh.
fn sync_device(devices: &VecModel<Device>, row: usize, mut new: Device, after_write: bool) {
    let Some(old) = devices.row_data(row) else {
        return;
    };
    // After a failed write, rebuild the rows so widgets drop the value the device refused.
    // Not on refresh: that would close popups on a device in error every 30 s.
    if after_write && new.state != DeviceState::Ok {
        devices.set_row_data(row, new);
        return;
    }
    if let Some(controls) = old.controls.as_any().downcast_ref::<VecModel<Control>>() {
        let fresh: Vec<Control> = new.controls.iter().collect();
        // A choice whose option list changed counts as a new control: a ComboBox keeps its
        // index across a model change, so only a fresh one shows the device's selection.
        let same = controls.row_count() == fresh.len()
            && controls.iter().zip(&fresh).all(|(a, b)| {
                a.id == b.id && a.kind == b.kind && a.options.iter().eq(b.options.iter())
            });
        if same {
            for (i, mut c) in fresh.into_iter().enumerate() {
                let old = controls.row_data(i).unwrap();
                // Keep every nested model and update its rows, so repeaters don't rebuild:
                // a rebuilt row loses keyboard focus and closes its popup. A ComboBox given a
                // new model would also reset an unknown (-1) selection to the first option.
                c.options = old.options;
                c.bindings = update_rows(&old.bindings, c.bindings, |_, _| {});
                // Key selection lives only in the UI.
                c.keys = update_rows(&old.keys, c.keys, |o, n| n.selected = o.selected);
                controls.set_row_data(i, c);
            }
            new.controls = old.controls.clone();
        }
    }
    if new.controls != old.controls
        || new.name != old.name
        || new.state != old.state
        || new.message != old.message
    {
        devices.set_row_data(row, new);
    }
}

/// Writes `new`'s rows into `old` and returns `old`, when both have the same length;
/// otherwise returns `new`. `keep` copies UI-only state from each old row to the new one.
fn update_rows<T: Clone + PartialEq + 'static>(
    old: &ModelRc<T>,
    new: ModelRc<T>,
    keep: impl Fn(&T, &mut T),
) -> ModelRc<T> {
    if old.row_count() != new.row_count() {
        return new;
    }
    for (i, mut n) in new.iter().enumerate() {
        let o = old.row_data(i).unwrap();
        keep(&o, &mut n);
        if n != o {
            old.set_row_data(i, n);
        }
    }
    old.clone()
}

fn device(d: worker::DeviceState) -> Device {
    let (state, message) = match d.status {
        Status::Ok => (DeviceState::Ok, String::new()),
        Status::Error(m) => (DeviceState::Error, m),
        Status::PermissionDenied(m) => (DeviceState::Permission, m),
        Status::Disconnected => (DeviceState::Disconnected, String::new()),
    };
    Device {
        detail: d.id.clone().into(),
        id: d.id.into(),
        name: d.name.into(),
        state,
        message: message.into(),
        controls: model(d.controls.into_iter().map(control)),
    }
}

fn control(c: model::Control) -> Control {
    let mut out = Control {
        id: c.id.into(),
        label: c.label.into(),
        group: c.group.unwrap_or_default().into(),
        disabled: !c.enabled,
        ..Default::default()
    };
    match c.kind {
        Kind::Color(v) => {
            out.kind = ControlKind::Color;
            out.color = maybe(v);
        }
        Kind::Choice { options, index } => {
            out.kind = ControlKind::Choice;
            out.options = model(options.into_iter().map(SharedString::from));
            out.index = index.map_or(-1, |i| i as i32);
        }
        Kind::Slider {
            value,
            min,
            max,
            step,
            unit,
        } => {
            out.kind = ControlKind::Slider;
            out.unknown = value.is_nan();
            out.value = if value.is_nan() { min } else { value };
            (out.min, out.max, out.step) = (min, max, step);
            out.unit = unit.into();
        }
        Kind::Toggle(on) => {
            out.kind = ControlKind::Toggle;
            out.on = on.unwrap_or(false);
            out.unknown = on.is_none();
        }
        Kind::Action => out.kind = ControlKind::Action,
        Kind::Readout(text) => {
            out.kind = ControlKind::Readout;
            out.text = text.into();
        }
        Kind::PerKey { keys, colors } => {
            out.kind = ControlKind::PerKey;
            (out.cols, out.rows) = extent(&keys);
            out.keys = model(keys.into_iter().map(|k| Key {
                color: maybe(colors.get(k.led_index).copied().flatten()),
                ..key(k)
            }));
        }
        Kind::PerKeyValue {
            keys,
            values,
            min,
            max,
            step,
            unit,
            options,
        } => {
            out.kind = ControlKind::PerKeyValue;
            (out.cols, out.rows) = extent(&keys);
            (out.min, out.max, out.step) = (min, max, step);
            out.unit = unit.into();
            out.options = model(options.into_iter().map(SharedString::from));
            out.keys = model(keys.into_iter().map(|k| {
                // NaN (or no entry) means the device can't report this key's value.
                let value = values.get(k.led_index).copied().unwrap_or(f32::NAN);
                Key {
                    value: if value.is_nan() { 0.0 } else { value },
                    known: !value.is_nan(),
                    ..key(k)
                }
            }));
        }
        Kind::Strip {
            led_count,
            max_leds,
            colors,
        } => {
            out.kind = ControlKind::Strip;
            out.value = led_count as f32;
            out.max = max_leds as f32;
            out.colors = model(colors.into_iter().map(maybe));
        }
        Kind::ButtonMap { buttons, actions } => {
            out.kind = ControlKind::ButtonMap;
            out.bindings = model(buttons.into_iter().map(|(button, action)| Binding {
                button: button.into(),
                action: action as i32,
            }));
            out.options = model(actions.into_iter().map(SharedString::from));
        }
        // shortcut: shown as text until the key-map and macro editors land (#41, rgbgui-9e)
        Kind::KeyMap { keys, .. } => {
            out.kind = ControlKind::Readout;
            out.text = format!("{} keys; editor not available yet", keys.len()).into();
        }
        Kind::Macros { macros, .. } => {
            out.kind = ControlKind::Readout;
            out.text = format!("{} macros; editor not available yet", macros.len()).into();
        }
    }
    out
}

fn key(k: model::Key) -> Key {
    Key {
        label: k.label.into(),
        led: k.led_index as i32,
        x: k.x,
        y: k.y,
        w: k.w,
        h: k.h,
        ..Default::default()
    }
}

/// Layout width and height in key units, which the keyboard widget sizes itself by.
fn extent(keys: &[model::Key]) -> (f32, f32) {
    keys.iter().fold((0.0, 0.0), |(w, h), k| {
        (f32::max(w, k.x + k.w), f32::max(h, k.y + k.h))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_round_trip() {
        assert_eq!(rgb(color([1, 128, 255])), [1, 128, 255]);
    }

    #[test]
    fn per_key_takes_colour_by_led_index() {
        let key = |label: &str, led| model::Key {
            label: label.into(),
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            led_index: led,
        };
        let c = control(model::Control::new(
            "k",
            "Keys",
            Kind::PerKey {
                keys: vec![key("A", 1), key("B", 0)],
                colors: vec![Some([255, 0, 0]), Some([0, 255, 0])],
            },
        ));
        let keys: Vec<Key> = c.keys.iter().collect();
        assert_eq!((keys[0].led, rgb(keys[0].color)), (1, [0, 255, 0]));
        assert_eq!((keys[1].led, rgb(keys[1].color)), (0, [255, 0, 0]));
    }

    #[test]
    fn sync_keeps_the_controls_model_when_the_same_controls_return() {
        let dev = |v: f32| Device {
            id: "mock:a".into(),
            controls: model([control(model::Control::new(
                "s",
                "S",
                Kind::Slider {
                    value: v,
                    min: 0.0,
                    max: 10.0,
                    step: 1.0,
                    unit: String::new(),
                },
            ))]),
            ..Default::default()
        };
        let devices = VecModel::from(vec![dev(1.0)]);
        let before = devices.row_data(0).unwrap().controls;
        sync_devices(&devices, vec![dev(5.0)]);
        let after = devices.row_data(0).unwrap().controls;
        assert!(before == after, "controls model was replaced");
        assert_eq!(after.row_data(0).unwrap().value, 5.0);
    }

    #[test]
    fn a_failed_write_replaces_the_controls_model() {
        let dev = |state| Device {
            id: "mock:a".into(),
            state,
            controls: model([control(model::Control::new(
                "t",
                "T",
                Kind::Toggle(Some(false)),
            ))]),
            ..Default::default()
        };
        let devices = VecModel::from(vec![dev(DeviceState::Ok)]);
        let before = devices.row_data(0).unwrap().controls;
        sync_devices(&devices, vec![dev(DeviceState::Error)]);
        let refreshed = devices.row_data(0).unwrap();
        assert!(before == refreshed.controls, "a refresh rebuilt the rows");
        assert_eq!(refreshed.state, DeviceState::Error);
        sync_device(&devices, 0, dev(DeviceState::Error), true);
        assert!(before != devices.row_data(0).unwrap().controls);
    }

    #[test]
    fn fill_covers_every_led_of_a_strip() {
        let strip = control(model::Control::new(
            "s",
            "S",
            Kind::Strip {
                led_count: 3,
                max_leds: 8,
                colors: vec![None; 3],
            },
        ));
        let devices = model([Device {
            id: "d".into(),
            controls: model([strip]),
            ..Default::default()
        }]);
        assert_eq!(leds(&find(&devices, "d", "s").unwrap()), vec![0, 1, 2]);
    }

    fn mk(label: &str, led: usize) -> model::Key {
        model::Key {
            label: label.into(),
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            led_index: led,
        }
    }

    #[test]
    fn per_key_value_marks_unknown_values() {
        let kind = Kind::PerKeyValue {
            keys: vec![mk("A", 0), mk("B", 1)],
            values: vec![2.0, f32::NAN],
            min: 0.1,
            max: 4.0,
            step: 0.1,
            unit: "mm".into(),
            options: vec![],
        };
        let keys: Vec<Key> = control(model::Control::new("a", "A", kind))
            .keys
            .iter()
            .collect();
        assert!(keys[0].known && keys[0].value == 2.0);
        assert!(!keys[1].known);
    }

    #[test]
    fn text_values_follow_the_control_kind() {
        let colour = control(model::Control::new("c", "C", Kind::Color(Some([0; 3]))));
        assert_eq!(
            from_text(&colour, 0, "#0a0B0c"),
            Some(Value::Color([10, 11, 12]))
        );
        assert_eq!(from_text(&colour, 0, "red"), None);
        let choice = control(model::Control::new(
            "m",
            "M",
            Kind::Choice {
                options: vec!["Static".into(), "Wave".into()],
                index: Some(0),
            },
        ));
        assert_eq!(from_text(&choice, 0, "Wave"), Some(Value::Index(1)));
        assert_eq!(from_text(&choice, 0, "Nope"), None);
        let modes = control(model::Control::new(
            "k",
            "K",
            Kind::PerKeyValue {
                keys: vec![mk("A", 3)],
                values: vec![f32::NAN; 4],
                min: 0.0,
                max: 0.0,
                step: 0.0,
                unit: String::new(),
                options: vec!["Normal".into(), "Rapid trigger".into()],
            },
        ));
        assert_eq!(
            from_text(&modes, 3, "Rapid trigger"),
            Some(Value::KeyValue(3, 1.0))
        );
    }

    #[test]
    fn selection_survives_an_update() {
        let keys = |selected| {
            model([Key {
                led: 0,
                selected,
                ..Default::default()
            }])
        };
        let (old, new) = (keys(true), keys(false));
        let kept = update_rows(&old, new, |o, n| n.selected = o.selected);
        assert!(kept == old, "keys model was replaced");
        assert!(kept.row_data(0).unwrap().selected);
    }

    #[test]
    fn a_changed_option_list_rebuilds_the_controls() {
        let dev = |options: &[&str]| Device {
            id: "d".into(),
            controls: model([control(model::Control::new(
                "m",
                "M",
                Kind::Choice {
                    options: options.iter().map(|s| s.to_string()).collect(),
                    index: Some(1),
                },
            ))]),
            ..Default::default()
        };
        let devices = VecModel::from(vec![dev(&["A", "B", "C"])]);
        let before = devices.row_data(0).unwrap().controls;
        sync_devices(&devices, vec![dev(&["A", "C"])]);
        assert!(before != devices.row_data(0).unwrap().controls);
    }

    #[test]
    fn unknown_values_map_to_the_ui_markers() {
        let c = |kind| control(model::Control::new("x", "X", kind));
        assert_eq!(c(Kind::Color(None)).color, Color::default());
        assert_eq!(hex(c(Kind::Color(None)).color), "unknown");
        let choice = Kind::Choice {
            options: vec!["A".into()],
            index: None,
        };
        assert_eq!(c(choice).index, -1);
        let toggle = c(Kind::Toggle(None));
        assert!(toggle.unknown && !toggle.on);
        let slider = Kind::Slider {
            value: f32::NAN,
            min: 1.0,
            max: 5.0,
            step: 1.0,
            unit: String::new(),
        };
        let slider = c(slider);
        assert!(slider.unknown && slider.value == 1.0);
    }

    #[test]
    fn unchanged_options_keep_their_model() {
        let choice = |i| Kind::Choice {
            options: vec!["A".into(), "B".into()],
            index: i,
        };
        let dev = |i| Device {
            id: "d".into(),
            controls: model([control(model::Control::new("m", "M", choice(i)))]),
            ..Default::default()
        };
        let devices = VecModel::from(vec![dev(None)]);
        let before = devices
            .row_data(0)
            .unwrap()
            .controls
            .row_data(0)
            .unwrap()
            .options;
        sync_devices(&devices, vec![dev(Some(1))]);
        let after = devices.row_data(0).unwrap().controls.row_data(0).unwrap();
        assert!(before == after.options, "options model was replaced");
        assert_eq!(after.index, 1);
    }

    /// A stand-in worker taking `ms` per command and honouring `stop` between commands, like
    /// worker::run_until. Returns the Connection and (commands started, commands finished).
    type Counts = std::sync::Arc<(
        std::sync::atomic::AtomicUsize,
        std::sync::atomic::AtomicUsize,
    )>;

    fn stand_in(
        ms: u64,
        queued: usize,
    ) -> (Connection, Rc<RefCell<Option<Sender<Command>>>>, Counts) {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        let (tx, rx) = std::sync::mpsc::channel::<Command>();
        let counts = std::sync::Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let (c, flag) = (counts.clone(), stop.clone());
        let handle = thread::spawn(move || {
            for _ in rx {
                if flag.load(Ordering::Acquire) {
                    return;
                }
                c.0.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(ms));
                c.1.fetch_add(1, Ordering::SeqCst);
            }
        });
        let slot = Rc::new(RefCell::new(Some(tx)));
        for _ in 0..queued {
            slot.borrow()
                .as_ref()
                .unwrap()
                .send(Command::Refresh)
                .unwrap();
        }
        let connection = Connection {
            tx: slot.clone(),
            _refresh: Timer::default(),
            worker: worker::Worker { handle, stop },
        };
        (connection, slot, counts)
    }

    #[test]
    fn finish_drains_the_queue_and_returns_without_waiting_for_the_deadline() {
        let (connection, slot, counts) = stand_in(5, 20);
        // A callback still holding the slot must not keep the channel open.
        let _callback = slot;
        let started = Instant::now();
        connection.finish(Duration::from_secs(10));
        assert_eq!(counts.1.load(Ordering::SeqCst), 20, "queue not drained");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "waited for the deadline"
        );
    }

    #[test]
    fn finish_at_the_deadline_completes_the_command_in_flight_and_drops_the_rest() {
        let (connection, _slot, counts) = stand_in(150, 20);
        connection.finish(Duration::from_millis(400));
        let (started, finished) = (
            counts.0.load(Ordering::SeqCst),
            counts.1.load(Ordering::SeqCst),
        );
        assert_eq!(started, finished, "a command was cut off");
        assert!((2..20).contains(&finished), "{finished} of 20 ran");
    }

    #[test]
    fn arrows_move_to_the_nearest_key_in_that_direction() {
        let k = |x: f32, y: f32, w: f32| Key {
            x,
            y,
            w,
            h: 1.0,
            ..Default::default()
        };
        // Tab (1.5 wide), Q, W on row 1; Caps (1.75), A on row 2
        let keys = [
            k(0.0, 1.0, 1.5),
            k(1.5, 1.0, 1.0),
            k(2.5, 1.0, 1.0),
            k(0.0, 2.0, 1.75),
            k(1.75, 2.0, 1.0),
        ];
        assert_eq!(neighbour(&keys, 1, 1, 0), 2, "Q right is W");
        assert_eq!(neighbour(&keys, 1, -1, 0), 0, "Q left is Tab");
        assert_eq!(neighbour(&keys, 0, -1, 0), 0, "nothing left of Tab");
        assert_eq!(neighbour(&keys, 1, 0, 1), 4, "Q down is A");
        assert_eq!(neighbour(&keys, 4, 0, -1), 1, "A up is Q");
    }

    #[test]
    fn hex_refuses_a_sign() {
        assert_eq!(parse_hex("#+12345"), None);
        assert_eq!(parse_hex("#0a0b0c"), Some([10, 11, 12]));
    }

    #[test]
    fn key_labels_reach_wcag_aa_on_every_colour() {
        let contrast = |a: f32, b: f32| (a.max(b) + 0.05) / (a.min(b) + 0.05);
        let mut worst = f32::MAX;
        for r in (0..=255).step_by(5) {
            for g in (0..=255).step_by(5) {
                for b in (0..=255).step_by(5) {
                    let c = [r as u8, g as u8, b as u8];
                    let text = if ink(c) == Color::from_rgb_u8(0, 0, 0) {
                        0.0
                    } else {
                        1.0
                    };
                    worst = worst.min(contrast(luminance(c), text));
                }
            }
        }
        assert!(worst >= 4.5, "worst label contrast {worst}");
        // the review's example: black gave 3.81:1 here
        assert_eq!(ink([0x9a, 0x00, 0xfe]), Color::from_rgb_u8(255, 255, 255));
    }

    fn strip_state(id: &str, count: usize, status: Status) -> worker::DeviceState {
        worker::DeviceState {
            id: "mock:motherboard".into(),
            name: "M".into(),
            kind: model::DeviceKind::Motherboard,
            status,
            controls: vec![model::Control::new(
                id,
                "D_LED1",
                Kind::Strip {
                    led_count: count,
                    max_leds: 120,
                    colors: vec![None; count],
                },
            )],
        }
    }

    /// The UI's view of the strip: the count the device last reported.
    fn shown(count: usize) -> Control {
        control(strip_state("dled1", count, Status::Ok).controls.remove(0))
    }

    #[test]
    fn the_bound_holds_until_the_last_count_sent_is_reported() {
        let mut b = CountBounds::default();
        // two counts in flight: 40, then 20, over a strip of 30
        b.queued("mock:motherboard", "dled1", 40);
        b.queued("mock:motherboard", "dled1", 20);
        assert_eq!(b.limit("mock:motherboard", &shown(30)), 20);
        // the reply to 40 arrives while 20 is still queued: still 20
        b.observe(&strip_state("dled1", 40, Status::Ok), true);
        assert_eq!(b.limit("mock:motherboard", &shown(40)), 20);
        // a refresh in between changes nothing
        b.observe(&strip_state("dled1", 40, Status::Ok), false);
        assert_eq!(b.limit("mock:motherboard", &shown(40)), 20);
        // the reply to 20 releases it
        b.observe(&strip_state("dled1", 20, Status::Ok), true);
        assert_eq!(b.limit("mock:motherboard", &shown(20)), 20);
        assert!(b.0.is_empty());
    }

    #[test]
    fn the_bound_outlives_the_widget_and_an_error_releases_it() {
        let mut b = CountBounds::default();
        // shrink to 10; the widget is rebuilt (another device selected) and shows 30 again
        b.queued("mock:motherboard", "dled1", 10);
        assert_eq!(b.limit("mock:motherboard", &shown(30)), 10);
        // the device refuses a count: it keeps its own, and the bound goes
        b.queued("mock:motherboard", "dled1", 500);
        b.observe(
            &strip_state("dled1", 30, Status::Error("refused".into())),
            true,
        );
        assert_eq!(b.limit("mock:motherboard", &shown(30)), 30);
        // per-key LEDs are never bounded
        let keys = control(model::Control::new(
            "k",
            "K",
            Kind::PerKey {
                keys: vec![],
                colors: vec![],
            },
        ));
        assert_eq!(b.limit("mock:motherboard", &keys), usize::MAX);
    }

    /// The case from the #56 review, through the real worker and mock: two counts and a Fill
    /// are queued before the worker runs (as behind a slow device). With the bound, no LED
    /// write is refused; with the device's count, as before, they are.
    #[test]
    fn a_fill_behind_two_queued_counts_writes_nothing_the_device_refuses() {
        let run = |fill_to: &dyn Fn(&CountBounds) -> usize| {
            let mut b = CountBounds::default();
            let (tx, rx) = std::sync::mpsc::channel();
            let set = |value| Command::Set {
                device: "mock:motherboard".into(),
                control: "dled1".into(),
                value,
            };
            for n in [40, 20] {
                b.queued("mock:motherboard", "dled1", n);
                tx.send(set(Value::LedCount(n))).unwrap();
            }
            for led in 0..fill_to(&b) {
                tx.send(set(Value::LedColor(led, [1, 2, 3]))).unwrap();
            }
            drop(tx);
            let errors = RefCell::new(0);
            worker::run(rgbgui::devices::mock::probe().unwrap(), rx, |u| {
                if let Update::Device(d) = u {
                    *errors.borrow_mut() += matches!(d.status, Status::Error(_)) as usize;
                }
            });
            errors.into_inner()
        };
        // the UI still shows the device's 30 LEDs while both counts are in flight
        assert_eq!(run(&|b| b.limit("mock:motherboard", &shown(30))), 0);
        assert!(run(&|_| 30) > 0, "the test must fail without the bound");
    }
}
