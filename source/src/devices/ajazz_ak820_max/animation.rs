//! Animations for the screen (#319): one `0xA5` announce, then every frame's `0x25` pages,
//! sent in idle-time slices so that the other devices keep working for the minutes it takes.
//! Nothing else goes to the board until the last page, reads included: no one has tested what
//! another command between two pages does.
//!
//! Clearing the screen (#552) sends all-zero pictures the same way, one place after the other: the
//! screen counts a place as empty when everything it got for it is zero (seen with Picture 2).

use super::{
    Ak820Max, Clock, FRAME_BYTES, Link, POST_SET, PRE_SET, Report, SCREEN_GAP, SCREEN_PAGE,
    SCREEN_SIDE, SCREEN_SLOTS, Transport, UPLOAD_INTERVAL, choice, encode_still, op, packet,
    picture_name, screen_announce, screen_pages, screen_upload_ok,
};
use crate::model::{Clearing, Control, Kind, Rgb, Value, refusal};
use std::io;
use std::time::Duration;

/// About 5 minutes at `SCREEN_GAP`. The vendor app allows 194, its 7 MiB of flash.
pub const MAX_FRAMES: usize = 25;
/// The `0x25` pages of one full frame.
pub(super) const FRAME_PAGES: usize = FRAME_BYTES.div_ceil(SCREEN_PAGE);
/// What a frame takes at least; the transfers come on top.
const FRAME_TIME: Duration = Duration::from_millis(FRAME_PAGES as u64 * 20);
const _: () = assert!(SCREEN_GAP.as_millis() == 20);
/// The control's id.
pub(super) const ID: &str = "screen_animation";

/// An upload, whole and encoded before its first byte goes out.
pub(super) struct Animation {
    pub(super) start: Report,
    pub(super) pages: Vec<Report>,
    /// The board answered the announce: from here on, stopping leaves it incomplete.
    announced: bool,
    sent: usize,
    /// `Clock::asleep` when the upload began.
    asleep: Duration,
}

/// `frames` (each 128 × 128, row-major) shown `delay` apart: 2 to `MAX_FRAMES` of them, as a
/// single frame is a still picture. The delay is in ms, as the vendor app sends it.
pub(super) fn encode(frames: &[Vec<Rgb>], delay: u8) -> Option<Animation> {
    if !(2..=MAX_FRAMES).contains(&frames.len()) || delay == 0 {
        return None;
    }
    let count = frames.len() as u8;
    let pages: Option<Vec<_>> = (0..)
        .zip(frames)
        .map(|(i, pixels)| screen_pages(i, count, delay, pixels))
        .collect();
    Some(Animation {
        start: screen_announce(0, count, delay),
        pages: pages?.concat(),
        announced: false,
        sent: 0,
        asleep: Duration::ZERO,
    })
}

impl Animation {
    /// Every frame whole and in order, all of the announce's count and delay, and no other
    /// opcode anywhere.
    pub(super) fn whole(&self) -> bool {
        let (count, delay) = (self.start[2], self.start[3]);
        (2..=MAX_FRAMES).contains(&usize::from(count))
            && delay > 0
            && self.start == screen_announce(0, count, delay)
            && self.pages.len() == usize::from(count) * FRAME_PAGES
            && self.pages.iter().enumerate().all(|(i, page)| {
                let (frame, at) = (i / FRAME_PAGES, i % FRAME_PAGES);
                let n = SCREEN_PAGE.min(FRAME_BYTES - at * SCREEN_PAGE);
                let [lo, hi] = (at as u16).to_le_bytes();
                let head = [frame as u8, count, delay, lo, hi, n as u8];
                page[..8] == packet(op::SCREEN_DATA, &head)[..8]
                    && page[8 + n..].iter().all(|b| *b == 0)
            })
    }

    /// The keyboard may have lost power, and with it the frames so far.
    fn not_suspended(&self, clock: &impl Clock) -> io::Result<()> {
        if clock.asleep().saturating_sub(self.asleep) > Duration::from_millis(100) {
            return Err(io::Error::other("the computer was suspended"));
        }
        Ok(())
    }

