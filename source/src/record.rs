//! Records the keys pressed in the window as macro steps (#550). What the user types must never
//! reach a log: nothing here prints a key or a step.

use rgbgui::model::Step;
use slint::winit_030::winit::keyboard::{KeyCode, PhysicalKey};
use std::time::{Duration, Instant};

/// Holding Escape this long ends a recording; a shorter Escape is recorded.
pub const STOP_HOLD: Duration = Duration::from_secs(2);
const ESCAPE: u32 = 0x0007_0029;

/// Keys by their place on the keyboard, whatever the layout: each run counts up from its HID id.
#[rustfmt::skip]
const KEYS: &[(u32, &[KeyCode])] = {
    use KeyCode::*;
    &[
        (0x04, &[
            KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM,
            KeyN, KeyO, KeyP, KeyQ, KeyR, KeyS, KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
            Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9, Digit0,
            Enter, Escape, Backspace, Tab, Space, Minus, Equal, BracketLeft, BracketRight,
            Backslash,
        ]),
        // 0x32, the ISO keyboards' key beside Enter, reaches Linux programs as Backslash too
        (0x33, &[
            Semicolon, Quote, Backquote, Comma, Period, Slash, CapsLock,
            F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12,
            PrintScreen, ScrollLock, Pause, Insert, Home, PageUp, Delete, End, PageDown,
            ArrowRight, ArrowLeft, ArrowDown, ArrowUp,
            NumLock, NumpadDivide, NumpadMultiply, NumpadSubtract, NumpadAdd, NumpadEnter,
            Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9,
            Numpad0, NumpadDecimal, IntlBackslash, ContextMenu,
        ]),
        (0x68, &[F13, F14, F15, F16, F17, F18, F19, F20, F21, F22, F23, F24]),
        (0xE0, &[
            ControlLeft, ShiftLeft, AltLeft, SuperLeft,
            ControlRight, ShiftRight, AltRight, SuperRight,
        ]),
    ]
};

/// The HID usage of a key, if a macro step can hold it.
pub fn usage(key: PhysicalKey) -> Option<u32> {
    let PhysicalKey::Code(code) = key else {
        return None;
    };
    KEYS.iter().find_map(|(first, run)| {
        let i = run.iter().position(|k| *k == code)?;
        Some(0x0007_0000 + first + i as u32)
    })
}

/// A recording under way: it adds to the end of the steps it is given.
pub struct Recorder {
    pauses: bool,
    /// The recorded keys that are down, in the order they were pressed.
    held: Vec<u32>,
    /// When the last step was recorded.
    last: Option<Instant>,
    /// Escape is down and no other key was pressed after it: since when, and the steps before it.
    escape: Option<(Instant, usize)>,
}

impl Recorder {
    pub fn new(pauses: bool) -> Self {
        Self {
            pauses,
            held: Vec::new(),
            last: None,
            escape: None,
        }
    }

    /// A key went down or up. False, with nothing recorded, when it doesn't fit any more
    /// together with the releases that are still to come. A release whose press wasn't recorded
    /// is left out.
    pub fn key(
        &mut self,
        steps: &mut Vec<Step>,
        usage: u32,
        down: bool,
        at: Instant,
        fits: impl Fn(&[Step]) -> bool,
    ) -> bool {
        if down == self.held.contains(&usage) {
            return true;
        }
        let before = steps.len();
        if let Some(last) = self.last.filter(|_| self.pauses) {
            // a minute at most, as in the step's own field
            let ms = at.saturating_duration_since(last).as_millis().min(60_000) as u32;
            if ms > 0 {
                steps.push(Step::Delay(ms));
            }
        }
        steps.push(Step::Key { usage, down });
        let mut held = self.held.clone();
        held.retain(|u| *u != usage);
        held.extend(down.then_some(usage));
        let mut whole = steps.clone();
        release(&mut whole, &held);
        if !fits(&whole) {
            steps.truncate(before);
            return false;
        }
        self.held = held;
        self.last = Some(at);
        // letting go of a key pressed earlier doesn't take it back
        if down || usage == ESCAPE {
            self.escape = (down && usage == ESCAPE).then_some((at, before));
        }
        true
    }

    /// Whether Escape has been held alone since `since`. If so, it isn't part of the macro.
    pub fn held_escape(&mut self, steps: &mut Vec<Step>, since: Instant) -> bool {
        let Some((_, before)) = self.escape.filter(|(at, _)| *at == since) else {
            return false;
        };
        let press = Step::Key {
            usage: ESCAPE,
            down: true,
        };
        if let Some(i) = steps[before..].iter().position(|s| *s == press) {
            steps.remove(before + i);
            // the pause before it goes too, unless other keys were let go since
            if before + i == steps.len() {
                steps.truncate(before);
            }
        }
        self.held.retain(|u| *u != ESCAPE);
        true
    }

    /// Releases what is still held, so that no key stays down when the macro plays.
    pub fn finish(self, steps: &mut Vec<Step>) {
        release(steps, &self.held);
    }
}

fn release(steps: &mut Vec<Step>, held: &[u32]) {
    let up = |&usage: &u32| Step::Key { usage, down: false };
    steps.extend(held.iter().rev().map(up));
}

#[cfg(test)]
mod tests {
    use super::*;
    use rgbgui::model;

    const A: u32 = 0x0007_0004;
    const B: u32 = 0x0007_0005;

    fn key(usage: u32, down: bool) -> Step {
        Step::Key { usage, down }
    }

