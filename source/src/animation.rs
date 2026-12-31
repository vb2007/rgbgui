//! The animation picker's state in the glue (#319): the GIF read for an upload, already scaled
//! and thinned out to what the screen takes, so the preview plays what is sent. The upload's
//! progress and its end come from the device, in the control itself.

use crate::AnimationEdit;
use crate::picture::{fit, image, regular_file};
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, ImageDecoder, Limits};
use rgbgui::model::{Rgb, Value};
use rgbgui::worker::Update;
use slint::{ModelRc, VecModel};
use std::fs::File;
use std::io::BufReader;
use std::time::Duration;

/// Bounds on what is decoded: a small file can claim any size and any number of frames. At
/// 128 × 128, a thousand scaled frames are 49 MB.
const MAX_SIDE: u32 = 2048;
const MAX_ALLOC: u64 = 128 << 20;
const MAX_SOURCE: usize = 1000;

#[derive(Clone, Debug, PartialEq)]
pub struct Gif {
    /// At most `max` frames, scaled to `size`.
    pub frames: Vec<Vec<Rgb>>,
    pub size: (usize, usize),
    /// From one of them to the next, in ms.
    pub delay: u8,
    /// How many the file has.
    pub total: usize,
    /// The delay can't be as long as the file asks.
    pub faster: bool,
    /// Some frames show at least twice as long as others in the file; here all show equally long.
    pub uneven: bool,
}

/// The GIF at `path` as at most `max` frames of `w` × `h` pixels, or a message saying why not.
/// A longer one is thinned out evenly, each frame kept standing for the ones dropped after it.
pub fn load(path: &str, (w, h): (usize, usize), max: usize) -> Result<Gif, String> {
    let path = path.trim();
    let file =
        File::open(regular_file(path)?).map_err(|e| format!("Couldn't open {path}: {e}."))?;
    let no = |e: image::ImageError| {
        format!(
            "Couldn't read {path}: it isn't a GIF, is damaged, or is larger than {MAX_SIDE} × {MAX_SIDE} pixels ({e})."
        )
    };
    let mut decoder = GifDecoder::new(BufReader::new(file)).map_err(no)?;
    let mut limits = Limits::default();
    (limits.max_image_width, limits.max_image_height) = (Some(MAX_SIDE), Some(MAX_SIDE));
    limits.max_alloc = Some(MAX_ALLOC);
    decoder.set_limits(limits).map_err(no)?;
    if decoder.dimensions().0 == 0 || decoder.dimensions().1 == 0 {
        return Err(format!("{path} has no pixels."));
    }
    let (mut frames, mut length) = (Vec::new(), 0);
    let (mut shortest, mut longest) = (u32::MAX, 0);
    for frame in decoder.into_frames() {
        let frame = frame.map_err(no)?;
        if frames.len() == MAX_SOURCE {
            return Err(format!("{path} has more than {MAX_SOURCE} frames."));
        }
        let (num, den) = frame.delay().numer_denom_ms();
        let ms = num / den.max(1);
        // as browsers do: 10 ms or less means the file doesn't say
        let ms = if ms <= 10 { 100 } else { ms };
        length += u64::from(ms);
        (shortest, longest) = (shortest.min(ms), longest.max(ms));
        let picture = frame.buffer();
        let (sw, sh) = (picture.width() as usize, picture.height() as usize);
        frames.push(fit(picture.as_raw(), sw, sh, w, h));
    }
    let total = frames.len();
    match total {
        0 => return Err(format!("{path} has no frames.")),
        1 => {
            return Err(format!(
                "{path} has only one frame. Upload it as a stored picture instead."
            ));
        }
        _ => {}
    }
    let kept = total.min(max);
    let mut i = 0;
    let mut next = 0;
    frames.retain(|_| {
        let keep = i == next * total / kept;
        next += usize::from(keep);
        i += 1;
        keep
    });
    let delay = (length + kept as u64 / 2) / kept as u64;
    Ok(Gif {
        frames,
        size: (w, h),
        delay: delay.clamp(1, 255) as u8,
        total,
        faster: delay > 255,
        uneven: longest / 2 >= shortest,
    })
}

