//! The screen picture picker's state in the glue: the picture staged for upload, already
//! scaled to the control's exact size (the preview shows those very pixels), the upload in
//! flight, and the pictures sent this session, since a screen can't report what it stores.

use crate::PictureEdit;
use rgbgui::model::{Rgb, Value};
use rgbgui::worker::{Status, Update};
use slint::{Image, Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};
use std::collections::HashMap;
use std::path::Path;

/// `src` (`sw` × `sh`, row-major RGBA) as `w` × `h` pixels: centre-cropped to the target's
/// shape, each target pixel the average of the source pixels it covers, alpha over black.
pub fn fit(src: &[Rgba8Pixel], sw: usize, sh: usize, w: usize, h: usize) -> Vec<Rgb> {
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
                for p in &src[(y0 + y) * sw + x0 + xa..(y0 + y) * sw + x0 + xb] {
                    let a = u64::from(p.a);
                    sum[0] += u64::from(p.r) * a;
                    sum[1] += u64::from(p.g) * a;
                    sum[2] += u64::from(p.b) * a;
                }
            }
            let n = ((yb - ya) * (xb - xa) * 255) as u64;
            out.push(sum.map(|s| ((s + n / 2) / n) as u8));
        }
    }
    out
}

/// The picture at `path` as `w` × `h` pixels (see `fit`), or a message saying why not.
pub fn load(path: &str, w: usize, h: usize) -> Result<Vec<Rgb>, String> {
    let no = || format!("Couldn't read {path} as a PNG or JPEG picture.");
    let image = Image::load_from_path(Path::new(path.trim())).map_err(|_| no())?;
    let buf = image.to_rgba8().ok_or_else(no)?;
    let (sw, sh) = (buf.width() as usize, buf.height() as usize);
    if sw == 0 || sh == 0 || w == 0 || h == 0 {
        return Err(no());
    }
    Ok(fit(buf.as_slice(), sw, sh, w, h))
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
    /// Bumped on each new sent picture, so the UI asks for previews again.
    pub generation: i32,
}

impl PictureState {
    /// Loads `path` for a control whose pictures are `w` × `h`. A failed load keeps the path,
    /// so it can be corrected, and drops any earlier picture, so nothing stale is uploaded.
    pub fn load(&mut self, device: &str, control: &str, path: &str, w: usize, h: usize) {
        if self.staged.as_ref().is_some_and(|s| s.uploading.is_some()) {
            return;
        }
        let loaded = load(path, w, h);
        self.staged = Some(Staged {
            device: device.into(),
            control: control.into(),
            path: path.into(),
            error: loaded.as_ref().err().cloned().unwrap_or_default(),
            picture: loaded.ok().map(|p| (p, w, h)),
            uploading: None,
            done: None,
        });
    }