    /// The whole upload in one go, for the live test.
    #[cfg(test)]
    pub(super) fn send_whole<T: Transport, C: Clock>(
        &mut self,
        link: &mut Link<T, C>,
    ) -> io::Result<()> {
        self.asleep = link.clock.asleep();
        link.send_animation(self, Duration::MAX, &|| false)
    }
}

impl<T: Transport, C: Clock> Link<T, C> {
    /// Sends the next pages of `up` until `budget` is used or `stop()` is true, which is
    /// checked before each; the first call sends the announce. Pages keep `SCREEN_GAP`, also
    /// across two calls. An error means the upload is over: a page is never sent twice.
    fn send_animation(
        &mut self,
        up: &mut Animation,
        budget: Duration,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        if !up.announced {
            if !(up.whole() || screen_upload_ok(&up.start, &up.pages)) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "not a whole animation",
                ));
            }
            self.wait_until(
                self.pacing
                    .quiet_until
                    .max(self.pacing.last_transfer + PRE_SET),
            );
            if stop() {
                return Ok(());
            }
            up.not_suspended(&self.clock)?;
            let ready = self.announce_screen(&up.start);
            self.page_sent();
            ready?;
            up.announced = true;
        }
        let begin = self.clock.now();
        while up.sent < up.pages.len() && self.clock.now() - begin < budget && !stop() {
            self.wait_until(self.pacing.last_transfer + SCREEN_GAP);
            // after the wait, which a suspend may have stretched
            up.not_suspended(&self.clock)?;
            let sent = self.transport.set(&up.pages[up.sent]);
            self.page_sent();
            sent?;
            up.sent += 1;
        }
        Ok(())
    }

    /// After each transfer, so the silence and the cooldown hold however the upload ends.
    fn page_sent(&mut self) {
        self.pacing.last_transfer = self.clock.now();
        self.pacing.last_upload = Some(self.pacing.last_transfer);
        self.pacing.quiet_until = self.pacing.last_transfer + POST_SET;
    }
}

impl<T: Transport, C: Clock + Clone> Ak820Max<T, C> {
    /// Takes an upload; its first page goes out in the next idle slice.
    pub(super) fn start_animation(&mut self, frames: &[Vec<Rgb>], delay: u8) -> io::Result<()> {
        let mut up = encode(frames, delay).ok_or_else(|| {
            refusal(
                io::ErrorKind::InvalidInput,
                format!("an animation has 2 to {MAX_FRAMES} frames"),
            )
        })?;
        if !self.upload_ready() {
            return Err(refusal(io::ErrorKind::WouldBlock, "one upload per 10 s"));
        }
        self.link()?;
        // during the upload `controls` serves this instead of reading the board
        if self.state.is_none() {
            return Err(io::Error::other("state not read yet"));
        }
        up.asleep = self.clock.asleep();
        self.animation = Some(up);
        self.forget_uploads();
        Ok(())
    }

    /// Empties the notes on how the last upload and the last clearing ended.
    pub(super) fn forget_uploads(&mut self) {
        self.animation_note.clear();
        self.clear_note.clear();
    }

    /// Empties the stored pictures, and the `animation` too, in the next idle slices.
    pub(super) fn start_clearing(&mut self, animation: bool) {
        self.forget_uploads();
        self.clearing = Some(Places {
            animation,
            done: 0,
            asleep: self.clock.asleep(),
        });
    }

