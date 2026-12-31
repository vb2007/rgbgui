//! The screen animation (#319), against the simulated keyboard.

use super::super::animation::{
    self, BUSY, FRAME_PAGES, ID, INCOMPLETE, MAX_FRAMES, STILL_INCOMPLETE, encode,
};
use super::*;
use crate::model::Fit;

const SLICE: Duration = Duration::from_millis(500);
const RED: Rgb = [255, 0, 0];
const BLUE: Rgb = [0, 0, 255];

fn plain(colours: &[Rgb]) -> Vec<Vec<Rgb>> {
    let frame = |c: &Rgb| vec![*c; SCREEN_SIDE * SCREEN_SIDE];
    colours.iter().map(frame).collect()
}

/// What the user's first test sends: red and blue, 250 apart.
fn two_colours() -> animation::Animation {
    encode(&plain(&[RED, BLUE]), 250).unwrap()
}

/// The transfers since the link opened: (time, kind, opcode).
fn log(dev: &Ak820Max<Fake, FakeClock>) -> Vec<(Duration, char, u8)> {
    let log = &dev.link.as_ref().unwrap().0.transport.log;
    let opening = |e: &&(Duration, char, u8)| e.2 != op::SCREEN_START;
    log.iter().skip_while(opening).copied().collect()
}

fn shown(dev: &mut Ak820Max<Fake, FakeClock>) -> (Option<(usize, usize, usize)>, String) {
    let controls = dev.controls().unwrap();
    match &controls.iter().find(|c| c.id == ID).unwrap().kind {
        Kind::Animation { progress, note, .. } => (*progress, note.clone()),
        k => panic!("{k:?}"),
    }
}

fn started(replies: &[&str]) -> Ak820Max<Fake, FakeClock> {
    let mut dev = sim(replies);
    let value = Value::Animation(plain(&[RED, BLUE]), 250);
    dev.set(ID, &value).unwrap();
    dev
}

#[test]
fn an_animation_is_one_announce_then_each_frames_pages() {
    let up = two_colours();
    assert_eq!(
        up.start[..18],
        hex("a50002fa008000de00008080000000000000")[..18]
    );
    assert!(up.start[18..].iter().all(|b| *b == 0));
    assert_eq!(up.pages.len(), 2 * 586);
    // the page number starts again with each frame
    assert_eq!(up.pages[0][..10], hex("250002fa000038a6f800")[..10]);
    assert_eq!(up.pages[585][..10], hex("250002fa4902088bf800")[..10]);
    assert_eq!(up.pages[586][..10], hex("250102fa000038a5001f")[..10]);
    assert!(up.pages[1171][16..].iter().all(|b| *b == 0));
    assert!(up.whole());
    assert!(up.pages.iter().all(|p| p[0] == op::SCREEN_DATA));
}

#[test]
fn only_a_whole_animation_within_the_limits_counts() {
    assert!(
        encode(&plain(&[RED]), 250).is_none(),
        "one frame is a still"
    );
    assert!(encode(&plain(&[RED, BLUE]), 0).is_none());
    assert!(encode(&plain(&[RED; MAX_FRAMES + 1]), 50).is_none());
    assert!(encode(&plain(&[RED; MAX_FRAMES]), 50).unwrap().whole());
    let mut short = plain(&[RED, BLUE]);
    short[1].pop();
    assert!(encode(&short, 50).is_none());

    let broken = |change: fn(&mut animation::Animation)| {
        let mut up = two_colours();
        change(&mut up);
        assert!(!up.whole());
    };
    broken(|up| up.pages.truncate(1171));
    broken(|up| up.pages.swap(3, 4));
    broken(|up| up.pages.swap(3, 3 + FRAME_PAGES)); // the other frame's page 3
    broken(|up| up.pages[585][16] = 1); // past the last page's 8 bytes
    broken(|up| up.pages[7] = packet(0xAC, &[]));
    broken(|up| up.start = packet(0xAC, &[]));
    broken(|up| up.start = screen_announce(0, 2, 249));
    broken(|up| up.start = screen_announce(1, 2, 250));
    broken(|up| up.start = screen_announce(0, 1, 250));
    broken(|up| up.start[10] = 129);
}