/// "about 24 seconds", "about 5 minutes".
pub fn about(time: Duration) -> String {
    let secs = time.as_secs_f32().round() as u64;
    match (secs, (secs + 30) / 60) {
        (0..=1, _) => "about 1 second".into(),
        (2..=59, _) => format!("about {secs} seconds"),
        (_, 1) => "about 1 minute".into(),
        (_, m) => format!("about {m} minutes"),
    }
}

/// What the control says while uploading: "Frame 3 of 25, about 4 minutes left".
pub fn progress(sent: usize, all: usize, frame_time: Duration, frames: usize) -> String {
    let left = frame_time * frames as u32 * (all - sent) as u32 / all.max(1) as u32;
    let frame = (sent * frames / all.max(1) + 1).min(frames);
    format!("Frame {frame} of {frames}, {} left", about(left))
}

#[derive(Default)]
pub struct AnimationState {
    device: String,
    control: String,
    path: String,
    gif: Option<Gif>,
    /// What one frame takes to send.
    frame_time: Duration,
    error: String,
    /// The number of the load in progress, and loads started so far.
    loading: Option<u64>,
    loads: u64,
    /// The upload's command number, until its device answers: it has then begun or was refused.
    starting: Option<u64>,
}

impl AnimationState {
    /// Starts loading `path` for a control: the number to hand `loaded` with the result, or
    /// None while another load runs.
    pub fn begin_load(&mut self, device: &str, control: &str, path: &str) -> Option<u64> {
        if self.loading.is_some() || self.starting.is_some() {
            return None;
        }
        *self = Self {
            device: device.into(),
            control: control.into(),
            path: path.into(),
            loads: self.loads + 1,
            loading: Some(self.loads + 1),
            ..Self::default()
        };
        self.loading
    }

    pub fn loaded(&mut self, load: u64, result: Result<Gif, String>, frame_time: Duration) {
        if self.loading != Some(load) {
            return;
        }
        self.loading = None;
        self.frame_time = frame_time;
        match result {
            Ok(gif) => self.gif = Some(gif),
            Err(e) => self.error = e,
        }
    }

    /// What uploading sends, unless nothing is loaded for that control or it's on its way.
    pub fn upload(&self, device: &str, control: &str) -> Option<Value> {
        let gif = self.gif.as_ref()?;
        (self.device == device && self.control == control && self.starting.is_none())
            .then(|| Value::Animation(gif.frames.clone(), gif.delay))
    }

    /// The upload went out as command `seq`.
    pub fn sending(&mut self, seq: u64) {
        self.starting = Some(seq);
    }

    /// The device answered the upload (true): from then on the control itself says how it goes.
    pub fn observe(&mut self, update: &Update) -> bool {
        if let Update::Device(d) = update
            && d.id == self.device
            && self.starting.is_some_and(|seq| d.seq >= seq)
        {
            self.starting = None;
            return true;
        }
        false
    }

    pub fn view(&self) -> AnimationEdit {
        let mut view = AnimationEdit {
            device: self.device.as_str().into(),
            control: self.control.as_str().into(),
            path: self.path.as_str().into(),
            error: self.error.as_str().into(),
            loading: self.loading.is_some(),
            starting: self.starting.is_some(),
            ..Default::default()
        };
        if let Some(gif) = &self.gif {
            let (w, h) = gif.size;
            let pictures: Vec<_> = gif.frames.iter().map(|f| image(f, w, h)).collect();
            view.count = pictures.len() as i32;
            view.time = about(self.frame_time * pictures.len() as u32).into();
            view.facts = facts(gif).into();
            view.frames = ModelRc::new(VecModel::from(pictures));
            view.delay = i64::from(gif.delay);
        }
        view
    }
}