    /// Why the keyboard takes nothing else now: an upload, or a clearing, its pauses included.
    pub(super) fn busy(&self) -> Option<&'static str> {
        let upload = self.animation.is_some().then_some(BUSY);
        self.clearing.is_some().then_some(CLEARING).or(upload)
    }

    /// `set` while an upload or a clearing runs: only its cancel. Everything else would put
    /// another command between two pages.
    pub(super) fn set_during_animation(&mut self, control: &str, value: &Value) -> io::Result<()> {
        let cancel = if self.clearing.is_some() { STOP } else { ID };
        if (control, value) != (cancel, &Value::Trigger) {
            let why = match self.busy() {
                Some(why) => why.into(),
                // it just broke off; the start of one forgets how the other ended
                None => [self.animation_note.as_str(), self.clear_note.as_str()].concat(),
            };
            return Err(refusal(io::ErrorKind::WouldBlock, why));
        }
        self.end_animation(None);
        Ok(())
    }

    /// One idle slice between two places: waits out the cooldown, then readies the next upload.
    /// After a reset the state has to be read first, by `controls`.
    pub(super) fn next_place(&mut self, budget: Duration, stop: &dyn Fn() -> bool) {
        let pacing = self.link.as_ref().map_or(self.pacing, |(l, _)| l.pacing());
        let ready = pacing
            .last_upload
            .map_or(Duration::ZERO, |t| t + UPLOAD_INTERVAL);
        let begin = self.clock.now();
        while self.clock.now() < ready {
            if stop() || self.clock.now() - begin >= budget {
                return;
            }
            let left = ready - self.clock.now();
            self.clock.sleep(left.min(Duration::from_millis(50)));
        }
        if let (Some(places), Some(_)) = (&self.clearing, &self.state) {
            self.animation = Some(Animation {
                asleep: places.asleep,
                ..zeros(places.done)
            });
        }
    }

    /// One idle slice of the upload. An error ends it, and shows in the control.
    pub(super) fn animation_slice(&mut self, budget: Duration, stop: &dyn Fn() -> bool) {
        let (Some(up), Some((link, _))) = (self.animation.as_mut(), self.link.as_mut()) else {
            return;
        };
        let frames = up.pages.len() / FRAME_PAGES;
        match link.send_animation(up, budget, stop) {
            // the next command identifies the board again
            Err(e) => {
                let unplugged = link.transport.gone() || e.raw_os_error() == Some(libc::ENODEV);
                self.drop_link();
                let why = e.to_string();
                self.end_animation(Some(if unplugged {
                    "the keyboard was unplugged"
                } else {
                    &why
                }));
            }
            Ok(()) if up.sent == up.pages.len() => {
                self.animation = None;
                match &mut self.clearing {
                    Some(places) => {
                        places.done += 1;
                        if places.done == places.all() {
                            let animation = if places.animation {
                                " and the animation"
                            } else {
                                ""
                            };
                            self.clear_note = format!("{ALL_CLEARED}{animation}.");
                            self.clearing = None;
                        }
                    }
                    None => {
                        self.animation_note = format!("Sent {frames} frames in the last upload.")
                    }
                }
            }
            Ok(()) => {}
        }
        self.cached = true;
    }

    /// Ends a clearing and an upload before their time, if one runs.
    pub(super) fn end_animation(&mut self, why: Option<&str>) {
        let up = self.animation.take();
        let why = why.map(|w| format!(": {w}")).unwrap_or_default();
        if let Some(places) = self.clearing.take() {
            self.clear_note = places.stopped(&why, up.is_some_and(|up| up.announced));
            self.cached = true;
            return;
        }
        let Some(up) = up else {
            return;
        };
        self.animation_note = if up.announced {
            format!("Upload stopped{why}. {INCOMPLETE}")
        } else {
            format!("Upload stopped{why}. No picture data was sent.")
        };
        // the outcome shows at once; the refresh after it reads the board
        self.cached = true;
    }

    /// Adds the animation control after the stored pictures. While an upload or a clearing runs,
    /// everything else on this keyboard is greyed.
    pub(super) fn animation_control(&self, controls: &mut Vec<Control>) {
        let progress = self
            .animation
            .as_ref()
            .filter(|_| self.clearing.is_none())
            .map(|up| (up.sent, up.pages.len(), up.pages.len() / FRAME_PAGES));
        let state = match self.clearing {
            Some(_) => "The screen is being cleared",
            None => "An animation is uploading",
        };
        for c in controls.iter_mut() {
            if let Some(why) = self.busy() {
                c.enabled = self.clearing.is_some() && c.id == STOP;
                if ["screen_state", "reset_state"].contains(&&*c.id) {
                    c.kind = Kind::Readout(state.into());
                }
                // only where the page always has a line for it: a note under each heading would
                // move the page when the upload ends by itself. The question says it for all
                if matches!(c.kind, Kind::KeyMap { .. } | Kind::KeyGrid { .. }) {
                    c.unavailable = Some(why.into());
                }
            }
            if let Kind::Picture { clearing, .. } = &mut c.kind {
                *clearing = match self.clearing {
                    Some(_) => Clearing::Running,
                    None if self.clear_note.starts_with(ALL_CLEARED) => Clearing::Done,
                    None => Clearing::No,
                };
            }
        }
        let control = Control {
            enabled: progress.is_some() || self.busy().is_none() && self.upload_ready(),
            ..Control::new(
                ID,
                "Animation",
                Kind::Animation {
                    width: SCREEN_SIDE as u16,
                    height: SCREEN_SIDE as u16,
                    max_frames: MAX_FRAMES,
                    frame_time: FRAME_TIME,
                    progress,
                    note: self.animation_note.clone(),
                },
            )
        }
        .group("Screen")
        .confirm(REPLACES);
        let at = controls.iter().position(|c| c.id == "screen_state");
        controls.insert(at.map_or(controls.len(), |i| i + 1), control);
    }

    /// Adds what the factory reset also clears (#552), and the clearing's own rows at the end of
    /// its group: always there, and the text that may take two lines last, so nothing moves.
    pub(super) fn clear_controls(&self, controls: &mut Vec<Control>) {
        let row = |id: &str, label, kind| Control::new(id, label, kind).group("Factory reset");
        // the choice goes with the id, so a press does what its question said, even when the
        // choice has just changed
        let with_choice = |id: &str| match self.clear {
            0 => id.to_string(),
            n => format!("{id}@{}", n + 1),
        };
        if let Some(at) = controls.iter().position(|c| c.id == "factory_reset") {
            if let Some(ask) = self.clear.checked_sub(1) {
                controls[at].id = with_choice("factory_reset");
                controls[at].confirm = Some(RESET_ASKS[ask].into());
            }
            let also = choice(CLEARS, Some(self.clear));
            controls.insert(
                at,
                row(CLEAR, "Also clear", also)
                    .help("Emptied right after the reset. It can't be restored."),
            );
        }
        let note = match &self.clearing {
            Some(p) => format!("Clearing {}. Keep the cable plugged in.", p.now()),
            None if self.clear_note.is_empty() => "Nothing is being cleared".into(),
            None => self.clear_note.clone(),
        };
        let only = row(
            &with_choice("clear_screen"),
            "Clear only the screen",
            Kind::Action,
        );
        controls.extend([
            Control {
                enabled: self.clear > 0,
                confirm: self.clear.checked_sub(1).map(|n| SCREEN_ASKS[n].into()),
                ..only
            }
            .help("Clears what \"Also clear\" names, without a reset. It also finishes a clearing that stopped."),
            Control {
                enabled: false, // `animation_control` lets it go while a clearing runs
                ..row(STOP, "Stop clearing", Kind::Action)
            },
            row("clear_state", "Screen", Kind::Readout(note)),
        ]);
    }
}

