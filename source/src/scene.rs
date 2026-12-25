//! Showing a lighting scene on every device (#76) through `Device::apply_scene` (one `set` per
//! change unless the driver writes a whole look at once, #198), and replaying control changes
//! through `Device::set`, which #82 (reapply at login and on reconnect) uses for saved changes.

use crate::model::{Device, Fit, Scene, ScenePlan, Value};
use std::collections::BTreeMap;
use std::io;
use std::time::Duration;

/// What a replay did: the indices of the changes `set` accepted, and every failure.
#[derive(Debug, Default)]
pub struct Replay {
    pub applied: Vec<usize>,
    pub failed: Vec<(usize, io::Error)>,
}

/// Sends `changes` in order through `Device::apply_scene`, so a driver that can write a whole
/// look at once does. After a failure it goes on with the changes after it only while
/// `keep_going` says so, for example past a stale value the device now refuses, but not past a
/// lost device.
pub fn replay(
    device: &mut dyn Device,
    changes: &[(String, Value)],
    keep_going: impl Fn(&io::Error) -> bool,
) -> Replay {
    let mut r = Replay::default();
    let mut next = 0;
    while next < changes.len() {
        let Err((i, e)) = device.apply_scene(&changes[next..]) else {
            r.applied.extend(next..changes.len());
            break;
        };
        // trusted only this far, as in `run`: the caller indexes `changes` by it
        let i = (next + i).min(changes.len() - 1);
        r.applied.extend(next..i);
        let go_on = keep_going(&e);
        r.failed.push((i, e));
        if !go_on {
            break;
        }
        next = i + 1;
    }
    r
}

/// One device's part of a scene, for the report.
#[derive(Clone, Debug, PartialEq)]
pub struct SceneResult {
    pub device: String,
    pub fit: Fit,
    /// The change that failed and why; the changes after it weren't sent.
    pub error: Option<String>,
}

/// The order to apply plans in, cheapest first by each plan's `cost` (#198), so the scene shows
/// on the quick devices first and none waits behind a slower one. Stable otherwise.
pub fn order(cost: &[Duration]) -> Vec<usize> {
    let mut i: Vec<usize> = (0..cost.len()).collect();
    i.sort_by_key(|&n| cost[n]);
    i
}

/// Applies one device's plan. A plan that presses an action (a `Trigger`: save, apply, reset)
/// is refused before anything is sent, whatever the driver planned. The error is the index
/// of the change it failed on (a plan may write one control twice) and the device's own
/// error, kind and OS code intact, so a lost device still reads as disconnected.
pub fn run(device: &mut dyn Device, plan: &ScenePlan) -> Result<(), (usize, io::Error)> {
    if let Some(i) = plan.changes.iter().position(|(_, v)| *v == Value::Trigger) {
        let e = io::Error::new(
            io::ErrorKind::InvalidInput,
            "a scene never presses an action",
        );
        return Err((i, e));
    }
    // the index from a driver's override is trusted only this far: the worker slices by it
    let last = plan.changes.len().saturating_sub(1);
    device
        .apply_scene(&plan.changes)
        .map_err(|(i, e)| (i.min(last), e))
}

/// The scenes `rgbgui --scene` accepts (#143), for messages.
pub const FORMS: &str = "off, white, rainbow, static:RRGGBB, two:RRGGBB,RRGGBB";
/// What a saved scene's name may be, for messages.
pub const NAME_RULE: &str =
    "a saved scene's name (1–24 lower-case letters, digits or dashes, starting with a letter)";

/// Parses a `--scene` argument. It also reads the running instance's socket and the saved
/// scenes, so only these exact forms pass: `off`, `white`, `rainbow`, `static:` and 6 hex
/// digits, `two:` and two such colours joined by a comma.
pub fn parse(arg: &str) -> Result<Scene, String> {
    let hex = |h: &str| {
        let ok = h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit());
        let byte = |i| u8::from_str_radix(&h[i..i + 2], 16).ok();
        ok.then(|| Some([byte(0)?, byte(2)?, byte(4)?])).flatten()
    };
    let unknown = || format!("unknown scene {arg:?}: use one of {FORMS}");
    match arg {
        "off" => Ok(Scene::Off),
        "white" => Ok(Scene::Static([255, 255, 255])),
        "rainbow" => Ok(Scene::Rainbow),
        _ => {
            if let Some(h) = arg.strip_prefix("static:") {
                return hex(h).map(Scene::Static).ok_or_else(unknown);
            }
            let (a, b) = arg
                .strip_prefix("two:")
                .and_then(|p| p.split_once(','))
                .ok_or_else(unknown)?;
            Ok(Scene::TwoColour(
                hex(a).ok_or_else(unknown)?,
                hex(b).ok_or_else(unknown)?,
            ))
        }
    }
}