/// Slices as the worker runs them, with its read after each: the board sees one announce and
/// the pages, never less than the gap apart, and nothing in between.
#[test]
fn slices_send_every_page_with_the_gap_and_nothing_between() {
    let mut dev = started(&["a501"]);
    assert_eq!(shown(&mut dev), (Some((0, 1172, 2)), String::new()));
    let mut slices = 0;
    while dev.animation.is_some() {
        assert!(dev.background(SLICE, &|| false).unwrap());
        slices += 1;
        let (progress, _) = shown(&mut dev);
        assert!(progress.is_none_or(|(sent, all, _)| sent > 0 && sent < all));
    }
    assert!(slices > 40, "{slices} slices of 0.5 s");
    let log = log(&dev);
    assert_eq!((log[0].1, log[0].2, log[1].1), ('S', op::SCREEN_START, 'G'));
    let pages = &log[2..];
    assert_eq!(pages.len(), 1172);
    assert!(pages.iter().all(|e| (e.1, e.2) == ('S', op::SCREEN_DATA)));
    assert!(pages.windows(2).all(|w| w[1].0 - w[0].0 >= SCREEN_GAP));
    // the bytes that went out are the checked ones, in order
    let up = two_colours();
    let frames = &dev.link.as_ref().unwrap().0.transport.frames;
    assert!(frames.ends_with(&[&[up.start][..], &up.pages].concat()));
    // the silence and the cooldown hold from the last page
    let pacing = dev.link.as_ref().unwrap().0.pacing();
    assert_eq!(pacing.quiet_until, pages.last().unwrap().0 + POST_SET);
    let again = dev.set(ID, &Value::Animation(plain(&[RED, BLUE]), 250));
    let e = again.unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
    assert!(is_refusal(&e));
    assert_eq!(dev.animation_note, "Sent 2 frames in the last upload.");
}

#[test]
fn a_waiting_command_stops_the_pages_at_once() {
    let mut dev = started(&["a501"]);
    assert!(dev.background(SLICE, &|| true).unwrap());
    assert!(log(&dev).is_empty(), "not even the announce");
    dev.background(SLICE, &|| false).unwrap();
    let before = log(&dev).len();
    let asked = std::cell::Cell::new(0);
    let stop = || {
        asked.set(asked.get() + 1);
        asked.get() > 3
    };
    dev.background(SLICE, &stop).unwrap();
    assert_eq!(log(&dev).len(), before + 3);
}

#[test]
fn nothing_else_reaches_the_keyboard_during_an_upload() {
    let mut dev = started(&["a501"]);
    dev.background(SLICE, &|| false).unwrap();
    let before = log(&dev).len();
    for (control, value) in [
        ("screen_clock", Value::Trigger),
        ("backlight", Value::Bool(false)),
        ("effect", Value::Index(0)),
        ("factory_reset", Value::Trigger),
        ("screen_picture", Value::Picture(0, plain(&[RED]).remove(0))),
        (ID, Value::Animation(plain(&[RED, BLUE]), 250)),
    ] {
        let e = dev.set(control, &value).unwrap_err();
        assert_eq!(
            (e.kind(), &*e.to_string()),
            (io::ErrorKind::WouldBlock, BUSY)
        );
        assert!(is_refusal(&e), "{control}");
    }
    assert!(matches!(dev.scene(&Scene::Off).fit, Fit::Unsupported(why) if why == BUSY));
    let controls = dev.controls().unwrap();
    let usable: Vec<_> = controls
        .iter()
        .filter(|c| c.enabled)
        .map(|c| &*c.id)
        .collect();
    assert_eq!(usable, [ID], "only the cancel");
    assert_eq!(log(&dev).len(), before);
}

#[test]
fn a_cancel_says_what_is_left_on_the_keyboard() {
    let mut dev = started(&["a501"]);
    dev.background(SLICE, &|| false).unwrap();
    let before = log(&dev).len();
    dev.set(ID, &Value::Trigger).unwrap();
    let note = format!("Upload stopped. {INCOMPLETE}");
    assert_eq!(shown(&mut dev), (None, note));
    assert_eq!(log(&dev).len(), before, "the cancel itself sends nothing");
    assert!(!dev.upload_ready(), "a stopped upload cools down too");
    // before the announce there is nothing incomplete
    let mut dev = started(&[]);
    dev.set(ID, &Value::Trigger).unwrap();
    assert_eq!(
        shown(&mut dev).1,
        "Upload stopped. No picture data was sent."
    );
    // and a cancel that comes too late does nothing
    dev.set(ID, &Value::Trigger).unwrap();
}

