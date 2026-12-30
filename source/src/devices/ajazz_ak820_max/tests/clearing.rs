//! Emptying the screen, with the factory reset or alone (#552), against the simulated keyboard.

use super::super::animation::{CLEAR, CLEARS, FRAME_PAGES, ID, RESET_ASKS, STOP, zeros};
use super::*;

const SLICE: Duration = Duration::from_millis(500);

/// The replies to a reset's backup, with nothing in the keymaps and macros.
fn reset_reads() -> Vec<&'static str> {
    let mut r = fresh_load("", "");
    r.extend(PASS);
    for _ in 5..=7 {
        r.push("80010d");
        r.extend(["", ""].repeat(usize::from(KEYMAP_PAGES)));
    }
    r
}

/// A loaded keyboard for one reset, and what each later opening of it answers.
fn resettable(then: Vec<Option<Vec<&'static str>>>) -> Ak820Max<Fake, FakeClock> {
    let mut dev = sim_reopening([vec![Some(reset_reads())], then].concat());
    dev.link().unwrap();
    for layer in Layer::ALL {
        dev.stored.layers[layer.index()] = Some([[0; 4]; 128]);
    }
    dev.stored.macros = vec![Some(vec![0; MACRO_BYTES]); usize::from(MACRO_SLOTS)];
    dev
}

/// A row from memory, once a state was read: the simulated board answers no further reads.
fn row(dev: &mut Ak820Max<Fake, FakeClock>, id: &str) -> Control {
    dev.cached = true;
    let controls = dev.controls().unwrap();
    let found = controls.into_iter().find(|c| c.id == id);
    found.unwrap_or_else(|| panic!("no {id}"))
}

fn note(dev: &mut Ak820Max<Fake, FakeClock>) -> String {
    match row(dev, "clear_state").kind {
        Kind::Readout(text) => text,
        k => panic!("{k:?}"),
    }
}

/// Every frame since the link opened, from the first announce on.
fn uploads(dev: &Ak820Max<Fake, FakeClock>) -> Vec<Report> {
    let frames = &dev.link.as_ref().unwrap().0.transport.frames;
    let opening = |f: &&Report| f[0] != op::SCREEN_START;
    frames.iter().skip_while(opening).copied().collect()
}

/// Slices as the worker runs them, with its read after each, until `end`.
fn slices(dev: &mut Ak820Max<Fake, FakeClock>, end: impl Fn(&Ak820Max<Fake, FakeClock>) -> bool) {
    for _ in 0..1000 {
        if end(dev) {
            return;
        }
        let before = dev.clock.now();
        assert!(dev.background(SLICE, &|| false).unwrap());
        assert!(dev.clock.now() - before < Duration::from_secs(4));
        let _ = dev.controls();
    }
    panic!("never ends");
}

fn done(dev: &Ak820Max<Fake, FakeClock>) -> bool {
    dev.busy().is_none()
}

/// The frames as published on #552: right place, full box and length, and nothing but zeros.
#[test]
fn every_place_gets_its_whole_upload_of_zeros() {
    let starts = [
        "a50001000080 00d900008080",
        "a50101000080 00d800008080",
        "a50201000080 00d700008080",
        "a50301000080 00d600008080",
        "a50401000080 00d500008080",
        "a50002320080 00a600008080",
    ];
    for (place, start) in (0..).zip(starts) {
        let up = zeros(place);
        assert_eq!(up.start, hex(&start.replace(' ', "")), "{place}");
        let still = place < SCREEN_SLOTS;
        assert_eq!(up.pages.len(), FRAME_PAGES * if still { 1 } else { 2 });
        assert_eq!(
            (screen_upload_ok(&up.start, &up.pages), up.whole()),
            (still, !still)
        );
        assert!(up.pages.iter().all(|p| p[8..].iter().all(|b| *b == 0)));
    }
    let second = zeros(1).pages;
    assert_eq!(second[0], hex("25010100000038a0"));
    assert_eq!(second[585], hex("2501010049020885"));
    let animation = zeros(5).pages;
    assert_eq!(animation[0], hex("250002320000386e"));
    assert_eq!(animation[1171], hex("2501023249020852"));
}