    /// Records `(usage, down, ms since the start)` after `steps`; the recorder and each answer.
    fn record(
        pauses: bool,
        steps: &mut Vec<Step>,
        keys: &[(u32, bool, u64)],
        max: usize,
    ) -> (Recorder, Vec<bool>, Instant) {
        let start = Instant::now();
        let mut r = Recorder::new(pauses);
        let taken = keys
            .iter()
            .map(|&(usage, down, ms)| {
                let at = start + Duration::from_millis(ms);
                r.key(steps, usage, down, at, |s| s.len() <= max)
            })
            .collect();
        (r, taken, start)
    }

    #[test]
    fn every_key_the_steps_can_name_has_its_place() {
        let mut found: Vec<u32> = Vec::new();
        for (first, run) in KEYS {
            for (i, code) in run.iter().enumerate() {
                let usage = usage(PhysicalKey::Code(*code)).unwrap();
                assert_eq!(
                    usage,
                    0x0007_0000 + first + i as u32,
                    "{code:?} is there twice"
                );
                found.push(usage);
                // the names agree wherever both spell a key the same way
                let (name, code) = (model::usage_name(usage).unwrap(), format!("{code:?}"));
                let plain = code.strip_prefix("Key").or(code.strip_prefix("Digit"));
                if let Some(plain) = plain.or(code.starts_with('F').then_some(&*code)) {
                    assert_eq!(plain, name);
                }
            }
        }
        let named = model::USAGES.iter().map(|(u, _)| *u);
        let missing: Vec<_> = named
            .filter(|u| u >> 16 == 7 && !found.contains(u))
            .collect();
        assert_eq!(missing, [0x0007_0032], "see KEYS");
        for (code, name) in [
            (KeyCode::KeyZ, "Z"),
            (KeyCode::Slash, "/"),
            (KeyCode::PageDown, "PgDn"),
            (KeyCode::ArrowUp, "Up"),
            (KeyCode::NumpadEnter, "KP Enter"),
            (KeyCode::Numpad0, "KP 0"),
            (KeyCode::ContextMenu, "Menu"),
            (KeyCode::SuperRight, "R Win"),
        ] {
            let usage = usage(PhysicalKey::Code(code)).unwrap();
            assert_eq!(model::usage_name(usage), Some(name));
        }
        assert_eq!(usage(PhysicalKey::Code(KeyCode::AudioVolumeUp)), None);
    }

    #[test]
    fn keys_go_after_the_steps_with_or_without_the_pauses() {
        let keys = [(A, true, 5), (B, true, 5), (A, false, 85), (B, false, 100)];
        let mut steps = vec![Step::Delay(7)];
        record(true, &mut steps, &keys, 99);
        let want = [
            Step::Delay(7),
            key(A, true),
            // no pause of 0 ms
            key(B, true),
            Step::Delay(80),
            key(A, false),
            Step::Delay(15),
            key(B, false),
        ];
        assert_eq!(steps, want);
        steps.clear();
        record(false, &mut steps, &keys, 99);
        assert_eq!(
            steps,
            [key(A, true), key(B, true), key(A, false), key(B, false)]
        );
    }

    #[test]
    fn repeats_and_strange_releases_are_left_out_and_held_keys_are_released() {
        let mut steps = Vec::new();
        // B went down before the recording
        let keys = [(B, false, 0), (A, true, 10), (A, true, 500), (B, true, 510)];
        let (r, taken, _) = record(false, &mut steps, &keys, 99);
        assert_eq!(taken, [true; 4]);
        r.finish(&mut steps);
        assert_eq!(
            steps,
            [key(A, true), key(B, true), key(B, false), key(A, false)]
        );
    }

    #[test]
    fn a_full_macro_still_has_room_for_the_releases() {
        let mut steps = Vec::new();
        let keys = [(A, true, 0), (B, true, 10), (B, false, 20)];
        // A, a pause, and A's release fill it
        let (r, taken, _) = record(true, &mut steps, &keys, 3);
        assert_eq!(taken, [true, false, true]);
        r.finish(&mut steps);
        assert_eq!(steps, [key(A, true), key(A, false)]);
    }

    #[test]
    fn only_a_long_escape_with_no_press_after_it_ends_a_recording() {
        // the long one, and the pause before it, aren't part of the macro
        let mut steps = Vec::new();
        let keys = [(A, true, 0), (A, false, 10), (ESCAPE, true, 50)];
        let (mut r, _, start) = record(true, &mut steps, &keys, 99);
        let pressed = start + Duration::from_millis(50);
        assert!(!r.held_escape(&mut steps, start), "another press");
        assert!(r.held_escape(&mut steps, pressed));
        r.finish(&mut steps);
        assert_eq!(steps, [key(A, true), Step::Delay(10), key(A, false)]);
        // A is let go only after Escape went down
        let mut steps = Vec::new();
        let keys = [(A, true, 0), (ESCAPE, true, 10), (A, false, 20)];
        let (mut r, _, start) = record(true, &mut steps, &keys, 99);
        assert!(r.held_escape(&mut steps, start + Duration::from_millis(10)));
        r.finish(&mut steps);
        let pause = Step::Delay(10);
        assert_eq!(steps, [key(A, true), pause, pause, key(A, false)]);
        // released, or another key pressed: a key like any other
        for next in [(ESCAPE, false, 60), (A, true, 60)] {
            let mut steps = Vec::new();
            let (mut r, _, start) = record(false, &mut steps, &[(ESCAPE, true, 0), next], 99);
            assert!(!r.held_escape(&mut steps, start));
            assert_eq!(steps, [key(ESCAPE, true), key(next.0, next.1)]);
        }
    }
}