/// "All 12 frames are used.", and what thinning out changed.
fn facts(gif: &Gif) -> String {
    let (kept, total) = (gif.frames.len(), gif.total);
    let mut text = match kept == total {
        true => format!("All {total} frames are used."),
        false => format!("{kept} of its {total} frames are used, spread evenly."),
    };
    if gif.faster {
        text += " It will play faster than the file.";
    }
    if gif.uneven {
        text += " Each frame shows equally long, unlike in the file.";
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::gif::GifEncoder;
    use image::{Delay, Frame, Rgba, RgbaImage};

    /// A scratch file, removed when dropped.
    struct Temp(std::path::PathBuf);
    impl Temp {
        fn new(bytes: &[u8]) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static N: AtomicUsize = AtomicUsize::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("rgbgui-{}-{n}.gif", std::process::id()));
            std::fs::write(&path, bytes).unwrap();
            Self(path)
        }
        fn load(&self) -> Result<Gif, String> {
            load(self.0.to_str().unwrap(), (4, 4), 25)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// `n` plain frames of 8 × 8, grey level = the frame's number, `ms` each.
    fn gif(n: usize, ms: u32) -> Vec<u8> {
        timed(&vec![ms; n])
    }
    fn timed(times: &[u32]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = GifEncoder::new(&mut bytes);
        for (i, &ms) in times.iter().enumerate() {
            let v = i as u8;
            let picture = RgbaImage::from_pixel(8, 8, Rgba([v, v, v, 255]));
            let delay = Delay::from_numer_denom_ms(ms, 1);
            let frame = Frame::from_parts(picture, 0, 0, delay);
            encoder.encode_frame(frame).unwrap();
        }
        drop(encoder);
        bytes
    }

    #[test]
    fn a_short_gif_is_used_whole() {
        let g = Temp::new(&gif(3, 120)).load().unwrap();
        assert_eq!(
            (g.frames.len(), g.total, g.delay, g.faster),
            (3, 3, 120, false)
        );
        assert_eq!(g.frames[2], vec![[2; 3]; 16]);
        assert_eq!(facts(&g), "All 3 frames are used.");
    }

    #[test]
    fn a_pause_on_one_frame_is_lost_and_said() {
        let g = Temp::new(&timed(&[2000, 50, 50, 50])).load().unwrap();
        assert!(facts(&g).ends_with("Each frame shows equally long, unlike in the file."));
        // rounding to hundredths of a second doesn't count
        let g = Temp::new(&timed(&[30, 40, 30, 40])).load().unwrap();
        assert_eq!(facts(&g), "All 4 frames are used.");
    }

    #[test]
    fn a_long_gif_is_thinned_out_evenly_and_keeps_its_speed() {
        let g = Temp::new(&gif(100, 40)).load().unwrap();
        let kept: Vec<u8> = g.frames.iter().map(|f| f[0][0]).collect();
        assert_eq!(kept, (0..25).map(|i| i * 4).collect::<Vec<u8>>());
        assert_eq!((g.delay, g.faster), (160, false), "4 s, as in the file");
        assert_eq!(facts(&g), "25 of its 100 frames are used, spread evenly.");
        // not a multiple: still 25, the first one kept, none twice
        let g = Temp::new(&gif(26, 40)).load().unwrap();
        let kept: Vec<u8> = g.frames.iter().map(|f| f[0][0]).collect();
        assert!(kept.len() == 25 && kept[0] == 0 && kept.windows(2).all(|w| w[0] < w[1]));
        // 10 s in 25 frames would need 400 ms each
        let g = Temp::new(&gif(100, 100)).load().unwrap();
        assert_eq!((g.delay, g.faster), (255, true));
        assert!(facts(&g).ends_with("It will play faster than the file."));
        // no delay given: 100 ms, as browsers do
        assert_eq!(Temp::new(&gif(2, 0)).load().unwrap().delay, 100);
    }

    /// The GIF of the first test on the board gives exactly the two frames whose reports were
    /// checked (`two_colours` in the driver's tests).
    #[test]
    fn plain_colours_come_out_exact() {
        let mut bytes = Vec::new();
        let mut encoder = GifEncoder::new(&mut bytes);
        for c in [[255, 0, 0, 255], [0, 0, 255, 255]] {
            let picture = RgbaImage::from_pixel(128, 128, Rgba(c));
            let delay = Delay::from_numer_denom_ms(250, 1);
            let frame = Frame::from_parts(picture, 0, 0, delay);
            encoder.encode_frame(frame).unwrap();
        }
        drop(encoder);
        let file = Temp::new(&bytes);
        let g = load(file.0.to_str().unwrap(), (128, 128), 25).unwrap();
        let plain = |c| vec![c; 128 * 128];
        assert_eq!(g.frames, [plain([255, 0, 0]), plain([0, 0, 255])]);
        assert_eq!(g.delay, 250);
    }

    #[test]
    fn one_frame_is_a_stored_picture() {
        let file = Temp::new(&gif(1, 100));
        assert!(file.load().unwrap_err().contains("only one frame"));
        let path = file.0.to_str().unwrap();
        assert_eq!(crate::picture::load(path, 4, 4).unwrap(), vec![[0; 3]; 16]);
    }

    /// Damaged and hostile files: a message, never a panic, and nothing decoded past the limits.
    #[test]
    fn bad_files_say_so() {
        let whole = gif(3, 100);
        let e = |bytes: &[u8]| Temp::new(bytes).load().unwrap_err();
        for bytes in [&b""[..], b"GIF89a", b"not a gif at all", &whole[..20]] {
            assert!(e(bytes).contains("isn't a GIF, is damaged"), "{}", e(bytes));
        }
        // a header and the end, no frame between
        let mut none = whole[..13].to_vec();
        none[10] = 0; // no global colour table
        none.push(0x3B);
        e(&none);
        // a header claiming 65535 × 65535, and one of 0 × 0
        let mut huge = whole.clone();
        huge[6..10].copy_from_slice(&[0xFF; 4]);
        assert!(e(&huge).contains("larger than 2048 × 2048"), "{}", e(&huge));
        let mut empty = whole.clone();
        empty[6..10].copy_from_slice(&[0; 4]);
        e(&empty);
        assert!(e(&gif(MAX_SOURCE + 1, 20)).contains("more than 1000 frames"));
        // every cut and every flipped byte: a result or a message, whichever it is
        for i in 0..whole.len() {
            let _ = Temp::new(&whole[..i]).load();
            let mut flipped = whole.clone();
            flipped[i] ^= 0xFF;
            let _ = Temp::new(&flipped).load();
        }
        let e = load("/dev/zero", (4, 4), 25).unwrap_err();
        assert!(e.contains("isn't a picture file"), "{e}");
    }

    /// Cut anywhere before its last frame is complete, a GIF never counts as whole.
    #[test]
    fn a_gif_cut_short_is_never_uploaded_as_if_whole() {
        let whole = gif(3, 100);
        for i in 0..whole.len() - 1 {
            if let Ok(g) = Temp::new(&whole[..i]).load() {
                assert_eq!(g.total, 3, "cut to {i} of {} bytes", whole.len());
            }
        }
    }

    #[test]
    fn times_read_as_people_say_them() {
        let s = |n| about(Duration::from_millis(n));
        assert_eq!(s(200), "about 1 second");
        assert_eq!(s(23_440), "about 23 seconds");
        assert_eq!(s(59_600), "about 1 minute");
        assert_eq!(s(293_000), "about 5 minutes");
        let p = |sent| progress(sent, 1172, Duration::from_millis(11_720), 2);
        assert_eq!(p(0), "Frame 1 of 2, about 23 seconds left");
        assert_eq!(p(586), "Frame 2 of 2, about 12 seconds left");
        assert_eq!(p(1171), "Frame 2 of 2, about 1 second left");
    }

    #[test]
    fn one_load_and_one_upload_at_a_time() {
        let mut s = AnimationState::default();
        let load = s.begin_load("d", "a", "x.gif").unwrap();
        assert!(s.begin_load("d", "a", "y.gif").is_none(), "two at once");
        assert!(s.upload("d", "a").is_none(), "nothing loaded yet");
        s.loaded(load, Err("no".into()), Duration::ZERO);
        assert_eq!(s.view().error, "no");
        let load = s.begin_load("d", "a", "x.gif").unwrap();
        let g = Temp::new(&gif(2, 100)).load();
        s.loaded(load - 1, g.clone(), Duration::ZERO);
        assert_eq!(s.view().count, 0, "a stale load landed");
        s.loaded(load, g, Duration::from_secs(12));
        let v = s.view();
        assert_eq!((v.count, v.delay, &*v.time), (2, 100, "about 24 seconds"));
        assert!(s.upload("d", "other").is_none());
        assert!(matches!(s.upload("d", "a"), Some(Value::Animation(f, 100)) if f.len() == 2));
        s.sending(7);
        assert!(s.upload("d", "a").is_none(), "sent twice");
        let reply = |seq| {
            Update::Device(rgbgui::worker::DeviceState {
                id: "d".into(),
                name: "D".into(),
                kind: rgbgui::model::DeviceKind::Keyboard,
                status: rgbgui::worker::Status::Ok,
                unsent: false,
                controls: vec![],
                seq,
                unsaved: None,
                version: 0,
            })
        };
        assert!(!s.observe(&reply(6)) && s.observe(&reply(7)));
        assert!(s.upload("d", "a").is_some());
    }
}