/// The whole way: the backup, `02`, its quiet, one read of the state, then the six uploads with
/// the cooldown between them and nothing else, although the PC slept before.
#[test]
fn a_reset_then_clears_place_by_place() {
    ASLEEP.set(Duration::from_secs(3600));
    let mut board = PASS.to_vec();
    board.extend(["a501"; 6]);
    let mut dev = resettable(vec![Some(board)]);
    dev.set(CLEAR, &Value::Index(2)).unwrap();
    dev.set("factory_reset@3", &Value::Trigger).unwrap();
    let reset = dev.pacing.last_transfer;
    assert!(latest_reset_backup(&dev.reset_root).is_some());
    let e = dev.controls().unwrap_err(); // a refresh meanwhile
    assert!(
        e.to_string().contains("its screen is cleared after that"),
        "{e}"
    );
    assert!(dev.unsaved().unwrap().contains("still being cleared"));
    slices(&mut dev, |d| d.link.is_some());
    assert_eq!(
        note(&mut dev),
        "Clearing Picture 1 of 5. Keep the cable plugged in."
    );
    slices(&mut dev, |d| {
        d.clearing
            .as_ref()
            .is_none_or(|p| p.now() == "the animation")
    });
    assert_eq!(
        note(&mut dev),
        "Clearing the animation. Keep the cable plugged in."
    );
    slices(&mut dev, done);
    ASLEEP.set(Duration::ZERO);
    assert_eq!(note(&mut dev), "Cleared Pictures 1 to 5 and the animation.");
    assert_eq!(dev.unsaved(), None);
    let want: Vec<Report> = (0..6)
        .map(zeros)
        .flat_map(|up| [vec![up.start], up.pages].concat())
        .collect();
    assert!(
        uploads(&dev) == want,
        "other frames, or others between them"
    );
    let log = &dev.link.as_ref().unwrap().0.transport.log;
    assert!(log[0].0 >= reset + RESET_QUIET);
    let starts = log
        .iter()
        .enumerate()
        .filter(|(_, e)| e.2 == op::SCREEN_START);
    for (i, start) in starts.skip(1) {
        assert!(start.0 >= log[i - 1].0 + UPLOAD_INTERVAL);
    }
    let _ = std::fs::remove_dir_all(&dev.reset_root);
}

/// No reset, no clearing: the backup refused, or the `02` failed.
#[test]
fn a_reset_that_fails_clears_nothing() {
    let mut dev = sim_loaded(&[]); // no replies for the backup
    assert!(dev.set("factory_reset@2", &Value::Trigger).is_err());
    assert!(done(&dev));
    let mut dev = resettable(vec![]);
    FAIL_SET.set(Some(op::FACTORY_RESET));
    let e = dev.set("factory_reset@2", &Value::Trigger).unwrap_err();
    FAIL_SET.set(None);
    assert!(e.to_string().contains("may have reset anyway") && done(&dev));
    let _ = std::fs::remove_dir_all(&dev.reset_root);
}

/// The id says what the question named: a choice changed since then doesn't count.
#[test]
fn a_press_clears_what_its_question_named() {
    let mut dev = resettable(vec![]);
    assert_eq!(
        row(&mut dev, CLEAR).kind,
        choice(CLEARS, Some(0)),
        "at every start"
    );
    let plain = row(&mut dev, "factory_reset").confirm.unwrap();
    for (n, ask) in (1..).zip(RESET_ASKS) {
        dev.set(CLEAR, &Value::Index(n)).unwrap();
        let reset = row(&mut dev, &format!("factory_reset@{}", n + 1));
        assert_eq!(reset.confirm.as_deref(), Some(ask));
        assert!(ask.len() <= plain.len(), "{} characters", ask.len());
        assert!(ask.contains("five pictures") && ask.contains("can't be undone"));
        assert_eq!(ask.contains("its animation"), n == 2);
        let only = row(&mut dev, &format!("clear_screen@{}", n + 1));
        assert!(only.enabled && only.confirm.unwrap().contains("can't be undone"));
    }
    assert!(dev.set(CLEAR, &Value::Index(3)).is_err());
    dev.set("factory_reset", &Value::Trigger).unwrap();
    assert!(done(&dev), "its question named no pictures");
    let _ = std::fs::remove_dir_all(&dev.reset_root);
    // "Nothing" chosen: there is nothing to clear alone either
    let mut dev = sim(&PASS);
    assert!(!row(&mut dev, "clear_screen").enabled);
    assert!(dev.set("clear_screen", &Value::Trigger).is_err() && done(&dev));
}

