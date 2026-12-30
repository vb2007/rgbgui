//! The screen picture picker's state in the glue: the picture staged for upload, already
//! scaled to the control's exact size (the preview shows those very pixels), the upload in
//! flight, and the pictures sent this session, since a screen can't report what it stores.

use crate::PictureEdit;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use rgbgui::model::{Clearing, Control, Kind, Rgb, Value};
use rgbgui::worker::{Status, Update};
use slint::{Image, Rgb8Pixel, SharedPixelBuffer};
use std::collections::HashMap;
use std::path::PathBuf;

/// The largest file read, and the longest side decoded: a screen holds a few hundred pixels,
/// and anything bigger only costs memory (a small PNG can claim 16000 × 16000).
const MAX_FILE: u64 = 64 << 20;
const MAX_SIDE: u32 = 8192;

/// `src` (`sw` × `sh`, row-major RGBA bytes) as `w` × `h` pixels: centre-cropped to the target's
/// shape, each target pixel the average of the source pixels it covers, alpha over black.
pub fn fit(src: &[u8], sw: usize, sh: usize, w: usize, h: usize) -> Vec<Rgb> {
    // the largest centred crop with the target's aspect
    let (cw, ch) = if sw * h > sh * w {
        ((sh * w / h).max(1), sh)
    } else {
        (sw, (sw * h / w).max(1))
    };
    let (x0, y0) = ((sw - cw) / 2, (sh - ch) / 2);
    // the source span of target cell i of n over len (at least one pixel when upscaling)
    let span = |i: usize, n: usize, len: usize| {
        let a = i * len / n;
        (a, ((i + 1) * len / n).max(a + 1))
    };
    let mut out = Vec::with_capacity(w * h);
    for ty in 0..h {
        let (ya, yb) = span(ty, h, ch);
        for tx in 0..w {
            let (xa, xb) = span(tx, w, cw);
            let mut sum = [0u64; 3];
            for y in ya..yb {
                let row = (y0 + y) * sw + x0;
                for p in src[(row + xa) * 4..(row + xb) * 4].as_chunks::<4>().0 {
                    let a = u64::from(p[3]);
                    for c in 0..3 {
                        sum[c] += u64::from(p[c]) * a;
                    }
                }
            }
            let n = ((yb - ya) * (xb - xa) * 255) as u64;
            out.push(sum.map(|s| ((s + n / 2) / n) as u8));
        }
    }
    out
}

/// The file at `path` (a leading "~/" is the home folder), if it's a regular file within
/// `MAX_FILE`: a pipe or a device would never end.
pub fn regular_file(path: &str) -> Result<PathBuf, String> {
    let file = match path.strip_prefix("~/") {
        Some(rest) => {
            std::env::var_os("HOME").map_or(PathBuf::from(path), |h| PathBuf::from(h).join(rest))
        }
        None => PathBuf::from(path),
    };
    let meta = std::fs::metadata(&file).map_err(|e| format!("Couldn't open {path}: {e}."))?;
    if !meta.is_file() {
        return Err(format!("{path} isn't a picture file."));
    }
    if meta.len() > MAX_FILE {
        return Err(format!("{path} is larger than {} MB.", MAX_FILE >> 20));
    }
    Ok(file)
}

/// The picture at `path` (a leading "~/" is the home folder) as `w` × `h` pixels (see
/// `fit`), turned upright by its EXIF orientation, or a message saying why not. Of a GIF, its
/// first frame.
pub fn load(path: &str, w: usize, h: usize) -> Result<Vec<Rgb>, String> {
    let path = path.trim();
    let file = regular_file(path)?;
    let no = |e: image::ImageError| {
        format!(
            "Couldn't read {path}: it isn't a PNG, JPEG or GIF, is damaged, or is larger than \
             {MAX_SIDE} × {MAX_SIDE} pixels ({e})."
        )
    };
    let mut reader = ImageReader::open(&file)
        .map_err(|e| format!("Couldn't open {path}: {e}."))?
        .with_guessed_format()
        .map_err(|e| format!("Couldn't open {path}: {e}."))?;
    let mut limits = Limits::default();
    (limits.max_image_width, limits.max_image_height) = (Some(MAX_SIDE), Some(MAX_SIDE));
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(no)?;
    let orientation = decoder.orientation().map_err(no)?;
    let mut picture = DynamicImage::from_decoder(decoder).map_err(no)?;
    picture.apply_orientation(orientation);
    let rgba = picture.to_rgba8();
    let (sw, sh) = (rgba.width() as usize, rgba.height() as usize);
    if sw == 0 || sh == 0 || w == 0 || h == 0 {
        return Err(format!("{path} has no pixels."));
    }
    Ok(fit(rgba.as_raw(), sw, sh, w, h))
}

