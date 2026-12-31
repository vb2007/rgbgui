//! Animations for the screen (#319): one `0xA5` announce, then every frame's `0x25` pages,
//! sent in idle-time slices so that the other devices keep working for the minutes it takes.
//! Nothing else goes to the board until the last page, reads included: no one has tested what
//! another command between two pages does.

use super::{
    Ak820Max, Clock, FRAME_BYTES, Link, POST_SET, PRE_SET, Report, SCREEN_GAP, SCREEN_PAGE,
    SCREEN_SIDE, TOO_SOON, Transport, op, packet, screen_announce, screen_pages,
};
use crate::model::{Control, Kind, Rgb, Value, refusal};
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
            if !up.whole() {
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
            return Err(refusal(io::ErrorKind::WouldBlock, TOO_SOON));
        }
        self.link()?;
        // during the upload `controls` serves this instead of reading the board
        if self.state.is_none() {
            return Err(io::Error::other("state not read yet"));
        }
        up.asleep = self.clock.asleep();
        self.animation = Some(up);
        self.animation_note.clear();
        Ok(())
    }

    /// `set` while an upload runs: only its cancel. Everything else would put another command
    /// between two pages.
    pub(super) fn set_during_animation(&mut self, control: &str, value: &Value) -> io::Result<()> {
        if (control, value) != (ID, &Value::Trigger) {
            let why = match self.animation {
                Some(_) => BUSY,
                None => &self.animation_note, // it just broke off
            };
            return Err(refusal(io::ErrorKind::WouldBlock, why));
        }
        self.end_animation(None);
        Ok(())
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
                self.animation_cut = false;
                self.animation_note = format!("Sent {frames} frames in the last upload.");
            }
            Ok(()) => {}
        }
        self.cached = true;
    }

    fn end_animation(&mut self, why: Option<&str>) {
        let Some(up) = self.animation.take() else {
            return;
        };
        let why = why.map(|w| format!(": {w}")).unwrap_or_default();
        let sent = if up.announced {
            ""
        } else {
            " No picture data was sent."
        };
        // also after one that sent nothing: an earlier one may have left it so (#1130)
        self.animation_cut |= up.announced;
        let left = match (self.animation_cut, up.announced) {
            (false, _) => String::new(),
            (true, true) => format!(" {INCOMPLETE}"),
            (true, false) => format!(" {STILL_INCOMPLETE}"),
        };
        self.animation_note = format!("Upload stopped{why}.{sent}{left}");
        // the outcome shows at once; the refresh after it reads the board
        self.cached = true;
    }

    /// Adds the animation control after the stored pictures. While an upload runs, everything
    /// else on this keyboard is greyed.
    pub(super) fn animation_control(&self, controls: &mut Vec<Control>) {
        let progress = self
            .animation
            .as_ref()
            .map(|up| (up.sent, up.pages.len(), up.pages.len() / FRAME_PAGES));
        if progress.is_some() {
            for c in controls.iter_mut() {
                c.enabled = false;
                if c.id == "screen_state" {
                    c.kind = Kind::Readout("An animation is uploading".into());
                }
            }
        }
        let control = Control {
            enabled: progress.is_some() || self.upload_ready(),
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
}

/// What the user agrees to. The stored pictures stay, though an animation's first frames have the
/// same numbers as their slots (tried with 2, 6 and 25 frames, #319).
const REPLACES: &str = "It replaces the animation on the keyboard, which can't be read back. \
     Keep the cable plugged in until the upload is done.";
/// Why the keyboard takes nothing else during an upload.
pub(super) const BUSY: &str = "an animation is uploading; wait for it or cancel it";
pub(super) const INCOMPLETE: &str =
    "The animation on the keyboard is incomplete. Upload again to replace it.";
/// After an upload that sent nothing: an earlier one left it so.
pub(super) const STILL_INCOMPLETE: &str =
    "The animation on the keyboard is still incomplete. Upload again to replace it.";