/// Alone, while the last backup still waits for its restore: no `02`, no backup.
#[test]
fn the_screen_is_cleared_without_a_reset() {
    let mut dev = sim(&["a501"; 5]);
    let dir = dev.reset_root.join(format!("{RESET_DIR}100"));
    backup_of(&captured_state()).save(&dir).unwrap();
    dev.set("clear_screen@2", &Value::Trigger).unwrap();
    slices(&mut dev, done);
    assert_eq!(note(&mut dev), "Cleared Pictures 1 to 5.");
    let picture = row(&mut dev, "screen_picture");
    assert!(matches!(
        picture.kind,
        Kind::Picture {
            clearing: Clearing::Done,
            ..
        }
    ));
    assert!(!sim_sets(&dev).contains(&op::FACTORY_RESET));
    assert_eq!(latest_reset_backup(&dev.reset_root), Some(dir));
    assert_eq!(uploads(&dev).len(), 5 * (1 + FRAME_PAGES));
    let _ = std::fs::remove_dir_all(&dev.reset_root);
}

/// While it runs, pauses included, the page offers only the stop, and nothing else is sent.
#[test]
fn a_clearing_takes_only_its_stop() {
    let mut dev = sim(&["a501"; 5]);
    dev.set("clear_screen@2", &Value::Trigger).unwrap();
    for pause in [false, true] {
        slices(&mut dev, |d| {
            d.animation.is_none() == pause && !uploads(d).is_empty()
        });
        let before = uploads(&dev).len();
        for c in dev.controls().unwrap() {
            assert_eq!(c.enabled, c.id == STOP, "{}", c.id);
            if let Kind::Picture { clearing, .. } = c.kind {
                assert_eq!(clearing, Clearing::Running);
            }
            if let Kind::Animation { progress, .. } = c.kind {
                assert_eq!(progress, None, "not an upload of the user's");
            }
        }
        for (id, value) in [("debounce", Value::Number(3.0)), (ID, Value::Trigger)] {
            let e = dev.set(id, &value).unwrap_err();
            assert!(
                is_refusal(&e) && e.to_string().contains("being cleared"),
                "{e}"
            );
        }
        assert!(dev.scene(&Scene::Off).changes.is_empty());
        // a waiting command stops the pages and the pause at once
        let now = dev.clock.now();
        assert!(dev.background(SLICE, &|| true).unwrap());
        assert_eq!((uploads(&dev).len(), dev.clock.now()), (before, now));
        slices(&mut dev, |d| uploads(d).len() > before + 20);
    }
}

