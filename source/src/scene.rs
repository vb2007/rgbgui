//! Replaying control changes through `Device::set`, and showing a lighting scene on every
//! device (#76). #82 (reapply at login and on reconnect) replays its saved changes through
//! `replay` too, so both paths report failures the same way.

use crate::model::{Device, Fit, Scene, ScenePlan, Value};
use std::io;

/// What a replay did: the indices of the changes `set` accepted, and every failure.
#[derive(Debug, Default)]
pub struct Replay {
    pub applied: Vec<usize>,
    pub failed: Vec<(usize, io::Error)>,
}

/// Sends `changes` through `set` in order. After a failure it goes on only while `keep_going`
/// says so, for example past a stale value the device now refuses, but not past a lost device.
pub fn replay(
    device: &mut dyn Device,
    changes: &[(String, Value)],
    keep_going: impl Fn(&io::Error) -> bool,
) -> Replay {
    let mut r = Replay::default();
    for (i, (control, value)) in changes.iter().enumerate() {
        match device.set(control, value) {
            Ok(()) => r.applied.push(i),
            Err(e) => {
                let go_on = keep_going(&e);
                r.failed.push((i, e));
                if !go_on {
                    break;
                }
            }
        }
    }
    r
}

/// `replay` that stops at the first failure and returns its index.
pub fn apply(
    device: &mut dyn Device,
    changes: &[(String, Value)],
) -> Result<(), (usize, io::Error)> {
    match replay(device, changes, |_| false).failed.pop() {
        Some(failure) => Err(failure),
        None => Ok(()),
    }
}

/// One device's part of a scene, for the report.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneResult {
    pub device: String,
    pub fit: Fit,
    /// The change that failed and why; the changes after it weren't sent.
    pub error: Option<String>,
}

/// The order to apply plans in, from each plan's `slow` flag: devices that pace their writes
/// last, so the scene shows on the fast ones first. Stable otherwise.
pub fn order(slow: &[bool]) -> Vec<usize> {
    let mut i: Vec<usize> = (0..slow.len()).collect();
    i.sort_by_key(|&n| slow[n]);
    i
}

/// Applies one device's plan. A plan that presses an action (a `Trigger`: save, apply, reset)
/// is refused before anything is sent, whatever the driver planned. The error is the control
/// it failed on and the device's own error, kind and OS code intact, so a lost device still
/// reads as disconnected.
pub fn run(device: &mut dyn Device, plan: &ScenePlan) -> Result<(), (String, io::Error)> {
    if let Some((id, _)) = plan.changes.iter().find(|(_, v)| *v == Value::Trigger) {
        let e = io::Error::new(
            io::ErrorKind::InvalidInput,
            "a scene never presses an action",
        );
        return Err((id.clone(), e));
    }
    apply(device, &plan.changes).map_err(|(i, e)| (plan.changes[i].0.clone(), e))
}

/// The scenes `rgbgui --scene` accepts (#143), for messages.
pub const FORMS: &str = "off, white, rainbow or static:RRGGBB";

/// Parses a `--scene` argument. It also reads the running instance's socket, so only these
/// exact forms pass: `off`, `white`, `rainbow`, `static:` and 6 hex digits.
pub fn parse(arg: &str) -> Result<Scene, String> {
    let hex = |h: &str| {
        let ok = h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit());
        let byte = |i| u8::from_str_radix(&h[i..i + 2], 16).ok();
        ok.then(|| Some([byte(0)?, byte(2)?, byte(4)?])).flatten()
    };
    match arg {
        "off" => Ok(Scene::Off),
        "white" => Ok(Scene::Static([255, 255, 255])),
        "rainbow" => Ok(Scene::Rainbow),
        _ => arg
            .strip_prefix("static:")
            .and_then(hex)
            .map(Scene::Static)
            .ok_or_else(|| format!("unknown scene {arg:?}: use {FORMS}")),
    }
}