/// An incomplete animation stays named until one has gone through, also after an upload that ended
/// before it sent anything (#1130).
#[test]
fn an_incomplete_animation_stays_named() {
    let value = Value::Animation(plain(&[RED, BLUE]), 250);
    let mut dev = started(&["a501"]);
    dev.background(SLICE, &|| false).unwrap();
    dev.set(ID, &Value::Trigger).unwrap();
    // refused, then ended before the announce, twice
    let e = dev.set(ID, &value).unwrap_err();
    assert_eq!(e.to_string(), TOO_SOON);
    for left in [INCOMPLETE, STILL_INCOMPLETE] {
        assert_eq!(dev.animation_note.matches(left).count(), 1);
        dev.clock.sleep(UPLOAD_INTERVAL);
        dev.set(ID, &value).unwrap();
        dev.set(ID, &Value::Trigger).unwrap();
        let note = format!("Upload stopped. No picture data was sent. {STILL_INCOMPLETE}");
        assert_eq!(shown(&mut dev), (None, note));
    }
    let link = &mut dev.link.as_mut().unwrap().0;
    link.transport.replies = [hex("a501")].into();
    dev.set(ID, &value).unwrap();
    while dev.animation.is_some() {
        dev.background(SLICE, &|| false).unwrap();
    }
    dev.clock.sleep(UPLOAD_INTERVAL);
    dev.set(ID, &value).unwrap();
    dev.set(ID, &Value::Trigger).unwrap();
    let note = "Upload stopped. No picture data was sent.";
    assert_eq!(shown(&mut dev), (None, note.into()));
}

/// A failed page, then the keyboard back as a new USB node: nothing more goes to the old one,
/// and the new one is identified first, after the silence.
#[test]
fn a_failed_page_ends_the_upload_and_the_link() {
    let mut dev = sim_reopening(vec![Some(vec!["a501"]), None, Some(PASS.to_vec())]);
    dev.set(ID, &Value::Animation(plain(&[RED, BLUE]), 250))
        .unwrap();
    dev.background(SLICE, &|| false).unwrap();
    FAIL_SET.with(|f| f.set(Some(op::SCREEN_DATA)));
    assert!(
        dev.background(SLICE, &|| false).unwrap(),
        "so the UI hears of it"
    );
    FAIL_SET.with(|f| f.set(None));
    assert!(dev.link.is_none(), "the old node is closed");
    let failed = dev.pacing.last_transfer;
    let (progress, note) = shown(&mut dev);
    assert!(dev.link.is_none(), "shown from memory");
    assert!(!dev.background(SLICE, &|| false).unwrap());
    assert!(dev.controls().is_err(), "not back yet");
    let back = shown(&mut dev);
    assert_eq!(back, (None, note.clone()), "still says how it ended");
    let new = &dev.link.as_ref().unwrap().0.transport.log;
    assert_eq!((new[0].1, new[0].2), ('S', op::IDENTIFY));
    assert!(new[0].0 >= failed + POST_SET);
    assert!(new.iter().all(|e| e.2 != op::SCREEN_DATA));
    assert_eq!(progress, None);
    assert!(
        note.starts_with("Upload stopped: ") && note.ends_with(INCOMPLETE),
        "{note}"
    );
    // an unplugged keyboard in words, not as the system's error, whichever that is (#835)
    for error in [libc::ENODEV, libc::EIO] {
        let mut dev = started(&["a501"]);
        GONE.set(Some(error));
        dev.background(SLICE, &|| false).unwrap();
        GONE.set(None);
        let left = "Upload stopped: the keyboard was unplugged. No picture data was sent.";
        assert_eq!(dev.animation_note, left);
    }
}