/// Each way it can end early says how far it came, and nothing goes out afterwards.
#[test]
fn a_clearing_that_ends_early_says_what_is_left() {
    let sending = |d: &Ak820Max<Fake, FakeClock>, n: usize| {
        let whole = n * (1 + FRAME_PAGES);
        uploads(d).len() > whole
    };
    // stopped inside Picture 3
    let mut dev = sim(&["a501"; 6]);
    dev.set("clear_screen@3", &Value::Trigger).unwrap();
    slices(&mut dev, |d| d.link.is_some() && sending(d, 2));
    let before = uploads(&dev).len();
    for _ in 0..2 {
        dev.set(STOP, &Value::Trigger).unwrap(); // the second one finds nothing to stop
        let left =
            "Stopped. Cleared: 2 of 5 pictures, not the animation. Picture 3 may be incomplete.";
        assert_eq!(note(&mut dev), left);
    }
    assert_eq!(uploads(&dev).len(), before);
    assert!(done(&dev) && dev.unsaved().is_none());
    let picture = row(&mut dev, "screen_picture");
    assert!(matches!(
        picture.kind,
        Kind::Picture {
            clearing: Clearing::No,
            ..
        }
    ));
    // in the pause after Picture 1: nothing is half sent
    let mut dev = sim(&["a501"]);
    dev.set("clear_screen@2", &Value::Trigger).unwrap();
    slices(&mut dev, |d| {
        d.clearing.as_ref().unwrap().now().starts_with("Picture 2")
    });
    dev.set(STOP, &Value::Trigger).unwrap();
    assert_eq!(note(&mut dev), "Stopped. Cleared: 1 of 5 pictures.");
    // the PC slept in that pause
    let mut dev = sim(&["a501"]);
    dev.set("clear_screen@2", &Value::Trigger).unwrap();
    slices(&mut dev, |d| {
        d.clearing.as_ref().unwrap().now().starts_with("Picture 2")
    });
    ASLEEP.set(Duration::from_secs(60));
    slices(&mut dev, done);
    ASLEEP.set(Duration::ZERO);
    assert!(dev.link.is_none(), "closed, so no more frames");
    let why = "Stopped: the computer was suspended. Cleared: 1 of 5 pictures.";
    assert_eq!(dev.clear_note, why);
    // the cable comes out inside Picture 1
    let mut dev = sim_reopening(vec![Some(vec!["a501"]), Some(PASS.to_vec())]);
    dev.set("clear_screen@2", &Value::Trigger).unwrap();
    slices(&mut dev, |d| sending(d, 0));
    FAIL_SET.set(Some(op::SCREEN_DATA));
    dev.background(SLICE, &|| false).unwrap();
    FAIL_SET.set(None);
    let e = dev.set("debounce", &Value::Number(3.0)).unwrap_err();
    assert!(e.to_string().starts_with("Stopped: "), "it waited: {e}");
    let left = note(&mut dev);
    assert!(
        left.ends_with("Cleared: 0 of 5 pictures. Picture 1 may be incomplete."),
        "{left}"
    );
    // back on a new link: it doesn't go on by itself
    dev.controls().unwrap();
    assert!(done(&dev) && uploads(&dev).is_empty());
    assert_eq!(dev.clear_note, left);
}

/// The keyboard doesn't open after the reset: the clearing ends, a reset is what's left.
#[test]
fn a_keyboard_that_stays_away_after_the_reset_ends_the_clearing() {
    let mut dev = resettable(vec![None, Some(PASS.to_vec())]);
    dev.set("factory_reset@2", &Value::Trigger).unwrap();
    slices(&mut dev, done);
    assert!(dev.link.is_none());
    let left = "Stopped: open failed once. Cleared: 0 of 5 pictures.";
    assert_eq!(note(&mut dev), left, "once it answers again");
    assert!(uploads(&dev).is_empty());
    let _ = std::fs::remove_dir_all(&dev.reset_root);
}

/// The next upload of either kind forgets how the last one ended, so the page never shows both.
#[test]
fn an_upload_and_a_clearing_forget_each_other() {
    let mut dev = sim(&[]);
    dev.animation_note = "Sent 2 frames.".into();
    dev.set("clear_screen@2", &Value::Trigger).unwrap();
    assert!(dev.animation_note.is_empty());
    dev.set(STOP, &Value::Trigger).unwrap();
    assert_eq!(dev.clear_note, "Stopped. Cleared: 0 of 5 pictures.");
    let red = vec![[255, 0, 0]; SCREEN_SIDE * SCREEN_SIDE];
    dev.set(ID, &Value::Animation(vec![red.clone(), red], 250))
        .unwrap();
    assert!(dev.clear_note.is_empty());
}