/// For drivers' tests: whether `plan` fits `controls` (the driver's full state). Every change
/// names an existing control that isn't an `Action`, with a value that control accepts, applied
/// in order to a copy. An unsupported plan has no changes.
#[cfg(test)]
pub(crate) fn check_plan(
    controls: &[crate::model::Control],
    plan: &ScenePlan,
) -> Result<(), String> {
    use crate::model::Kind;
    if matches!(plan.fit, Fit::Unsupported(_)) && !plan.changes.is_empty() {
        return Err("an unsupported plan has changes".into());
    }
    let mut state = controls.to_vec();
    for (id, value) in &plan.changes {
        if *value == Value::Trigger {
            return Err(format!("{id}: a press"));
        }
        match state.iter().find(|c| c.id == *id) {
            None => return Err(format!("{id}: no such control")),
            Some(c) if c.kind == Kind::Action => return Err(format!("{id}: an Action")),
            Some(_) => {}
        }
        crate::model::apply(&mut state, id, value).map_err(|e| format!("{id}: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_accepts_only_the_listed_forms() {
        assert_eq!(parse("off"), Ok(Scene::Off));
        assert_eq!(parse("white"), Ok(Scene::Static([255, 255, 255])));
        assert_eq!(parse("rainbow"), Ok(Scene::Rainbow));
        assert_eq!(parse("static:ff8000"), Ok(Scene::Static([255, 128, 0])));
        assert_eq!(parse("static:0A0b0C"), Ok(Scene::Static([10, 11, 12])));
        for bad in [
            "",
            "Off",
            "OFF",
            " off",
            "off ",
            "off\n",
            "rainbow\0",
            "static:",
            "static:fff",
            "static:12345",
            "static:1234567",
            "static:gg0000",
            "static:#ff0000",
            "#ff0000",
            "ff0000",
            "static: ff000",
            "static:ff 000",
            "static:+f0000",
            "static:ff0000\n",
            "STATIC:ff0000",
            "static:ff0000,00ff00",
            "two:ff0000,00ff00",
            "scene off",
            "static:ff000é",
        ] {
            let e = parse(bad).expect_err(bad);
            assert!(e.contains(FORMS), "{bad:?}: {e}");
        }
    }
    use crate::model::{Control, DeviceKind, Kind, Scene};

    /// Records every set; fails the ones named in `refuse` with `kind`.
    struct Fake {
        id: &'static str,
        sets: Vec<String>,
        refuse: Vec<&'static str>,
        kind: io::ErrorKind,
        plan: ScenePlan,
    }

    impl Fake {
        fn new(id: &'static str, plan: ScenePlan) -> Self {
            Self {
                id,
                sets: Vec::new(),
                refuse: Vec::new(),
                kind: io::ErrorKind::InvalidInput,
                plan,
            }
        }
    }

    impl Device for Fake {
        fn id(&self) -> String {
            self.id.into()
        }
        fn name(&self) -> String {
            self.id.into()
        }
        fn kind(&self) -> DeviceKind {
            DeviceKind::Other
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            Ok(vec![Control::new("x", "x", Kind::Action)])
        }
        fn set(&mut self, control: &str, _value: &Value) -> io::Result<()> {
            if self.refuse.contains(&control) {
                return Err(io::Error::new(self.kind, format!("{control} refused")));
            }
            self.sets.push(control.into());
            Ok(())
        }
        fn scene(&self, _scene: &Scene) -> ScenePlan {
            self.plan.clone()
        }
    }

    fn changes(ids: &[&str]) -> Vec<(String, Value)> {
        ids.iter()
            .map(|id| (id.to_string(), Value::Index(0)))
            .collect()
    }

    #[test]
    fn replay_goes_on_past_refusals_only_while_asked() {
        let mut d = Fake::new("d", ScenePlan::unsupported(""));
        d.refuse = vec!["b", "d"];
        let all = changes(&["a", "b", "c", "d", "e"]);
        let r = replay(&mut d, &all, |e| e.kind() == io::ErrorKind::InvalidInput);
        assert_eq!(r.applied, [0, 2, 4]);
        assert_eq!(r.failed.iter().map(|f| f.0).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(d.sets, ["a", "c", "e"]);

        let mut d = Fake::new("d", ScenePlan::unsupported(""));
        d.refuse = vec!["b"];
        d.kind = io::ErrorKind::NotFound;
        let r = replay(&mut d, &all, |e| e.kind() == io::ErrorKind::InvalidInput);
        assert_eq!((r.applied, d.sets.len()), (vec![0], 1));
        assert_eq!(r.failed.len(), 1);
    }

    #[test]
    fn apply_stops_at_the_first_failure_and_names_it() {
        let mut d = Fake::new("d", ScenePlan::unsupported(""));
        d.refuse = vec!["b"];
        let (i, e) = apply(&mut d, &changes(&["a", "b", "c"])).unwrap_err();
        assert_eq!((i, e.to_string()), (1, "b refused".into()));
        assert_eq!(d.sets, ["a"]);
        assert!(apply(&mut d, &changes(&["a", "c"])).is_ok());
    }

    #[test]
    fn slow_devices_go_last_and_run_names_the_failed_change() {
        assert_eq!(order(&[true, false, false]), [1, 2, 0]);

        let mut d = Fake::new("d", ScenePlan::unsupported(""));
        d.refuse = vec!["f1"];
        d.kind = io::ErrorKind::PermissionDenied;
        let (id, e) = run(&mut d, &ScenePlan::close(changes(&["f1", "f2"]), "near")).unwrap_err();
        assert_eq!(
            (id.as_str(), e.kind()),
            ("f1", io::ErrorKind::PermissionDenied)
        );
        assert_eq!(e.to_string(), "f1 refused");
        assert!(d.sets.is_empty());
    }

    #[test]
    fn a_press_in_a_plan_is_refused_before_anything_is_sent() {
        let mut d = Fake::new("d", ScenePlan::unsupported(""));
        let plan = ScenePlan::exact(vec![
            ("color".into(), Value::Index(0)),
            ("save".into(), Value::Trigger),
        ]);
        let (id, e) = run(&mut d, &plan).unwrap_err();
        assert_eq!(
            (id.as_str(), e.kind()),
            ("save", io::ErrorKind::InvalidInput)
        );
        assert!(d.sets.is_empty());
        let controls = [Control::new("save", "Save", Kind::Action)];
        let press = ScenePlan::exact(vec![("save".into(), Value::Trigger)]);
        assert!(check_plan(&controls, &press).is_err());
        // a press on a control that isn't an Action is refused as a press, too
        let colour = [Control::new("c", "Colour", Kind::Color(None))];
        let press = ScenePlan::exact(vec![("c".into(), Value::Trigger)]);
        assert_eq!(check_plan(&colour, &press), Err("c: a press".into()));
    }

    #[test]
    fn the_default_plan_is_unsupported_and_empty() {
        struct Bare;
        impl Device for Bare {
            fn id(&self) -> String {
                "bare".into()
            }
            fn name(&self) -> String {
                "bare".into()
            }
            fn kind(&self) -> DeviceKind {
                DeviceKind::Other
            }
            fn controls(&mut self) -> io::Result<Vec<Control>> {
                Ok(Vec::new())
            }
            fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
                panic!("a scene must not write to a device without a plan")
            }
        }
        let p = Bare.scene(&Scene::Off);
        assert!(p.changes.is_empty() && matches!(p.fit, Fit::Unsupported(_)));
        run(&mut Bare, &p).unwrap();
    }
}