/// The cable comes out while a click waits: the click isn't sent, and the page hears that the
/// upload ended, although the keyboard can't be read any more.
#[test]
fn a_command_that_waited_when_the_upload_broke_off_leaves_its_end_to_show() {
    let other = ("debounce", Value::Number(3.0));
    for (control, value) in [other, (ID, Value::Trigger)] {
        let mut back = PASS.to_vec();
        back.push("910001"); // the debounce, read before its write
        let mut dev = sim_reopening(vec![Some(vec!["a501"]), None, None, Some(back)]);
        dev.set(ID, &Value::Animation(plain(&[RED, BLUE]), 250))
            .unwrap();
        dev.background(SLICE, &|| false).unwrap();
        FAIL_SET.with(|f| f.set(Some(op::SCREEN_DATA)));
        dev.background(SLICE, &|| false).unwrap();
        FAIL_SET.with(|f| f.set(None));
        let set = dev.set(control, &value);
        let (progress, note) = shown(&mut dev);
        assert_eq!(progress, None);
        assert!(note.starts_with("Upload stopped: "), "{note}");
        match control {
            ID => set.unwrap(), // the cancel has what it wanted
            _ => assert_eq!(set.unwrap_err().to_string(), note),
        }
        // the next one goes to the keyboard again
        for _ in 0..2 {
            assert!(dev.link.is_none() && dev.controls().is_err());
        }
        assert_eq!(shown(&mut dev), (None, note));
        dev.set("debounce", &Value::Number(3.0)).unwrap();
    }
}

#[test]
fn a_suspend_ends_the_upload() {
    // before the first slice (no announce either), and between two
    for (slices, left) in [(0, "No picture data was sent."), (1, INCOMPLETE)] {
        let mut dev = started(&["a501"]);
        for _ in 0..slices {
            dev.background(SLICE, &|| false).unwrap();
        }
        let last = dev.link.as_ref().unwrap().0.pacing().last_transfer;
        ASLEEP.with(|a| a.set(Duration::from_secs(60)));
        dev.background(SLICE, &|| false).unwrap();
        ASLEEP.with(|a| a.set(Duration::ZERO));
        assert_eq!(dev.pacing.last_transfer, last, "sent something");
        let note = format!("Upload stopped: the computer was suspended. {left}");
        assert_eq!(shown(&mut dev), (None, note));
    }
}

/// What goes out has passed `whole`, whatever `start_animation` was given.
#[test]
fn an_animation_that_is_not_whole_is_never_announced() {
    let mut dev = started(&["a501"]);
    let last = dev.link.as_ref().unwrap().0.pacing().last_transfer;
    dev.animation.as_mut().unwrap().pages[7] = packet(0xAC, &[]);
    dev.background(SLICE, &|| false).unwrap();
    assert_eq!(dev.pacing.last_transfer, last, "sent something");
    let note = "Upload stopped: not a whole animation. No picture data was sent.";
    assert_eq!(shown(&mut dev), (None, note.into()));
}

#[test]
fn an_upload_needs_a_state_to_show_meanwhile() {
    let mut dev = sim(&[]);
    dev.state = None;
    let value = Value::Animation(plain(&[RED, BLUE]), 250);
    assert!(dev.set(ID, &value).is_err() && dev.animation.is_none());
}

#[test]
fn the_announce_waits_out_the_silence_after_a_write() {
    let mut dev = started(&["a501"]);
    let link = &mut dev.link().unwrap().0;
    link.write(&packet(op::SET_LEDPARAM, &[1])).unwrap();
    let wrote = link.pacing().last_transfer;
    dev.background(SLICE, &|| false).unwrap();
    assert!(log(&dev)[0].0 >= wrote + POST_SET);
}

/// Any write, not only an upload: the next start's first read must not come too soon.
#[test]
fn closing_waits_out_the_silence() {
    let mut dev = sim(&[]);
    let clock = dev.clock.clone();
    let link = &mut dev.link().unwrap().0;
    link.write(&packet(op::SET_LEDPARAM, &[1])).unwrap();
    let quiet = link.pacing().quiet_until;
    dev.drop_link();
    drop(dev);
    assert_eq!(clock.now(), quiet);
    // and no longer than that
    let dev = sim(&[]);
    let clock = dev.clock.clone();
    drop(dev);
    assert_eq!(clock.now(), Duration::ZERO);
}

/// The simulated keyboard seen from outside the worker, in real time.
#[derive(Clone, Default)]
struct Wire(std::sync::Arc<std::sync::Mutex<Vec<(Instant, Report)>>>);

impl Transport for Wire {
    fn set(&mut self, r: &Report) -> io::Result<()> {
        self.0.lock().unwrap().push((Instant::now(), *r));
        Ok(())
    }
    fn get(&mut self) -> io::Result<Report> {
        let asked = self.0.lock().unwrap().last().unwrap().1;
        let mut known = IDENTIFY
            .iter()
            .chain(&PASS)
            .chain(&["a501"])
            .map(|r| hex(r));
        Ok(known.find(|r| r[0] == asked[0]).unwrap_or(asked))
    }
}