/// The text form `parse` reads back: its exact inverse (white comes out as `static:ffffff`).
pub fn to_text(scene: &Scene) -> String {
    let hex = |c: [u8; 3]| format!("{:02x}{:02x}{:02x}", c[0], c[1], c[2]);
    match *scene {
        Scene::Off => "off".into(),
        Scene::Static(c) => format!("static:{}", hex(c)),
        Scene::Rainbow => "rainbow".into(),
        Scene::TwoColour(a, b) => format!("two:{},{}", hex(a), hex(b)),
    }
}

/// At most this many saved scenes, so scenes.conf and the page stay small.
pub const MAX_SAVED: usize = 20;
/// At most this many saved scenes in the tray menu; the rest are on the page.
pub const TRAY_SAVED: usize = 10;

/// Whether `name` may name a saved scene: 1–24 characters from `a-z`, `0-9` and `-`,
/// starting with a letter, and not a scene of its own (`off`, `white`, `rainbow`). So a name
/// is a safe settings key, socket word and shell argument, and never reads as a scene.
pub fn valid_name(name: &str) -> Result<(), String> {
    let ok_chars = name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let starts = name.bytes().next().is_some_and(|b| b.is_ascii_lowercase());
    if !(1..=24).contains(&name.len()) || !ok_chars || !starts {
        return Err(format!(
            "{name:?} isn't a scene name: 1–24 lower-case letters, digits or dashes, starting with a letter"
        ));
    }
    if parse(name).is_ok() {
        return Err(format!("{name:?} is a built-in scene"));
    }
    Ok(())
}

/// A `--scene` argument: a scene written out, or the name of a saved one.
#[derive(Clone, Debug, PartialEq)]
pub enum SceneArg {
    Scene(Scene),
    Name(String),
}

/// `parse`, or else a valid saved-scene name; anything else is refused, with both forms named.
pub fn parse_arg(arg: &str) -> Result<SceneArg, String> {
    match parse(arg) {
        Ok(scene) => Ok(SceneArg::Scene(scene)),
        Err(_) => valid_name(arg)
            .map(|()| SceneArg::Name(arg.to_string()))
            .map_err(|_| format!("unknown scene {arg:?}: use one of {FORMS}, or {NAME_RULE}")),
    }
}

/// The saved scenes from scenes.conf's section (name → text), in name order, and one
/// message for the user for each entry that can't be used (a file edited by hand can hold
/// anything), entries past `MAX_SAVED` included.
pub fn saved_from(section: &BTreeMap<String, String>) -> (Vec<(String, Scene)>, Vec<String>) {
    let (mut saved, mut unused) = (Vec::new(), Vec::new());
    for (name, text) in section {
        match valid_name(name).and_then(|()| parse(text).map_err(|e| format!("{name:?}: {e}"))) {
            Ok(_) if saved.len() == MAX_SAVED => {
                unused.push(format!("{name:?} is over the limit of {MAX_SAVED} scenes"))
            }
            Ok(scene) => saved.push((name.clone(), scene)),
            Err(e) => unused.push(e),
        }
    }
    (saved, unused)
}

/// The section of `scenes.conf` that holds the saved scenes.
pub const SAVED_SECTION: &str = "scenes";

/// The saved scenes from `scenes.conf`, without the entries that can't be used. A file that
/// can't be read, or isn't a settings file at all (a line without `=`), counts as its `.bak`;
/// without a good one it is an error.
pub fn try_load_saved() -> io::Result<Vec<(String, Scene)>> {
    let section = crate::config::read_in(crate::config::SCENES, SAVED_SECTION)?;
    Ok(saved_from(&section).0)
}