/// What "Also clear" offers, and its id. "Nothing" at every start: it's never saved.
pub(super) const CLEARS: [&str; 3] = ["Nothing", "Pictures", "Pictures and animation"];
pub(super) const CLEAR: &str = "clear";
/// Ends a clearing.
pub(super) const STOP: &str = "clear_stop";
const ALL_CLEARED: &str = "Cleared Pictures 1 to 5";
const _: () = assert!(SCREEN_SLOTS == 5); // as the texts say

/// The reset's question for each choice but "Nothing". No longer than the one without
/// (`reset_controls`): at a 29 px font, one line more fills the smallest window.
pub(super) const RESET_ASKS: [&str; 2] = [
    "This erases the keyboard's Bluetooth and 2.4 GHz pairings and the screen's five pictures, \
     and it can't be undone. Keymaps, macros, settings and the current lighting are backed up \
     first, for \"Restore from backup\". The reset takes about a minute, clearing 2 more. Closing \
     RGB GUI stops only the clearing. Not backed up: key modes, Custom preset switch values, \
     other effects' colours, per-key pictures not shown now, report rate and OS detection. The \
     animation may go too.",
    "This erases the keyboard's Bluetooth and 2.4 GHz pairings, the screen's five pictures and \
     its animation, and it can't be undone. Keymaps, macros, settings and the current lighting \
     are backed up first, for \"Restore from backup\". The reset takes about a minute, clearing 2 \
     to 3 more. Closing RGB GUI stops only the clearing. Not backed up: key modes, Custom preset \
     switch values, other effects' colours, per-key pictures not shown now, report rate and OS \
     detection.",
];
/// The same for "Clear only the screen".
const SCREEN_ASKS: [&str; 2] = [
    "This empties the screen's five stored pictures, and it can't be undone: the keyboard can't \
     send them back. The animation, the keys and the settings stay. It takes about 2 minutes. \
     Leave the cable plugged in until it's done.",
    "This empties the screen's five stored pictures and its animation, and it can't be undone: \
     the keyboard can't send them back. The keys and the settings stay. It takes 2 to 3 minutes. \
     Leave the cable plugged in until it's done.",
];