/// `pixels` as an image for the preview.
pub fn image(pixels: &[Rgb], w: usize, h: usize) -> Image {
    let bytes: Vec<u8> = pixels.concat();
    Image::from_rgb8(SharedPixelBuffer::<Rgb8Pixel>::clone_from_slice(
        &bytes, w as u32, h as u32,
    ))
}

/// Pixels with their width and height.
type Pixels = (Vec<Rgb>, usize, usize);

struct Staged {
    device: String,
    control: String,
    path: String,
    /// The scaled pixels and their size, once a file has loaded.
    picture: Option<Pixels>,
    error: String,
    /// The number of the load in progress (see `PictureState::loads`), until it finishes.
    loading: Option<u64>,
    /// The slot being uploaded and the upload's command number, until its reply.
    uploading: Option<(usize, u64)>,
    /// The slot the last upload reached.
    done: Option<usize>,
}

#[derive(Default)]
pub struct PictureState {
    staged: Option<Staged>,
    /// (device, control, slot) → the picture sent there this session, as (pixels, w, h):
    /// plain data, since this state is shared with the worker's callback.
    sent: HashMap<(String, String, usize), Pixels>,
    /// (device, control, slot) → the warning about an upload there that broke off, until one goes
    /// through: the device can't say that a picture is incomplete.
    broken: HashMap<(String, String, usize), String>,
    /// (device, control) → the slot chosen for uploads. Kept here, not in the widget, which
    /// is rebuilt with its device's rows (after a refused write, say).
    chosen: HashMap<(String, String), usize>,
    /// Loads started so far: a load's result counts only if it's still the latest.
    loads: u64,
    /// When a write last left a screen disabled, or an animation upload or a clearing last ran:
    /// it may be cooling down for a while after.
    disabled: Option<std::time::Instant>,
    /// A cooldown poll (a Refresh a second later) is scheduled; see glue's reply closure.
    pub polling: bool,
    /// Bumped on each new sent picture or slot choice, so the UI asks for them again.
    pub generation: i32,
}

impl PictureState {
    /// Starts loading `path` for a control: the number to hand `loaded` with the result, or
    /// None during an upload. Any earlier picture is dropped, so nothing stale is uploaded.
    pub fn begin_load(&mut self, device: &str, control: &str, path: &str) -> Option<u64> {
        // and one decode at a time: a huge file entered again and again doesn't pile them up
        if self
            .staged
            .as_ref()
            .is_some_and(|s| s.uploading.is_some() || s.loading.is_some())
        {
            return None;
        }
        self.loads += 1;
        self.staged = Some(Staged {
            device: device.into(),
            control: control.into(),
            path: path.into(),
            picture: None,
            error: String::new(),
            loading: Some(self.loads),
            uploading: None,
            done: None,
        });
        Some(self.loads)
    }

    /// A load's result (`w` × `h` pixels, or why not), unless a later load replaced it. A
    /// failed load keeps the path, so it can be corrected.
    pub fn loaded(&mut self, load: u64, result: Result<Vec<Rgb>, String>, w: usize, h: usize) {
        let Some(s) = self.staged.as_mut().filter(|s| s.loading == Some(load)) else {
            return;
        };
        s.loading = None;
        match result {
            Ok(pixels) => s.picture = Some((pixels, w, h)),
            Err(e) => s.error = e,
        }
    }

    /// The slot uploads to this control go to: the one chosen, or the first.
    pub fn chosen(&self, device: &str, control: &str) -> usize {
        self.chosen
            .get(&(device.into(), control.into()))
            .copied()
            .unwrap_or(0)
    }