/// The real worker, with commands queued during the upload and then a quit (r5's review).
#[test]
fn quitting_sends_no_more_pages_and_waits_out_the_silence() {
    use crate::worker::{Command, run};
    let wire = Wire::default();
    let opened = wire.clone();
    let open = Box::new(move || Ok(opened.clone()));
    let mut dev = Ak820Max::new("quit:kb".into(), open, SystemClock(Instant::now()));
    dev.modes_key = "quit-kb".into();
    dev.marks = load_marks(&dev.modes_key);
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || run(vec![Box::new(dev)], rx, |_| {}));
    let set = |control: &str, value| Command::Set {
        device: "quit:kb".into(),
        control: control.into(),
        value,
        seen: 0,
    };
    let until = |n: usize| {
        let deadline = Instant::now() + Duration::from_secs(60);
        let pages = || {
            wire.0
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.1[0] == op::SCREEN_DATA)
                .count()
        };
        while pages() < n {
            assert!(Instant::now() < deadline, "no page {n}");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    tx.send(set(ID, Value::Animation(plain(&[RED, BLUE]), 250)))
        .unwrap();
    until(10);
    for command in [
        Command::Refresh,
        set("backlight", Value::Bool(false)),
        Command::Scene(Scene::Off),
        Command::Restore,
    ] {
        tx.send(command).unwrap();
    }
    until(15);
    drop(tx);
    worker.join().unwrap();
    let ended = Instant::now();
    let log = wire.0.lock().unwrap();
    let from = log.iter().position(|e| e.1[0] == op::SCREEN_START).unwrap();
    let (up, sent) = (two_colours(), &log[from + 1..]);
    assert!(sent.len() < up.pages.len(), "went on after the quit");
    assert!(sent.iter().zip(&up.pages).all(|(e, page)| e.1 == *page));
    assert!(sent.windows(2).all(|w| w[1].0 - w[0].0 >= SCREEN_GAP));
    assert!(ended - sent.last().unwrap().0 >= POST_SET);
}

#[test]
fn a_screen_that_never_answers_gets_no_frame() {
    let mut l = link(&["a500"; 10]);
    two_colours().send_whole(&mut l).unwrap_err();
    assert_eq!(sent(&l), [op::SCREEN_START; 10]);
    let mut dev = started(&["a500"; 10]);
    dev.background(SLICE, &|| false).unwrap();
    let (progress, note) = shown(&mut dev);
    assert_eq!(progress, None);
    assert!(note.ends_with("No picture data was sent."), "{note}");
}

/// The two-colour upload as text, one report a line in hex.
fn frame_list(up: &animation::Animation) -> String {
    let line = |r: &Report| r.iter().map(|b| format!("{b:02x}")).collect::<String>() + "\n";
    std::iter::once(&up.start)
        .chain(&up.pages)
        .map(line)
        .collect()
}

/// Exactly the reports that passed the byte check (#319): a change needs a new check.
fn assert_checked(up: &animation::Animation) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut sum = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = sum.stdin.take().unwrap();
    stdin.write_all(frame_list(up).as_bytes()).unwrap();
    drop(stdin);
    let out = String::from_utf8(sum.wait_with_output().unwrap().stdout).unwrap();
    let checked = "0057f7b48ed424d3012cfe611b654cf4834791f254c7dce4f810f19f31e3b724";
    assert_eq!(out.split(' ').next(), Some(checked));
}

#[test]
fn the_live_test_sends_the_reports_that_were_checked() {
    assert_checked(&two_colours());
}

/// Live #319: a red and a blue frame, 250 apart, about 24 s. It replaces the animation on
/// the screen for good: run it only once the user agreed to that. Runs only when
/// `RGBGUI_LIVE_WRITE` names this test.
#[test]
#[ignore = "replaces the screen's animation"]
fn ak820_live_screen_animation() {
    if !crate::devices::live_write_opt_in(
        "devices::ajazz_ak820_max::tests::animation::ak820_live_screen_animation",
    ) {
        return;
    }
    let mut up = two_colours();
    assert_checked(&up);
    let mut link = live_link();
    let state = read_state(&mut link).unwrap();
    up.send_whole(&mut link)
        .expect("upload failed: stop, the endpoint may have stalled");
    let after = read_state(&mut link).expect("read-back failed: stop");
    assert_eq!(after, state, "the upload moved another setting");
    eprintln!("sent whole, and the settings read back unchanged");
}