/// `try_load_saved` for the app's start: an unreadable file is no scenes, and
/// `config::notices` tells about it and about each entry that can't be used (#405).
pub fn load_saved() -> Vec<(String, Scene)> {
    use crate::config::{SCENES, file_path, load_in, note_unsaved};
    const NAMED: usize = 3; // the notice names this many, so it stays short
    let (saved, unused) = saved_from(&load_in(SCENES, SAVED_SECTION));
    if let (false, Ok(path)) = (unused.is_empty(), file_path(SCENES)) {
        let mut lines = unused.iter().take(NAMED).cloned().collect::<Vec<_>>();
        if unused.len() > NAMED {
            lines.push(format!("and {} more", unused.len() - NAMED));
        }
        let (unused, path) = (lines.join("\n"), path.display());
        let text = format!(
            "RGB GUI can't use these saved scenes:\n{unused}\nThey stay in the file. To use them, correct them there and restart RGB GUI: {path}"
        );
        eprintln!("rgbgui: {text}");
        note_unsaved(SCENES, text);
    }
    saved
}

/// Saves `scene` as `name` in `scenes.conf`, or deletes it with `None` (with a `.bak` of the
/// file before), and returns the scenes the file holds now. `page` is what the app showed so
/// far. Every other entry stays as it is there: one that can't be used, or was added or changed
/// by hand since (#405). Refused when the file has another scene under `name` than the page, even
/// if that one is saved again unchanged (#453), or can't be read.
/// Another scene of `page` that's missing in the file comes back: that repairs a file emptied or
/// cut short while the app runs, but also undoes a delete by hand.
pub fn store_saved(
    page: &[(String, Scene)],
    name: &str,
    scene: Option<Scene>,
) -> io::Result<Vec<(String, Scene)>> {
    use crate::config::{SCENES, file_path, load_in, save_in, try_load_in};
    let mut section = match try_load_in(SCENES, SAVED_SECTION) {
        Ok(section) if file_path(SCENES)?.exists() => section,
        Err(e) if e.kind() != io::ErrorKind::InvalidData => {
            return Err(io::Error::other(format!("scenes not saved: {e}")));
        }
        // Damaged, or moved away since: the `.bak` is a save behind, so the scenes the page
        // has count instead of its older ones (#432).
        _ => {
            let mut section = load_in(SCENES, SAVED_SECTION);
            section.extend(saved_to(page));
            section
        }
    };
    let known = page.iter().find(|(n, _)| n == name).map(|(_, s)| *s);
    let now = section.remove(name);
    if now.is_some_and(|text| parse(&text).map_or(true, |s| known != Some(s))) {
        return Err(io::Error::other(format!(
            "Nothing was changed: {SCENES} has another scene {name:?} than this page. Restart RGB GUI to see it, or use another name."
        )));
    }
    for (other, text) in saved_to(page).into_iter().filter(|(n, _)| n != name) {
        section.entry(other).or_insert(text);
    }
    if let Some(scene) = scene {
        section.insert(name.to_string(), to_text(&scene));
    }
    save_in(SCENES, SAVED_SECTION, &section)?;
    Ok(saved_from(&section).0)
}

/// scenes.conf's section for `saved`.
pub fn saved_to(saved: &[(String, Scene)]) -> BTreeMap<String, String> {
    saved.iter().map(|(n, s)| (n.clone(), to_text(s))).collect()
}