    pub fn choose(&mut self, device: &str, control: &str, slot: usize) {
        self.chosen.insert((device.into(), control.into()), slot);
        self.generation += 1;
    }

    /// What uploading sends: (device, control, value) to the chosen slot, unless there's no
    /// picture for that control or an upload is in flight.
    pub fn upload(&self, device: &str, control: &str) -> Option<(String, String, Value)> {
        let slot = self.chosen(device, control);
        let s = self.staged.as_ref()?;
        let (pixels, ..) = s.picture.as_ref()?;
        (s.device == device && s.control == control && s.uploading.is_none()).then(|| {
            (
                s.device.clone(),
                s.control.clone(),
                Value::Picture(slot, pixels.clone()),
            )
        })
    }

    /// Whether a write left a screen disabled in the last 30 s, or an upload or a clearing ran
    /// then, so it's likely cooling down and worth asking again soon. Any write: the AK820's key
    /// colours start its cooldown too (#499).
    pub fn cooling(&self) -> bool {
        self.disabled
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(30))
    }

    /// The upload went out as command `seq`.
    pub fn sending(&mut self, seq: u64) {
        let Some(slot) = self
            .staged
            .as_ref()
            .map(|s| self.chosen(&s.device, &s.control))
        else {
            return;
        };
        if let Some(s) = &mut self.staged {
            (s.uploading, s.done) = (Some((slot, seq)), None);
        }
    }

    /// Settles an upload once its device's reply has come: on success the slot's preview is
    /// recorded; on a refusal the banner says why and the picture stays staged. An upload that
    /// broke off may have overwritten a part of the slot.
    pub fn observe(&mut self, update: &Update) {
        // these go out in idle time, so their end answers no write. Only that: an update
        // of any other kind could come from the poll itself and keep it going for ever
        let states = match update {
            Update::Devices(all) => &all[..],
            Update::Device(d) | Update::Pushed(d) => std::slice::from_ref(d),
            Update::Scene { .. } => &[],
        };
        let clears = |c: &Control| {
            matches!(
                c.kind,
                Kind::Picture {
                    clearing: Clearing::Running,
                    ..
                }
            )
        };
        let runs = |c: &Control| {
            matches!(
                &c.kind,
                Kind::Animation {
                    progress: Some(_),
                    ..
                }
            ) || clears(c)
        };
        if states.iter().flat_map(|d| &d.controls).any(runs) {
            self.disabled = Some(std::time::Instant::now());
        }
        // what was sent to a screen being cleared isn't there any more, or soon won't be
        for d in states.iter().filter(|d| d.controls.iter().any(clears)) {
            let before = self.sent.len();
            self.sent.retain(|(device, ..), _| *device != d.id);
            self.generation += i32::from(self.sent.len() < before);
            if let Some(s) = self.staged.as_mut().filter(|s| s.device == d.id) {
                s.done = None;
            }
        }
        let Update::Device(d) = update else { return };
        let screen = |c: &Control| matches!(c.kind, Kind::Picture { .. }) && !c.enabled;
        if d.controls.iter().any(screen) {
            self.disabled = Some(std::time::Instant::now());
        }
        let Some(s) = &mut self.staged else { return };
        let Some((slot, seq)) = s.uploading else {
            return;
        };
        if s.device != d.id || d.seq < seq {
            return;
        }
        s.uploading = None;
        let key = (s.device.clone(), s.control.clone(), slot);
        match d.status {
            Status::Ok => {
                s.done = Some(slot);
                self.broken.remove(&key);
                if let Some((pixels, w, h)) = &s.picture {
                    self.sent.insert(key, (pixels.clone(), *w, *h));
                    self.generation += 1;
                }
            }
            Status::Refused(_) | Status::PermissionDenied(_) => {} // nothing was written
            Status::Error(_) | Status::Disconnected => {
                self.sent.remove(&key);
                self.generation += 1;
                let name = d.controls.iter().find_map(|c| match &c.kind {
                    Kind::Picture { slots, .. } if c.id == s.control => slots.get(slot),
                    _ => None,
                });
                let told = format!(
                    "The upload to {} broke off, so that picture may be incomplete. Upload again to replace it.",
                    name.map_or("the screen", String::as_str)
                );
                self.broken.insert(key, told);
            }
        }
    }

    pub fn view(&self) -> PictureEdit {
        let Some(s) = &self.staged else {
            return PictureEdit::default();
        };
        let chosen = self.chosen(&s.device, &s.control);
        let broken = (self.broken)
            .get(&(s.device.clone(), s.control.clone(), chosen))
            .filter(|_| s.error.is_empty() && s.uploading.is_none());
        PictureEdit {
            device: s.device.as_str().into(),
            control: s.control.as_str().into(),
            path: s.path.as_str().into(),
            preview: s
                .picture
                .as_ref()
                .map(|(p, w, h)| image(p, *w, *h))
                .unwrap_or_default(),
            loaded: s.picture.is_some(),
            loading: s.loading.is_some(),
            error: broken.unwrap_or(&s.error).as_str().into(),
            uploading: s.uploading.is_some(),
            slot: s
                .uploading
                .map(|(slot, _)| slot)
                .or(s.done)
                .map_or(-1, |n| n as i32),
            done: s.done.is_some(),
        }
    }

    /// The picture sent to that slot this session, or an empty image.
    pub fn sent(&self, device: &str, control: &str, slot: usize) -> Image {
        self.sent
            .get(&(device.into(), control.into(), slot))
            .map(|(p, w, h)| image(p, *w, *h))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rgbgui::model::{self, DeviceKind};
    use rgbgui::worker::DeviceState;

    #[test]
    fn fit_crops_to_the_centre_and_averages() {
        // 4 × 2 → 1 × 1: the centre 2 × 2 (columns 1 and 2), red and blue averaged
        let (r, b, k) = ([255, 0, 0, 255], [0, 0, 255, 255], [0, 255, 0, 255]);
        let src = [k, r, b, k, k, r, b, k].concat();
        assert_eq!(fit(&src, 4, 2, 1, 1), vec![[128, 0, 128]]);
        // 2 × 1 → 2 × 1 is unchanged
        assert_eq!(fit(&src[4..12], 2, 1, 2, 1), vec![[255, 0, 0], [0, 0, 255]]);
    }

    #[test]
    fn fit_upscales_and_puts_alpha_over_black() {
        // 1 × 1 half-transparent white → 3 × 2, every pixel mid grey
        assert_eq!(fit(&[255, 255, 255, 128], 1, 1, 3, 2), vec![[128; 3]; 6]);
    }

    #[test]
    fn a_png_loads_at_the_exact_size() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/screenshots/about.png");
        assert_eq!(load(path, 128, 64).unwrap().len(), 128 * 64);
    }

    /// From the #149 review: a pipe, a device or a folder is refused before it's read, and
    /// so is a picture too large to decode.
    #[test]
    fn only_regular_files_of_bounded_size_load() {
        for (path, why) in [
            ("/no/such/file.png", "Couldn't open"),
            ("/dev/zero", "isn't a picture file"),
            ("/tmp", "isn't a picture file"),
        ] {
            let e = load(path, 4, 4).unwrap_err();
            assert!(e.contains(path) && e.contains(why), "{e}");
        }
        // past 64 MB (sparse, so nothing is written)
        let big = std::env::temp_dir().join(format!("rgbgui-big-{}.png", std::process::id()));
        std::fs::File::create(&big)
            .unwrap()
            .set_len(65 << 20)
            .unwrap();
        let e = load(big.to_str().unwrap(), 4, 4).unwrap_err();
        std::fs::remove_file(&big).unwrap();
        assert!(e.contains("larger than 64 MB"), "{e}");
        // a valid PNG header claiming 16000 × 16000
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend(16000u32.to_be_bytes());
        png.extend(16000u32.to_be_bytes());
        png.extend([8, 6, 0, 0, 0]);
        let crc = {
            // CRC-32 of "IHDR" and its data, as PNG requires
            let mut c = 0xffff_ffffu32;
            for &b in &png[12..] {
                c ^= u32::from(b);
                for _ in 0..8 {
                    c = if c & 1 != 0 {
                        0xedb8_8320 ^ (c >> 1)
                    } else {
                        c >> 1
                    };
                }
            }
            !c
        };
        png.extend(crc.to_be_bytes());
        let file = std::env::temp_dir().join(format!("rgbgui-huge-{}.png", std::process::id()));
        std::fs::write(&file, &png).unwrap();
        let e = load(file.to_str().unwrap(), 4, 4).unwrap_err();
        std::fs::remove_file(&file).unwrap();
        assert!(e.contains("limit") || e.contains("Limit"), "{e}");
    }

    #[test]
    fn a_bad_file_says_so_and_stages_nothing_to_upload() {
        let mut s = PictureState::default();
        let n = s.begin_load("d", "screen", "/no/such/file.png").unwrap();
        assert!(s.view().loading);
        s.loaded(n, load("/no/such/file.png", 4, 4), 4, 4);
        let v = s.view();
        assert!(!v.loaded && !v.loading && v.error.contains("/no/such/file.png"));
        assert!(s.upload("d", "screen").is_none());
    }

    #[test]
    fn one_load_at_a_time_and_only_its_own_result_counts() {
        let mut s = PictureState::default();
        let first = s.begin_load("d", "screen", "a.png").unwrap();
        assert!(
            s.begin_load("d", "screen", "b.png").is_none(),
            "two decodes at once"
        );
        s.loaded(first + 1, Ok(vec![[1, 1, 1]]), 1, 1);
        assert!(!s.view().loaded, "a stale load landed");
        s.loaded(first, Ok(vec![[2, 2, 2]]), 1, 1);
        assert!(s.view().loaded);
        assert!(
            s.begin_load("d", "screen", "b.png").is_some(),
            "a new load after it"
        );
    }

    fn reply(seq: u64, status: Status) -> Update {
        Update::Device(DeviceState {
            id: "d".into(),
            name: "D".into(),
            kind: DeviceKind::Keyboard,
            status,
            unsaved: None,
            controls: vec![Control::new(
                "screen",
                "Screen",
                Kind::Picture {
                    width: 2,
                    height: 1,
                    slots: vec!["Picture 1".into(), "Picture 2".into()],
                    clearing: Clearing::No,
                },
            )],
            seq,
            version: 0,
        })
    }

    /// #552: the page doesn't go on showing pictures that are being cleared.
    #[test]
    fn a_clearing_drops_what_was_sent_there() {
        let mut s = PictureState::default();
        let load = s.begin_load("d", "screen", "a.png").unwrap();
        s.loaded(load, Ok(vec![[1, 2, 3]; 2]), 2, 1);
        s.sending(1);
        let mut state = reply(1, Status::Ok);
        s.observe(&state);
        let sent = |s: &PictureState| s.sent("d", "screen", 0).size().width;
        assert!(sent(&s) == 2 && s.view().done && !s.cooling());
        let Update::Device(d) = &mut state else {
            unreachable!()
        };
        let Kind::Picture { clearing, .. } = &mut d.controls[0].kind else {
            unreachable!()
        };
        *clearing = Clearing::Running;
        let before = s.generation;
        let Update::Device(d) = state else {
            unreachable!()
        };
        // idle work comes as `Pushed`, twice a second: only the first one changes anything
        for _ in 0..2 {
            s.observe(&Update::Pushed(d.clone()));
            assert_eq!(s.generation, before + 1);
        }
        assert!(sent(&s) == 0 && !s.view().done && s.view().loaded);
        assert!(s.cooling(), "asks again soon after its end");
    }

    /// #499: the AK820's key colours start the screen's cooldown too, with no picture sent.
    #[test]
    fn any_write_that_leaves_the_screen_disabled_starts_the_cooldown_poll() {
        let mut s = PictureState::default();
        let mut after = reply(1, Status::Ok);
        s.observe(&after);
        assert!(!s.cooling(), "the screen takes a picture");
        let Update::Device(d) = &mut after else {
            unreachable!()
        };
        d.controls[0].enabled = false;
        s.observe(&after);
        assert!(s.cooling());
    }

    /// An animation goes out in idle time, for longer than the poll lasts after the write that
    /// started it. The screen cools down after its last page.
    #[test]
    fn a_running_animation_keeps_the_cooldown_poll_for_its_end() {
        let pushed = |progress| {
            let Update::Device(mut d) = reply(1, Status::Ok) else {
                unreachable!()
            };
            d.controls[0].enabled = false;
            let kind = Kind::Animation {
                width: 2,
                height: 1,
                max_frames: 25,
                frame_time: std::time::Duration::from_secs(12),
                progress,
                note: String::new(),
            };
            d.controls
                .push(Control::new("animation", "Animation", kind));
            Update::Pushed(d)
        };
        // nothing uploads: disabled for another reason, which no poll changes
        let mut s = PictureState::default();
        s.observe(&pushed(None));
        assert!(!s.cooling(), "a push alone keeps the poll going");
        // the upload's start is over 30 s ago, its last page isn't
        s.disabled = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(31));
        assert!(!s.cooling());
        s.observe(&pushed(Some((585, 586, 2))));
        s.observe(&pushed(None));
        assert!(
            s.cooling(),
            "only the 30 s refresh would find the screen free"
        );
    }

    #[test]
    fn an_upload_goes_to_the_chosen_slot_and_settles_on_its_reply() {
        let mut s = PictureState::default();
        let n = s.begin_load("d", "screen", "p.png").unwrap();
        s.loaded(n, Ok(vec![[1, 2, 3], [4, 5, 6]]), 2, 1);
        s.choose("d", "screen", 1);
        assert_eq!(s.chosen("d", "other"), 0, "each control has its own choice");
        assert!(
            s.upload("other", "screen").is_none(),
            "another control's picture"
        );
        let (_, _, value) = s.upload("d", "screen").unwrap();
        assert_eq!(value, Value::Picture(1, vec![[1, 2, 3], [4, 5, 6]]));
        // the device model takes it as is: already the exact size
        let Update::Device(d) = reply(0, Status::Ok) else {
            unreachable!()
        };
        let kind = d.controls[0].kind.clone();
        assert!(
            model::Control::new("screen", "Screen", kind)
                .apply(&value)
                .is_ok()
        );

        s.sending(5);
        assert!(s.upload("d", "screen").is_none(), "one upload at a time");
        assert!(
            s.begin_load("d", "screen", "q.png").is_none(),
            "no load during an upload"
        );
        s.observe(&reply(4, Status::Ok)); // older
        assert!(s.view().uploading);
        s.observe(&reply(5, Status::Refused("cooling down".into())));
        let v = s.view();
        assert!(
            !v.uploading && !v.done && v.loaded,
            "a refusal keeps the picture"
        );
        assert_eq!(v.error, "");
        assert_eq!(s.sent("d", "screen", 1).size().width, 0);
        assert_eq!(s.chosen("d", "screen"), 1, "and the slot");

        s.sending(6);
        s.observe(&reply(6, Status::Ok));
        let v = s.view();
        assert!(v.done && v.slot == 1);
        assert_eq!(s.sent("d", "screen", 1).size().width, 2);

        // one that breaks off may have overwritten a part of it (#796)
        s.sending(7);
        s.observe(&reply(7, Status::Disconnected));
        let v = s.view();
        assert!(!v.uploading && !v.done && v.loaded);
        let told = "The upload to Picture 2 broke off";
        assert!(v.error.starts_with(told), "{}", v.error);
        assert_eq!(s.sent("d", "screen", 1).size().width, 0);
        // the warning belongs to its slot, until an upload there has gone through (#847)
        let n = s.begin_load("d", "screen", "q.png").unwrap();
        s.loaded(n, Ok(vec![[1, 2, 3], [4, 5, 6]]), 2, 1);
        assert!(s.view().error.starts_with(told), "after a load");
        s.choose("d", "screen", 0);
        assert_eq!(s.view().error, "", "another slot");
        s.sending(8);
        s.observe(&reply(8, Status::Ok));
        assert_eq!(s.view().error, "");
        s.choose("d", "screen", 1);
        assert!(s.view().error.starts_with(told), "after another slot's");
        s.sending(9);
        assert_eq!(s.view().error, "", "while it's sent again");
        s.observe(&reply(9, Status::Refused("cooling down".into())));
        assert!(s.view().error.starts_with(told), "after a refusal");
        s.sending(10);
        s.observe(&reply(10, Status::Ok));
        assert_eq!(s.view().error, "");
        assert!(s.view().done);
    }
}