/// A clearing under way: the five pictures, then the animation if it goes too. The place being
/// sent is an `Animation` like any upload.
pub(super) struct Places {
    animation: bool,
    done: u8,
    /// `Clock::asleep` when it began: a suspend ends it, also one between two places.
    asleep: Duration,
}

impl Places {
    fn all(&self) -> u8 {
        SCREEN_SLOTS + u8::from(self.animation)
    }

    /// The place being cleared, or the next one during a pause.
    pub(super) fn now(&self) -> String {
        match self.done {
            n if n < SCREEN_SLOTS => format!("{} of {SCREEN_SLOTS}", picture_name(n)),
            _ => "the animation".into(),
        }
    }

    /// How far it came. `begun`: the keyboard had answered the current place's announce.
    fn stopped(&self, why: &str, begun: bool) -> String {
        let pictures = self.done.min(SCREEN_SLOTS);
        let but = if self.animation {
            ", not the animation"
        } else {
            ""
        };
        let half = match (begun, self.done < SCREEN_SLOTS) {
            (false, _) => String::new(),
            (true, true) => format!(" {} may be incomplete.", picture_name(self.done)),
            (true, false) => " The animation may be incomplete.".into(),
        };
        format!("Stopped{why}. Cleared: {pictures} of {SCREEN_SLOTS} pictures{but}.{half}")
    }
}

/// The upload that empties a place: a still picture for the five slots, then the shortest
/// animation, all zero.
pub(super) fn zeros(place: u8) -> Animation {
    let black = vec![[0; 3]; SCREEN_SIDE * SCREEN_SIDE];
    match encode_still(place, &black) {
        Some((start, pages)) => Animation {
            start,
            pages,
            announced: false,
            sent: 0,
            asleep: Duration::ZERO,
        },
        None => encode(&[black.clone(), black], 50).expect("two whole frames"),
    }
}

/// What the user agrees to. The stored pictures stay, though an animation's first frames have the
/// same numbers as their slots (tried with 2, 6 and 25 frames, #319).
const REPLACES: &str = "It replaces the animation on the keyboard, which can't be read back. \
     Keep the cable plugged in until the upload is done. The keyboard's other settings wait \
     until then.";
/// Why the keyboard takes nothing else during an upload.
pub(super) const BUSY: &str = "an animation is uploading; wait for it or cancel it";
const CLEARING: &str = "the screen is being cleared; wait for it or stop it";
pub(super) const INCOMPLETE: &str =
    "The animation on the keyboard is incomplete. Upload again to replace it.";
