//! Device I/O on its own thread. The UI sends `Command`s and gets `Update`s back on the
//! Slint event loop.

use crate::devices;
use crate::model::{Control, Device, DeviceKind, Value};
use std::io;
use std::mem::discriminant;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    /// Re-read every device, for example to update battery levels.
    Refresh,
    Set {
        device: String,
        control: String,
        value: Value,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Ok,
    Error(String),
    PermissionDenied(String),
    Disconnected,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceState {
    pub id: String,
    pub name: String,
    pub kind: DeviceKind,
    pub status: Status,
    /// The last list read from the device: kept when a read fails.
    pub controls: Vec<Control>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Update {
    /// After detection and after each `Refresh`.
    Devices(Vec<DeviceState>),
    /// After each `Set`, whether it worked or not.
    Device(DeviceState),
}

/// Detects devices on a new thread and serves commands there. `apply` runs on the Slint
/// event loop, so it can build models and touch the window. Call it after the window exists:
/// an update that arrives before the event loop runs is dropped.
pub fn spawn(apply: impl Fn(Update) + Send + Clone + 'static) -> Sender<Command> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        run(devices::detect(), rx, |update| {
            let apply = apply.clone();
            if let Err(e) = slint::invoke_from_event_loop(move || apply(update)) {
                eprintln!("worker: event loop gone: {e}");
            }
        })
    });
    tx
}

/// The worker loop, separate from Slint so tests can drive it.
pub fn run(devices: Vec<Box<dyn Device>>, commands: Receiver<Command>, send: impl Fn(Update)) {
    let mut devices: Vec<_> = devices.into_iter().map(|d| (d, Vec::new())).collect();
    let refresh = |devices: &mut Vec<(Box<dyn Device>, Vec<Control>)>| {
        Update::Devices(
            devices
                .iter_mut()
                .map(|(d, cache)| state(d.as_mut(), cache, Ok(())))
                .collect(),
        )
    };
    send(refresh(&mut devices));
    while let Ok(first) = commands.recv() {
        for command in coalesce(first, commands.try_iter()) {
            match command {
                Command::Refresh => send(refresh(&mut devices)),
                Command::Set {
                    device,
                    control,
                    value,
                } => {
                    let Some((d, cache)) = devices.iter_mut().find(|(d, _)| d.id() == device)
                    else {
                        eprintln!("worker: no device {device}");
                        continue;
                    };
                    let written = d.set(&control, &value);
                    send(Update::Device(state(d.as_mut(), cache, written)));
                }
            }
        }
    }
}

/// Drops a queued write when the very next command writes the same target, so dragging a
/// colour picker or slider doesn't queue a write per mouse move. Only adjacent writes merge:
/// anything in between (an LED count, a mode, a press) may change what the earlier one means.
fn coalesce(first: Command, rest: impl Iterator<Item = Command>) -> Vec<Command> {
    let queued: Vec<_> = std::iter::once(first).chain(rest).collect();
    let key = |c: &Command| match c {
        // a press is not idempotent: two presses stay two
        Command::Set {
            value: Value::Trigger,
            ..
        } => None,
        Command::Refresh => Some(Default::default()),
        Command::Set {
            device,
            control,
            value,
        } => {
            let slot = match value {
                Value::LedColor(i, _) | Value::Binding(i, _) | Value::KeyValue(i, _) => Some(*i),
                _ => None,
            };
            Some((
                device.clone(),
                control.clone(),
                Some(discriminant(value)),
                slot,
            ))
        }
    };
    let keys: Vec<_> = queued.iter().map(key).collect();
    queued
        .into_iter()
        .enumerate()
        .filter(|(i, _)| keys[*i].is_none() || keys.get(i + 1) != Some(&keys[*i]))
        .map(|(_, c)| c)
        .collect()
}

fn state(
    device: &mut dyn Device,
    cache: &mut Vec<Control>,
    written: io::Result<()>,
) -> DeviceState {
    let read = device.controls().map(|c| *cache = c);
    let status = match written.and(read) {
        Ok(()) => Status::Ok,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            Status::PermissionDenied(e.to_string())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENODEV) => {
            Status::Disconnected
        }
        Err(e) => Status::Error(e.to_string()),
    };
    DeviceState {
        id: device.id(),
        name: device.name(),
        kind: device.kind(),
        status,
        controls: cache.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Kind;

    fn set(control: &str, value: Value) -> Command {
        Command::Set {
            device: "mock:mouse".into(),
            control: control.into(),
            value,
        }
    }

    #[test]
    fn coalesce_merges_only_adjacent_writes_to_the_same_target() {
        let out = coalesce(
            set("dpi", Value::Number(800.0)),
            [
                set("dpi", Value::Number(850.0)),
                set("dpi", Value::Number(900.0)),
                set("strip", Value::LedColor(5, [1, 1, 1])),
                set("strip", Value::LedCount(3)),
                set("strip", Value::LedColor(5, [2, 2, 2])),
                Command::Refresh,
                Command::Refresh,
                set("save", Value::Trigger),
                set("save", Value::Trigger),
            ]
            .into_iter(),
        );
        assert_eq!(
            out,
            vec![
                set("dpi", Value::Number(900.0)),
                // the LED count in between may change what LED 5 is: both writes stay
                set("strip", Value::LedColor(5, [1, 1, 1])),
                set("strip", Value::LedCount(3)),
                set("strip", Value::LedColor(5, [2, 2, 2])),
                Command::Refresh,
                set("save", Value::Trigger),
                set("save", Value::Trigger),
            ]
        );
    }

    #[test]
    fn coalesce_does_not_merge_across_a_press() {
        let queued = vec![
            set("color", Value::Color([1, 0, 0])),
            set("save", Value::Trigger),
            set("color", Value::Color([2, 0, 0])),
        ];
        assert_eq!(
            coalesce(queued[0].clone(), queued[1..].iter().cloned()),
            queued
        );
    }

    #[test]
    fn run_on_mock_reports_devices_writes_and_errors() {
        let (tx, rx) = mpsc::channel();
        let (utx, urx) = mpsc::channel();
        tx.send(set("dpi", Value::Number(3200.0))).unwrap();
        tx.send(set("dpi", Value::Bool(true))).unwrap();
        drop(tx);
        run(devices::mock::probe().unwrap(), rx, |u| {
            utx.send(u).unwrap()
        });
        let updates: Vec<_> = urx.try_iter().collect();

        let Update::Devices(list) = &updates[0] else {
            panic!()
        };
        assert!(
            list.iter()
                .any(|d| d.id == "mock:mouse" && d.status == Status::Ok && !d.controls.is_empty())
        );
        assert!(
            list.iter()
                .any(|d| matches!(d.status, Status::PermissionDenied(_)))
        );

        let Update::Device(mouse) = &updates[1] else {
            panic!()
        };
        assert_eq!(mouse.status, Status::Ok);
        assert!(matches!(
            mouse.controls[0].kind,
            Kind::Slider { value: 3200.0, .. }
        ));

        let Update::Device(mouse) = &updates[2] else {
            panic!()
        };
        assert!(matches!(mouse.status, Status::Error(_)));
        assert!(matches!(
            mouse.controls[0].kind,
            Kind::Slider { value: 3200.0, .. }
        ));
    }
}