/// Saves `scene` as `name` (replacing a scene of that name), keeping the list in name order.
/// Refused for an invalid name, or a new name once `MAX_SAVED` scenes exist.
pub fn save_named(
    saved: &mut Vec<(String, Scene)>,
    name: &str,
    scene: Scene,
) -> Result<(), String> {
    valid_name(name)?;
    match saved.binary_search_by(|(n, _)| n.as_str().cmp(name)) {
        Ok(i) => saved[i].1 = scene,
        Err(_) if saved.len() >= MAX_SAVED => {
            return Err(format!(
                "{MAX_SAVED} scenes are saved already: delete one first"
            ));
        }
        Err(i) => saved.insert(i, (name.to_string(), scene)),
    }
    Ok(())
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
    fn two_colour_texts_and_their_near_misses() {
        assert_eq!(
            parse("two:ff0000,00ff00"),
            Ok(Scene::TwoColour([255, 0, 0], [0, 255, 0]))
        );
        for bad in [
            "two:ff0000",
            "two:ff0000,",
            "two:,00ff00",
            "two:ff0000,00ff00,0000ff",
            "two:ff0000, 00ff00",
            "two: ff0000,00ff00",
            "two:#ff0000,#00ff00",
            "two:ff0000;00ff00",
            "two:ff000,00ff00",
            "TWO:ff0000,00ff00",
            "two:ff0000,00ff00\n",
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn to_text_is_the_inverse_of_parse() {
        for scene in [
            Scene::Off,
            Scene::Rainbow,
            Scene::Static([255, 255, 255]),
            Scene::Static([0, 10, 171]),
            Scene::TwoColour([1, 2, 3], [254, 253, 252]),
        ] {
            assert_eq!(parse(&to_text(&scene)), Ok(scene), "{scene:?}");
        }
        assert_eq!(to_text(&Scene::Static([255, 128, 0])), "static:ff8000");
    }

    #[test]
    fn scene_names_follow_the_strict_rules() {
        for good in ["evening", "a", "red-2", "z9", "abcdefghijklmnopqrstuvwx"] {
            assert_eq!(valid_name(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "Evening",
            "2red",
            "-red",
            "off",
            "white",
            "rainbow",
            "a:b",
            "static:ff0000",
            "a b",
            "a\nb",
            "é",
            "red_2",
            "a=b",
            "[a]",
            "#a",
            "abcdefghijklmnopqrstuvwxy",
        ] {
            assert!(valid_name(bad).is_err(), "{bad:?}");
        }
        assert_eq!(parse_arg("off"), Ok(SceneArg::Scene(Scene::Off)));
        assert_eq!(parse_arg("evening"), Ok(SceneArg::Name("evening".into())));
        assert!(parse_arg("static:zz0000").is_err());
        let e = parse_arg("Evening").unwrap_err();
        assert!(e.contains(FORMS) && e.contains(NAME_RULE), "{e}");
    }

    #[test]
    fn saved_scenes_load_without_bad_entries_and_stay_capped() {
        let mut section = BTreeMap::new();
        section.insert("evening".to_string(), "static:ff8000".to_string());
        section.insert("Bad Name".to_string(), "rainbow".to_string());
        section.insert("broken".to_string(), "static:nothex".to_string());
        section.insert("party".to_string(), "two:ff0000,0000ff".to_string());
        let (saved, dropped) = saved_from(&section);
        assert_eq!(
            saved,
            [
                ("evening".to_string(), Scene::Static([255, 128, 0])),
                (
                    "party".to_string(),
                    Scene::TwoColour([255, 0, 0], [0, 0, 255])
                ),
            ]
        );
        assert_eq!(dropped.len(), 2);
        assert!(dropped[0].starts_with("\"Bad Name\" isn't a scene name"));
        assert!(dropped[1].starts_with("\"broken\": unknown scene \"static:nothex\""));
        assert_eq!(saved_from(&saved_to(&saved)).0, saved);

        let many: BTreeMap<String, String> = (0..25)
            .map(|i| (format!("s{i:02}"), "off".to_string()))
            .collect();
        let (saved, dropped) = saved_from(&many);
        assert_eq!((saved.len(), dropped.len()), (MAX_SAVED, 5));
    }

    // One test for everything that touches this process's scenes.conf: two would race on it
    // (tests run in parallel and a hand-written file bypasses config's save lock).
    #[test]
    fn saved_scenes_round_trip_through_scenes_conf_and_a_broken_file_counts_as_its_backup() {
        // under test, config writes to a private directory of this process
        let saved = vec![
            ("day".to_string(), Scene::Rainbow),
            ("night".to_string(), Scene::TwoColour([1, 2, 3], [4, 5, 6])),
        ];
        let clear = || crate::config::save_in(crate::config::SCENES, SAVED_SECTION, &[].into());
        crate::config::save_in(crate::config::SCENES, SAVED_SECTION, &saved_to(&saved)).unwrap();
        assert_eq!(load_saved(), saved);
        let raw = crate::config::load_in(crate::config::SCENES, SAVED_SECTION);
        assert_eq!(raw["night"], "two:010203,040506");

        // a hand edit with a line that isn't `name=scene`: an error, and settings.conf is
        // untouched
        let settings = crate::config::Settings::from([("x".to_string(), "1".to_string())]);
        crate::config::save_in(crate::config::SETTINGS, "dev:1", &settings).unwrap();
        std::fs::write(
            crate::config::file_path(crate::config::SCENES).unwrap(),
            "[scenes]\njust words\n",
        )
        .unwrap();
        assert!(try_load_saved().is_err(), "no backup yet");
        assert!(load_saved().is_empty());
        let bak = crate::config::file_path("scenes.conf.bak").unwrap();
        std::fs::write(&bak, "[scenes]\nday=rainbow\n").unwrap();
        assert_eq!(load_saved(), saved[..1]);
        assert_eq!(
            crate::config::load_in(crate::config::SETTINGS, "dev:1"),
            settings
        );
        clear().unwrap();
        assert!(load_saved().is_empty());
        assert!(!crate::config::notices().contains("can't use these saved scenes"));

        // Entries that can't be used stay through every save, and the start tells about them
        // (#405). None of them stops a save, whatever the characters in its name.
        let path = crate::config::file_path(crate::config::SCENES).unwrap();
        let stray = "=off\n[x=1\nMovie-Night=static:ff0000\na#b=off\nlater=pulse:ff0000\n";
        std::fs::write(&path, format!("[scenes]\n{stray}day=rainbow\n")).unwrap();
        let mut list = load_saved();
        assert_eq!(list, saved[..1]);
        let told = crate::config::notices();
        for name in ["\"\"", "\"Movie-Night\"", "\"[x\"", "\nand 2 more\n"] {
            assert!(told.contains(name), "{name}: {told}");
        }
        crate::config::dismiss_notices();
        let save = |list: &mut Vec<_>, name: &str| {
            store_saved(list, name, Some(Scene::Off)).map(|now| *list = now)
        };
        for name in ["new", "newer"] {
            save(&mut list, name).unwrap();
        }
        // a scene added by hand while the app runs stays too, and is used from then on
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{text}by-hand=off\n")).unwrap();
        list = store_saved(&list, "new", None).unwrap();
        let names: Vec<&str> = list.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, ["by-hand", "day", "newer"]);
        let e = save(&mut list.clone(), "later").unwrap_err().to_string();
        assert!(e.contains("\"later\""), "{e}");
        for file in [&path, &bak] {
            let text = std::fs::read_to_string(file).unwrap();
            for line in stray.lines() {
                assert!(text.lines().any(|l| l == line), "{line} in {text}");
            }
        }
        let told = crate::config::notices();
        assert!(!told.contains("Movie-Night"), "told once: {told}");

        // 27 scenes, 7 over the limit: a delete makes room for one of them and loses none
        let many: String = (0..27).map(|i| format!("s{i:02}=off\n")).collect();
        std::fs::write(&path, format!("[scenes]\n{many}")).unwrap();
        let mut list = load_saved();
        let told = crate::config::notices();
        assert!(
            told.contains("\"s20\" is over the limit of 20 scenes"),
            "{told}"
        );
        assert!(
            told.contains("\"s22\"") && !told.contains("\"s23\""),
            "{told}"
        );
        assert!(told.contains("\nand 4 more\n"), "{told}");
        for left in (0..27).rev() {
            list = store_saved(&list, &list[0].0, None).unwrap();
            assert_eq!(list.len(), left.min(MAX_SAVED));
            assert_eq!(load_saved(), list);
        }
        crate::config::dismiss_notices();

        // a scene changed or added by hand while the app runs is never replaced or deleted
        let write = |text: &str| std::fs::write(&path, format!("[scenes]\n{text}")).unwrap();
        write("day=rainbow\n");
        let mut list = load_saved();
        write("day=static:00ff00\nevening=static:112233\n");
        for name in ["day", "evening"] {
            let e = save(&mut list.clone(), name).unwrap_err().to_string();
            assert!(e.contains(name), "{e}");
        }
        assert!(store_saved(&list, "day", None).is_err(), "a delete");
        let same = store_saved(&list, "day", Some(Scene::Rainbow));
        assert!(same.is_err(), "saved again as the page has it");
        for name in ["new", "newer"] {
            save(&mut list, name).unwrap();
        }
        let now = saved_to(&load_saved());
        assert_eq!(now["day"], "static:00ff00");
        assert_eq!(now["evening"], "static:112233");
        assert_eq!(saved_to(&list), now, "the page shows them from then on");
        save(&mut list, "day").unwrap();
        // damaged meanwhile: the .bak lacks the last scene, the app's list has it
        write("broken line\n");
        save(&mut list, "last").unwrap();
        let names: Vec<&str> = list.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, ["day", "evening", "last", "new", "newer"]);

        // the .bak also has an older version of a changed scene: the app's counts (#432), when
        // the file is damaged and when it was then moved away, and hand-written lines stay
        for moved in [false, true] {
            write("evening=static:ff0000\nMovie-Night=off\n");
            let mut list = load_saved();
            for scene in [Scene::Rainbow, Scene::Static([0, 0, 255])] {
                list = store_saved(&list, "evening", Some(scene)).unwrap();
            }
            write("evening=static:0000ff\nbroken line\n");
            if moved {
                assert_eq!(load_saved()[0].1, Scene::Rainbow, "the .bak's");
                std::fs::remove_file(&path).unwrap();
            }
            save(&mut list, "new").unwrap();
            assert_eq!(list[0].1, Scene::Static([0, 0, 255]), "moved {moved}");
            assert_eq!(load_saved(), list);
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(text.contains("Movie-Night=off"), "{text}");
            // and that scene can be changed and deleted without a restart
            write("broken line\n");
            save(&mut list, "evening").unwrap();
            write("broken line\n");
            assert_eq!(store_saved(&list, "evening", None).unwrap(), list[1..]);
        }

        // emptied while the app runs: the page's scenes come back
        write("day=rainbow\nevening=off\n");
        let mut list = load_saved();
        std::fs::write(&path, "").unwrap();
        save(&mut list, "new").unwrap();
        let names: Vec<&str> = list.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, ["day", "evening", "new"]);

        // a file that can't be read is told and stays, whatever the .bak has
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("nowhere", &path).unwrap();
        let e = save(&mut list.clone(), "day").unwrap_err().to_string();
        assert!(
            e.starts_with("scenes not saved: ") && e.contains("nowhere"),
            "{e}"
        );
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, bytes).unwrap();
        clear().unwrap();
        crate::config::dismiss_notices();
    }

    #[test]
    fn save_named_replaces_inserts_in_order_and_refuses_past_the_cap() {
        let mut saved = Vec::new();
        save_named(&mut saved, "night", Scene::Off).unwrap();
        save_named(&mut saved, "day", Scene::Rainbow).unwrap();
        save_named(&mut saved, "night", Scene::Static([1, 1, 1])).unwrap();
        let names: Vec<&str> = saved.iter().map(|s| s.0.as_str()).collect();
        assert_eq!(names, ["day", "night"]);
        assert_eq!(saved[1].1, Scene::Static([1, 1, 1]));
        assert!(save_named(&mut saved, "Off", Scene::Off).is_err());
        for i in saved.len()..MAX_SAVED {
            save_named(&mut saved, &format!("s{i:02}"), Scene::Off).unwrap();
        }
        assert!(save_named(&mut saved, "one-more", Scene::Off).is_err());
        assert!(save_named(&mut saved, "day", Scene::Off).is_ok()); // replacing is fine at the cap
    }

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
        /// Every set, the refused ones too.
        tried: Vec<String>,
        refuse: Vec<&'static str>,
        kind: io::ErrorKind,
        plan: ScenePlan,
    }

    impl Fake {
        fn new(id: &'static str, plan: ScenePlan) -> Self {
            Self {
                id,
                sets: Vec::new(),
                tried: Vec::new(),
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
            self.tried.push(control.into());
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

    /// #287: restores went through this loop of `set`s before `apply_scene`. For a driver with
    /// the default `apply_scene` (the G733) nothing may differ: what is sent, where it stops,
    /// and each error's change, kind and text.
    #[test]
    fn replay_through_the_default_apply_scene_is_one_set_at_a_time() {
        let all = changes(&["a", "b", "c", "d"]);
        let keep_going = crate::restore::keep_going;
        let text = |failed: Vec<(usize, io::Error)>| -> Vec<_> {
            let each = failed.into_iter();
            each.map(|(i, e)| (i, e.kind(), e.to_string())).collect()
        };
        for kind in [io::ErrorKind::InvalidInput, io::ErrorKind::TimedOut] {
            // every set of refused changes: none, first, middle, last, neighbours, all
            for refused in 0..1 << all.len() {
                let fake = || {
                    let mut d = Fake::new("d", ScenePlan::unsupported(""));
                    let ids = ["a", "b", "c", "d"].into_iter().enumerate();
                    d.refuse = ids
                        .filter(|(i, _)| refused >> i & 1 == 1)
                        .map(|(_, id)| id)
                        .collect();
                    d.kind = kind;
                    d
                };
                let (mut old, mut applied, mut failed) = (fake(), Vec::new(), Vec::new());
                for (i, (control, value)) in all.iter().enumerate() {
                    match old.set(control, value) {
                        Ok(()) => applied.push(i),
                        Err(e) => {
                            let go_on = keep_going(&e);
                            failed.push((i, e));
                            if !go_on {
                                break;
                            }
                        }
                    }
                }
                let mut new = fake();
                let r = replay(&mut new, &all, keep_going);
                let case = format!("{kind:?}, refused {refused:04b}");
                assert_eq!(new.tried, old.tried, "{case}");
                assert_eq!(r.applied, applied, "{case}");
                assert_eq!(text(r.failed), text(failed), "{case}");
            }
        }
    }

    #[test]
    fn the_default_apply_scene_stops_at_the_first_failure_and_names_it() {
        let mut d = Fake::new("d", ScenePlan::unsupported(""));
        d.refuse = vec!["b"];
        let (i, e) = d.apply_scene(&changes(&["a", "b", "c"])).unwrap_err();
        assert_eq!((i, e.to_string()), (1, "b refused".into()));
        assert_eq!(d.sets, ["a"]);
        assert!(d.apply_scene(&changes(&["a", "c"])).is_ok());
    }

    #[test]
    fn slow_devices_go_last_and_run_names_the_failed_change() {
        let ms = Duration::from_millis;
        assert_eq!(order(&[ms(2500), ms(0), ms(0)]), [1, 2, 0]);
        // the cheap slow device (RAM, about 0.2 s) before the costly ones
        assert_eq!(order(&[ms(5000), ms(1000), ms(200), ms(0)]), [3, 2, 1, 0]);

        let mut d = Fake::new("d", ScenePlan::unsupported(""));
        d.refuse = vec!["f1"];
        d.kind = io::ErrorKind::PermissionDenied;
        let (i, e) = run(&mut d, &ScenePlan::close(changes(&["f1", "f2"]), "near")).unwrap_err();
        assert_eq!((i, e.kind()), (0, io::ErrorKind::PermissionDenied));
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
        let (i, e) = run(&mut d, &plan).unwrap_err();
        assert_eq!((i, e.kind()), (1, io::ErrorKind::InvalidInput));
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
    fn run_hands_a_driver_the_whole_plan_but_never_a_press() {
        /// Writes a whole look at once: records each batch it was given.
        struct Batch(Vec<Vec<String>>);
        impl Device for Batch {
            fn id(&self) -> String {
                "batch".into()
            }
            fn name(&self) -> String {
                "batch".into()
            }
            fn kind(&self) -> DeviceKind {
                DeviceKind::Other
            }
            fn controls(&mut self) -> io::Result<Vec<Control>> {
                Ok(Vec::new())
            }
            fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
                panic!("a batching driver isn't sent the changes one by one")
            }
            fn apply_scene(&mut self, c: &[(String, Value)]) -> Result<(), (usize, io::Error)> {
                self.0.push(c.iter().map(|(id, _)| id.clone()).collect());
                // an override's index past the plan is clamped by `run`
                if c.len() == 2 {
                    return Err((99, io::Error::other("gone")));
                }
                Ok(())
            }
        }
        let mut d = Batch(Vec::new());
        run(&mut d, &ScenePlan::exact(changes(&["a", "b", "c"]))).unwrap();
        assert_eq!(d.0, [["a", "b", "c"]]);
        let press = ScenePlan::exact(vec![("save".into(), Value::Trigger)]);
        assert!(run(&mut d, &press).is_err());
        assert_eq!(d.0.len(), 1);
        let (i, _) = run(&mut d, &ScenePlan::exact(changes(&["a", "b"]))).unwrap_err();
        assert_eq!(i, 1);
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