    /// What uploading to `slot` sends: (device, control, value), unless there's no picture
    /// for that control or an upload is in flight.
    pub fn upload(
        &self,
        device: &str,
        control: &str,
        slot: usize,
    ) -> Option<(String, String, Value)> {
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

    /// The upload to `slot` went out as command `seq`.
    pub fn sending(&mut self, slot: usize, seq: u64) {
        if let Some(s) = &mut self.staged {
            (s.uploading, s.done) = (Some((slot, seq)), None);
        }
    }

    /// Settles an upload once its device's reply has come: on success the slot's preview is
    /// recorded; on a refusal the banner says why and the picture stays staged.
    pub fn observe(&mut self, update: &Update) {
        let Update::Device(d) = update else { return };
        let Some(s) = &mut self.staged else { return };
        let Some((slot, seq)) = s.uploading else {
            return;
        };
        if s.device != d.id || d.seq < seq {
            return;
        }
        s.uploading = None;
        if d.status == Status::Ok {
            s.done = Some(slot);
            if let Some((pixels, w, h)) = &s.picture {
                let key = (s.device.clone(), s.control.clone(), slot);
                self.sent.insert(key, (pixels.clone(), *w, *h));
                self.generation += 1;
            }
        }
    }

    pub fn view(&self) -> PictureEdit {
        let Some(s) = &self.staged else {
            return PictureEdit::default();
        };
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
            error: s.error.as_str().into(),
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
    use rgbgui::model::{self, Control, DeviceKind, Kind};
    use rgbgui::worker::DeviceState;

    fn px(r: u8, g: u8, b: u8, a: u8) -> Rgba8Pixel {
        Rgba8Pixel { r, g, b, a }
    }

    #[test]
    fn fit_crops_to_the_centre_and_averages() {
        // 4 × 2 → 1 × 1: the centre 2 × 2 (columns 1 and 2), red and blue averaged
        let (r, b, k) = (px(255, 0, 0, 255), px(0, 0, 255, 255), px(0, 255, 0, 255));
        let src = [k, r, b, k, k, r, b, k];
        assert_eq!(fit(&src, 4, 2, 1, 1), vec![[128, 0, 128]]);
        // 2 × 1 → 2 × 1 is unchanged
        assert_eq!(fit(&src[1..3], 2, 1, 2, 1), vec![[255, 0, 0], [0, 0, 255]]);
    }

    #[test]
    fn fit_upscales_and_puts_alpha_over_black() {
        // 1 × 1 half-transparent white → 3 × 2, every pixel mid grey
        assert_eq!(
            fit(&[px(255, 255, 255, 128)], 1, 1, 3, 2),
            vec![[128; 3]; 6]
        );
    }

    #[test]
    fn a_png_loads_at_the_exact_size() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../docs/screenshots/about.png");
        assert_eq!(load(path, 128, 64).unwrap().len(), 128 * 64);
    }

    #[test]
    fn a_bad_file_says_so_and_stages_nothing_to_upload() {
        let mut s = PictureState::default();
        s.load("d", "screen", "/no/such/file.png", 4, 4);
        let v = s.view();
        assert!(!v.loaded && v.error.contains("/no/such/file.png"));
        assert!(s.upload("d", "screen", 0).is_none());
    }

    fn reply(seq: u64, status: Status) -> Update {
        Update::Device(DeviceState {
            id: "d".into(),
            name: "D".into(),
            kind: DeviceKind::Keyboard,
            status,
            controls: vec![Control::new(
                "screen",
                "Screen",
                Kind::Picture {
                    width: 2,
                    height: 1,
                    slots: vec!["Picture 1".into(), "Picture 2".into()],
                },
            )],
            seq,
        })
    }

    #[test]
    fn an_upload_settles_on_its_reply_and_records_the_slot() {
        let mut s = PictureState {
            staged: Some(Staged {
                device: "d".into(),
                control: "screen".into(),
                path: "p.png".into(),
                picture: Some((vec![[1, 2, 3], [4, 5, 6]], 2, 1)),
                error: String::new(),
                uploading: None,
                done: None,
            }),
            ..Default::default()
        };
        assert!(
            s.upload("other", "screen", 1).is_none(),
            "another control's picture"
        );
        let (_, _, value) = s.upload("d", "screen", 1).unwrap();
        assert_eq!(value, Value::Picture(1, vec![[1, 2, 3], [4, 5, 6]]));
        // the device model takes it as is: already the exact size
        let Update::Device(d) = reply(0, Status::Ok) else {
            unreachable!()
        };
        assert!(
            model::Control::new("screen", "Screen", d.controls[0].kind.clone())
                .apply(&value)
                .is_ok()
        );

        s.sending(1, 5);
        assert!(s.upload("d", "screen", 1).is_none(), "one upload at a time");
        s.observe(&reply(4, Status::Ok)); // older
        assert!(s.view().uploading);
        s.observe(&reply(5, Status::Error("cooling down".into())));
        let v = s.view();
        assert!(
            !v.uploading && !v.done && v.loaded,
            "a refusal keeps the picture"
        );
        assert_eq!(s.sent("d", "screen", 1).size().width, 0);

        s.sending(1, 6);
        s.observe(&reply(6, Status::Ok));
        let v = s.view();
        assert!(v.done && v.slot == 1);
        assert_eq!(s.sent("d", "screen", 1).size().width, 2);
        assert_eq!(s.generation, 1);
    }
}
