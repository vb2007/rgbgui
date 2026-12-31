//! The G733's equalizer, done on this PC (#311): the headset refuses equalizer writes (#37).
//!
//! While it's on, a child process (`crate::filter`) runs PipeWire's own filter-chain in front of
//! the headset's output. WirePlumber's smart filters put it there and take it out again, so the
//! default output and every volume stay as they are, and without the filter apps play straight
//! to the headset. Smart filters need WirePlumber 0.5.
//!
//! The filter is checked at the page's timed refresh, on a thread of its own ([`Checker::check`]).
//! Every PipeWire tool is called with a deadline, and never through a shell.

use crate::config;
use crate::filter::{self, Filter, TRIES};
use crate::model::{Control, Device, DeviceKind, Kind, Value, Watcher, apply, refusal};
use serde_json::Value as Json;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ID: &str = "sound:046d:0afe";
const USB_ID: &str = "046d:0afe";
/// How ALSA names the headset's card. WirePlumber copies it to the output's node and compares
/// it whole (read on the live node, 2026-12-24).
const COMPONENTS: &str = "USB046d:0afe";
const NODE: &str = "rgbgui_g733_eq";
const NODE_OUT: &str = "rgbgui_g733_eq_out";

/// A PipeWire tool answers within milliseconds.
const LIMIT: Duration = Duration::from_secs(2);
/// A new filter has its node and links well within this.
const SETTLE: Duration = Duration::from_secs(2);
/// Shorter than the 30 s refresh, longer than any burst of reads after changes.
const CHECK_EVERY: Duration = Duration::from_secs(20);

pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    // never in tests: it would start a filter in the user's sound session
    if cfg!(test) {
        return Ok(Vec::new());
    }
    let eq = Eq::load();
    if !eq.on && !card_present(Path::new("/proc/asound")) {
        return Ok(Vec::new());
    }
    Ok(vec![Box::new(Sound::new(eq, Tools::system()?))])
}

/// Whether the headset's receiver has its sound card here.
fn card_present(asound: &Path) -> bool {
    fs::read_dir(asound).is_ok_and(|cards| {
        cards
            .flatten()
            .any(|c| fs::read_to_string(c.path().join("usbid")).is_ok_and(|id| id.trim() == USB_ID))
    })
}

/// What the user picked.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Eq {
    pub on: bool,
    /// Index in [`PRESETS`].
    pub preset: usize,
    /// dB, 0 to [`MAX_BASS`].
    pub bass: f32,
}

pub const MAX_BASS: f32 = 6.0;

/// Gains in dB for the bands below the bass boost: low, low-mid, presence, treble.
const PRESETS: [(&str, [f32; 4]); 4] = [
    ("Flat", [0.0, 0.0, 0.0, 0.0]),
    ("Warm", [3.0, 1.0, -1.0, -3.0]),
    ("Bright", [-1.0, 0.0, 2.0, 4.0]),
    ("Voice", [-4.0, -2.0, 4.0, 1.0]),
];

impl Eq {
    fn load() -> Self {
        Self::from_settings(&config::load_in(config::SOUND, ID))
    }

    /// Anything missing or out of range is the default.
    fn from_settings(s: &config::Settings) -> Self {
        let get = |k: &str| s.get(k).map(String::as_str);
        let bass = get("bass").and_then(|b| b.parse().ok());
        Self {
            on: get("equalizer") == Some("on"),
            preset: get("preset")
                .and_then(|p| PRESETS.iter().position(|(name, _)| *name == p))
                .unwrap_or(0),
            bass: bass.filter(|b| (0.0..=MAX_BASS).contains(b)).unwrap_or(0.0),
        }
    }

    fn settings(&self) -> config::Settings {
        [
            ("equalizer", if self.on { "on" } else { "off" }.to_string()),
            ("preset", PRESETS[self.preset].0.to_string()),
            ("bass", self.bass.to_string()),
        ]
        .map(|(k, v)| (k.to_string(), v))
        .into()
    }

    fn bands(&self) -> [Band; 5] {
        let [low, mid, presence, treble] = PRESETS[self.preset].1;
        [
            Band::new("bass", "bq_lowshelf", 100.0, 0.707, self.bass),
            Band::new("low", "bq_lowshelf", 250.0, 0.707, low),
            Band::new("mid", "bq_peaking", 400.0, 1.0, mid),
            Band::new("presence", "bq_peaking", 2500.0, 0.8, presence),
            Band::new("treble", "bq_highshelf", 6000.0, 0.707, treble),
        ]
    }

    /// The level before the bands, so that no input can clip: one over the sum of the curve's
    /// absolute impulse response, which is the highest peak a full-scale input can reach. The
    /// curve's highest point isn't enough: a square wave still went 0.5 dB over with it.
    fn level(&self) -> f64 {
        let bands = self.bands();
        let worst = [44100.0, 48000.0, 96000.0]
            .map(|rate| impulse(&bands, rate).iter().map(|v| v.abs()).sum::<f64>())
            .into_iter()
            .fold(1.0, f64::max);
        // PipeWire computes in 32-bit floats: a square wave went 0.0002 over the exact bound
        if worst > 1.0 { 0.998 / worst } else { 1.0 }
    }

    /// Everything that can change while the filter runs, for `pw-cli set-param`.
    fn params(&self) -> String {
        let gains = self
            .bands()
            .map(|b| format!(" \"{}:Gain\" {:.2}", b.name, b.gain));
        format!(
            "{{ params = [ \"level:Mult\" {:.5}{} ] }}",
            self.level(),
            gains.concat()
        )
    }

    /// The child's whole configuration. It holds only our own constants and numbers.
    fn config(&self) -> String {
        let bands = self.bands();
        let mut nodes = format!(
            "{{ type = builtin name = level label = linear control = {{ \"Mult\" = {:.5} \"Add\" = 0.0 }} }}\n",
            self.level()
        );
        let mut links = String::new();
        let mut last = "level";
        for b in &bands {
            nodes += &format!(
                "{{ type = builtin name = {} label = {} control = {{ \"Freq\" = {:.1} \"Q\" = {:.3} \"Gain\" = {:.2} }} }}\n",
                b.name, b.label, b.freq, b.q, b.gain
            );
            links += &format!("{{ output = \"{last}:Out\" input = \"{}:In\" }}\n", b.name);
            last = b.name;
        }
        // priority.session: WirePlumber before 0.5.16 could pick a smart filter as the default
        // output; the lowest priority keeps it out.
        // dont-fallback and linger: without the headset the filter waits, and never plays to
        // another output.
        format!(
            r#"context.properties = {{ log.level = 1 }}
context.spa-libs = {{
  audio.convert.* = audioconvert/libspa-audioconvert
  support.* = support/libspa-support
}}
context.modules = [
  {{ name = libpipewire-module-rt args = {{ }} flags = [ ifexists nofail ] }}
  {{ name = libpipewire-module-protocol-native }}
  {{ name = libpipewire-module-client-node }}
  {{ name = libpipewire-module-adapter }}
  {{ name = libpipewire-module-filter-chain args = {{
    node.description = "G733 equalizer (RGB GUI)"
    media.name = "G733 equalizer (RGB GUI)"
    filter.graph = {{
      nodes = [
{nodes}      ]
      links = [
{links}      ]
    }}
    audio.channels = 2
    audio.position = [ FL FR ]
    capture.props = {{
      node.name = "{NODE}"
      media.class = Audio/Sink
      priority.session = 1
      filter.smart = true
      filter.smart.name = "{NODE}"
      filter.smart.target = {{ "alsa.components" = "{COMPONENTS}" "media.class" = "Audio/Sink" }}
      state.restore-props = false
    }}
    playback.props = {{
      node.name = "{NODE_OUT}"
      node.passive = true
      node.dont-fallback = true
      node.linger = true
      state.restore-props = false
      state.restore-target = false
    }}
  }} }}
]
"#
        )
    }
}

/// One of PipeWire's builtin biquads.
struct Band {
    name: &'static str,
    label: &'static str,
    freq: f64,
    q: f64,
    gain: f32,
}

impl Band {
    fn new(name: &'static str, label: &'static str, freq: f64, q: f64, gain: f32) -> Self {
        Self {
            name,
            label,
            freq,
            q,
            gain,
        }
    }

    /// Numerator and denominator, normalised, as PipeWire computes them (the Audio EQ
    /// Cookbook's formulas); `in_the_sandbox` compares the two.
    fn biquad(&self, rate: f64) -> ([f64; 3], [f64; 2]) {
        let a = 10f64.powf(f64::from(self.gain) / 40.0);
        let (sin, cos) = (std::f64::consts::TAU * self.freq / rate).sin_cos();
        let alpha = sin / (2.0 * self.q);
        let shelf = |cos: f64| {
            let s = 2.0 * a.sqrt() * alpha;
            let (up, down) = (a + 1.0, a - 1.0);
            (
                [
                    a * (up - down * cos + s),
                    2.0 * a * (down - up * cos),
                    a * (up - down * cos - s),
                ],
                [
                    up + down * cos + s,
                    -2.0 * (down + up * cos),
                    up + down * cos - s,
                ],
            )
        };
        let (b, d) = match self.label {
            "bq_lowshelf" => shelf(cos),
            // the low shelf mirrored: cos and the odd terms change sign
            "bq_highshelf" => {
                let (b, d) = shelf(-cos);
                ([b[0], -b[1], b[2]], [d[0], -d[1], d[2]])
            }
            _ => (
                [1.0 + alpha * a, -2.0 * cos, 1.0 - alpha * a],
                [1.0 + alpha / a, -2.0 * cos, 1.0 - alpha / a],
            ),
        };
        (b.map(|v| v / d[0]), [d[1] / d[0], d[2] / d[0]])
    }
}

/// The curve's impulse response: a quarter of a second, by when these bands have died away.
fn impulse(bands: &[Band], rate: f64) -> Vec<f64> {
    let mut signal = vec![0.0; (rate / 4.0) as usize];
    signal[0] = 1.0;
    for band in bands.iter().filter(|b| b.gain != 0.0) {
        let (b, a) = band.biquad(rate);
        let (mut s1, mut s2) = (0.0, 0.0);
        for v in &mut signal {
            let out = b[0] * *v + s1;
            s1 = b[1] * *v - a[0] * out + s2;
            s2 = b[2] * *v - a[1] * out;
            *v = out;
        }
    }
    signal
}

type Run = dyn Fn(&str, &[&str]) -> io::Result<String> + Send + Sync;

/// The programs it uses, and the files its child gets: tests put others here.
struct Tools {
    run: Box<Run>,
    /// The filter's program, started with `-c <config>`.
    pipewire: &'static str,
    dir: PathBuf,
}

impl Tools {
    fn system() -> io::Result<Self> {
        Ok(Self {
            run: Box::new(|program, args| filter::run(program, args, LIMIT)),
            pipewire: "pipewire",
            dir: crate::instance::runtime_dir()?.join("rgbgui"),
        })
    }

    /// Why the equalizer can't work on this system.
    fn missing(&self) -> Option<String> {
        for program in ["pipewire", "pw-cli", "pw-dump", "wireplumber"] {
            match (self.run)(program, &["--version"]) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Some(format!(
                        "it needs PipeWire and WirePlumber: {program} isn't installed"
                    ));
                }
                Ok(text) if program == "wireplumber" => {
                    let version = wireplumber_version(&text);
                    if version.is_none_or(|(major, minor)| (major, minor) < (0, 5)) {
                        let found = version
                            .map_or("an unknown version".into(), |(a, b)| format!("{a}.{b}"));
                        return Some(format!(
                            "it needs WirePlumber 0.5 or newer, and this PC has {found}"
                        ));
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn log(&self) -> PathBuf {
        self.dir.join("g733-sound.log")
    }

    /// `NotConnected` while PipeWire doesn't answer: the child would only fail.
    /// shortcut: the filter asks every 2 s for as long as PipeWire is away, wait longer each time
    /// if that ever costs anything.
    fn pipewire_answers(&self) -> io::Result<()> {
        let dump = (self.run)("pw-dump", &[]);
        dump.map(drop)
            .map_err(|e| io::Error::new(io::ErrorKind::NotConnected, e))
    }

    /// Writes the child's configuration and returns its command.
    fn command(&self, eq: &Eq) -> io::Result<Command> {
        match fs::DirBuilder::new().mode(0o700).create(&self.dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        let create = |path: &Path| {
            let _ = fs::remove_file(path);
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
        };
        let config = self.dir.join("g733-sound.conf");
        create(&config)?.write_all(eq.config().as_bytes())?;
        let mut command = Command::new(self.pipewire);
        command.arg("-c").arg(config).stderr(create(&self.log())?);
        Ok(command)
    }
}

/// "Linked with libwireplumber 0.5.21": major and minor.
fn wireplumber_version(text: &str) -> Option<(u32, u32)> {
    let version = text
        .lines()
        .rev()
        .find_map(|l| l.split("libwireplumber ").nth(1))?;
    let mut parts = version.trim().split('.').map(|p| p.parse().ok());
    Some((parts.next()??, parts.next()??))
}

/// The first error in the child's log, without its source position: the later ones only follow
/// from it. Real-time priority is optional, so its errors never explain an end.
fn first_error(log: &str) -> Option<String> {
    let line = log
        .lines()
        .find(|l| l.starts_with("[E]") && !l.contains("mod.rt"))?;
    let text = line.rsplit("()] ").next()?.trim();
    // some start with a pointer: "0x55c969d14650: could not load ..."
    let (first, rest) = text.split_once(": ").unwrap_or(("", text));
    Some(if first.starts_with("0x") { rest } else { text }.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Status {
    Starting,
    On,
    /// The headset's output isn't there.
    Waiting,
    /// WirePlumber hasn't linked it to the headset, so it does nothing.
    Unlinked,
    /// PipeWire itself doesn't answer.
    NoPipeWire,
}

/// What `pw-dump` shows about the filter.
#[derive(Debug, Default, PartialEq)]
struct Look {
    found: bool,
    /// Sound goes through it now.
    running: bool,
    /// The headset's own output is there.
    headset: bool,
    /// The filter plays into it. WirePlumber links them even while nothing plays.
    linked: bool,
}

/// None when `dump` isn't a list of objects.
fn look(dump: &str) -> Option<Look> {
    let objects: Vec<Json> = serde_json::from_str(dump).ok()?;
    let of = |kind: &'static str| {
        let is = move |o: &&Json| o["type"].as_str().is_some_and(|t| t.ends_with(kind));
        objects.iter().filter(is)
    };
    let node = |test: &dyn Fn(&Json) -> bool| of(":Node").find(|o| test(&o["info"]["props"]));
    let filter = node(&|p| p["node.name"] == NODE);
    let out = node(&|p| p["node.name"] == NODE_OUT);
    let headset = node(&|p| p["alsa.components"] == COMPONENTS && p["media.class"] == "Audio/Sink");
    Some(Look {
        found: filter.is_some(),
        running: filter.is_some_and(|f| f["info"]["state"] == "running"),
        headset: headset.is_some(),
        linked: out.zip(headset).is_some_and(|(out, headset)| {
            of(":Link").any(|l| {
                l["info"]["output-node-id"] == out["id"]
                    && l["info"]["input-node-id"] == headset["id"]
            })
        }),
    })
}

/// The CPU time of the filter's threads besides the main one: its sound thread. It runs in
/// every cycle while sound plays. None when it can't be read.
fn sound_time(pid: u32) -> Option<u64> {
    let mut total = None;
    for task in fs::read_dir(format!("/proc/{pid}/task")).ok()?.flatten() {
        if task.file_name().to_str() != Some(&pid.to_string()) {
            let stat = fs::read_to_string(task.path().join("schedstat")).ok()?;
            total = Some(total.unwrap_or(0) + stat.split(' ').next()?.parse::<u64>().ok()?);
        }
    }
    total
}

/// Shared by the page and the thread that checks the filter.
#[derive(Clone)]
struct Checker {
    /// Locked while the parameters are sent, so an old set never lands after a newer one.
    eq: Arc<Mutex<Eq>>,
    tools: Arc<Tools>,
    filter: Filter,
    status: Arc<Mutex<Status>>,
    busy: Arc<AtomicBool>,
    /// The last process whose node was there.
    known: Arc<AtomicU32>,
}

impl Checker {
    fn send_params(&self) -> io::Result<()> {
        let eq = self.eq.lock().unwrap();
        (self.tools.run)("pw-cli", &["set-param", NODE, "Props", &eq.params()]).map(drop)
    }

    /// Whether the filter works, and a new one in its place if it doesn't:
    /// - its main thread has to take the parameters (a hung one never answers `pw-cli`);
    /// - its node has to exist (after a PipeWire restart the old process lives on, useless, which
    ///   isn't its fault);
    /// - its sound thread has to use some CPU while sound plays (a hung one uses none).
    fn check(&self) -> Option<Status> {
        let Some(pid) = self.filter.pid() else {
            return self.filter.away().then_some(Status::NoPipeWire);
        };
        if let Err(e) = self.send_params()
            && e.kind() == io::ErrorKind::TimedOut
        {
            // pw-dump asks only PipeWire: when that hangs too, it isn't the filter's fault
            if (self.tools.run)("pw-dump", &[]).is_err() {
                return Some(Status::NoPipeWire);
            }
            self.filter.replace(pid, "it no longer answers");
            return Some(Status::Starting);
        }
        // two looks in a row, so a start or a stop of the sound in between can't pass for a hang
        for _ in 0..2 {
            let dump = (self.tools.run)("pw-dump", &[]);
            // it can't tell: no reason to replace anything
            let Some(look) = dump.ok().and_then(|d| look(&d)) else {
                return Some(Status::NoPipeWire);
            };
            if !look.found {
                match self.known.load(Ordering::Relaxed) == pid {
                    true => self.filter.renew(pid),
                    false => self.filter.replace(pid, "PipeWire doesn't know it"),
                }
                return Some(Status::Starting);
            }
            self.known.store(pid, Ordering::Relaxed);
            let before = sound_time(pid);
            if look.running {
                // longer than PipeWire's longest cycle (8192 samples)
                std::thread::sleep(Duration::from_millis(300));
            }
            if !look.running || before.is_none() || sound_time(pid) != before {
                return Some(match (look.headset, look.linked) {
                    (false, _) => Status::Waiting,
                    (true, false) => Status::Unlinked,
                    (true, true) => Status::On,
                });
            }
        }
        self.filter.replace(pid, "its sound stopped");
        Some(Status::Starting)
    }

    /// `check` on a thread of its own, after `wait`, and again until the filter works or has
    /// given up. The page hears of a change at once.
    fn spawn(&self, wait: Duration) {
        if self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = self.clone();
        let checking = move || {
            std::thread::sleep(wait);
            loop {
                let status = me.check();
                if let Some(status) = status
                    && std::mem::replace(&mut *me.status.lock().unwrap(), status) != status
                {
                    me.filter.tell();
                }
                let settled =
                    me.filter.pid().is_some() && !matches!(status, None | Some(Status::Starting));
                if settled || !me.filter.running() {
                    break;
                }
                std::thread::sleep(SETTLE);
            }
            me.busy.store(false, Ordering::Release);
        };
        if std::thread::Builder::new().spawn(checking).is_err() {
            self.busy.store(false, Ordering::Release);
        }
    }
}

struct Sound {
    checker: Checker,
    /// Why it can't work here; None until the first read.
    missing: Option<Option<String>>,
    checked: Option<Instant>,
}

impl Sound {
    fn new(eq: Eq, tools: Tools) -> Self {
        Self {
            checker: Checker {
                eq: Arc::new(Mutex::new(eq)),
                tools: Arc::new(tools),
                filter: Filter::default(),
                status: Arc::new(Mutex::new(Status::Starting)),
                busy: Arc::default(),
                known: Arc::default(),
            },
            missing: None,
            checked: None,
        }
    }

    fn eq(&self) -> Eq {
        *self.checker.eq.lock().unwrap()
    }

    fn start(&mut self) -> io::Result<()> {
        let (eq, tools) = (self.checker.eq.clone(), self.checker.tools.clone());
        let log = tools.log();
        *self.checker.status.lock().unwrap() = Status::Starting;
        self.checked = Some(Instant::now());
        self.checker.filter.start(
            move || {
                // before the lock, which the page needs too: a hung PipeWire takes 2 s
                tools.pipewire_answers()?;
                tools.command(&eq.lock().unwrap())
            },
            move || first_error(&fs::read_to_string(&log).ok()?),
        )?;
        self.checker.spawn(SETTLE);
        Ok(())
    }

    fn stop(&self) {
        self.checker.filter.stop();
    }

    fn page(&self) -> Vec<Control> {
        let missing = self.missing.as_ref().and_then(|m| m.as_deref());
        let error = self.checker.filter.error();
        let status = *self.checker.status.lock().unwrap();
        page(&self.eq(), status, error.as_deref(), missing)
    }
}

/// The page's controls; the mock shows the same ones.
pub fn page(eq: &Eq, status: Status, error: Option<&str>, missing: Option<&str>) -> Vec<Control> {
    let text = match (status, error) {
        _ if missing.is_some() || !eq.on => "Off: the headset plays as usual".into(),
        (_, Some(e)) => format!(
            "Stopped after {TRIES} failures: {e}. The headset plays as usual. To try again, \
             turn the equalizer off and on"
        ),
        (Status::Starting, _) => "Starting".into(),
        (Status::On, _) => "On".into(),
        (Status::Waiting, _) => "On, waiting for the headset's sound output".into(),
        (Status::Unlinked, _) => "On, but WirePlumber hasn't connected it to the headset".into(),
        (Status::NoPipeWire, _) => "PipeWire doesn't answer; trying again".into(),
    };
    vec![
        Control::new("status", "Status", Kind::Readout(text)),
        Control::new("equalizer", "Equalizer", Kind::Toggle(Some(eq.on)))
            .help(
                "Turns on the preset and the bass boost below. Makes everything up to 10 dB quieter, \
                 so that nothing distorts. If you turned the volume up, turn it down before you \
                 switch this off. Works while RGB GUI runs, also in the tray.",
            )
            .unavailable(missing),
        Control::new(
            "preset",
            "Preset",
            Kind::Choice {
                options: PRESETS.map(|(name, _)| name.to_string()).to_vec(),
                index: Some(eq.preset),
            },
        )
        .help("Warm softens the treble, Bright lifts it, and Voice brings speech forward and lowers the bass.")
        .unavailable(missing),
        Control::new(
            "bass",
            "Bass boost",
            Kind::Slider {
                value: eq.bass,
                min: 0.0,
                max: MAX_BASS,
                step: 1.0,
                unit: "dB".into(),
            },
        )
        .help("The more bass, the quieter the rest.")
        .unavailable(missing),
    ]
}

/// What `set` changes in `eq`, for a value the page's control took.
pub fn change(eq: &mut Eq, control: &str, value: &Value) {
    match (control, value) {
        ("equalizer", Value::Bool(on)) => eq.on = *on,
        ("preset", Value::Index(i)) => eq.preset = *i,
        ("bass", Value::Number(b)) => eq.bass = *b,
        _ => unreachable!("the page took {value:?} for {control}"),
    }
}

impl Device for Sound {
    fn id(&self) -> String {
        ID.into()
    }
    fn name(&self) -> String {
        "G733 sound (on this PC)".into()
    }
    fn kind(&self) -> DeviceKind {
        DeviceKind::Headset
    }
    fn has_lighting(&self) -> bool {
        false
    }

    fn controls(&mut self) -> io::Result<Vec<Control>> {
        // what was missing may be installed by now
        if self.missing != Some(None) {
            self.missing = Some(self.checker.tools.missing());
        }
        if self.eq().on && self.missing == Some(None) {
            let filter = &self.checker.filter;
            if !filter.running() && filter.error().is_none() {
                self.start()?;
            } else if self.checked.is_none_or(|t| t.elapsed() >= CHECK_EVERY) {
                self.checked = Some(Instant::now());
                self.checker.spawn(Duration::ZERO);
            }
        }
        Ok(self.page())
    }

    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        if let Some(Some(why)) = &self.missing {
            return Err(refusal(io::ErrorKind::Other, why.clone()));
        }
        apply(&mut self.page(), control, value)?;
        let (before, eq) = {
            let mut eq = self.checker.eq.lock().unwrap();
            let before = *eq;
            change(&mut eq, control, value);
            (before, *eq)
        };
        let done = match (before.on, eq.on) {
            // off and on again after it gave up comes through here too
            (false, true) => self.start(),
            (_, false) => {
                self.stop();
                Ok(())
            }
            // still starting, or between two tries: the next start reads the new values
            (true, true) if self.checker.filter.pid().is_none() => Ok(()),
            // a filter that doesn't take them is found and replaced by the check
            (true, true) => {
                if self.checker.send_params().is_err() {
                    self.checker.spawn(Duration::ZERO);
                }
                Ok(())
            }
        };
        match config::save_in(config::SOUND, ID, &eq.settings()) {
            Ok(()) => config::dismiss_unsaved(ID),
            // the change itself worked, or `done` says why not
            Err(e) => config::note_unsaved(
                ID,
                format!(
                    "Your latest equalizer changes work until RGB GUI closes, but aren't kept: {e}"
                ),
            ),
        }
        done
    }

    fn watcher(&mut self) -> Option<Watcher> {
        let filter = self.checker.filter.clone();
        Some(Box::new(move || {
            filter.wait_news();
            Ok(())
        }))
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod sandbox;

#[cfg(test)]
mod tests {
    use super::*;

    /// Held by the tests that save an equalizer: they share one file.
    static FILE: Mutex<()> = Mutex::new(());

    fn eq(preset: usize, bass: f32) -> Eq {
        Eq {
            on: true,
            preset,
            bass,
        }
    }

    /// The curve's gain at `freq`, in dB, with the level before the bands.
    pub fn gain(eq: &Eq, freq: f64) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        for (n, v) in impulse(&eq.bands(), 48000.0).iter().enumerate() {
            let (sin, cos) = (std::f64::consts::TAU * freq * n as f64 / 48000.0).sin_cos();
            re += v * cos;
            im -= v * sin;
        }
        20.0 * (re.hypot(im) * eq.level()).log10()
    }

    fn near(a: f64, b: f64, by: f64) {
        assert!((a - b).abs() <= by, "{a} is not within {by} of {b}");
    }

    #[test]
    fn the_curves_boost_what_they_say_and_never_clip() {
        assert_eq!(eq(0, 0.0).level(), 1.0, "Flat changes nothing");
        near(gain(&eq(0, 0.0), 1000.0), 0.0, 1e-9);
        for preset in 0..PRESETS.len() {
            for bass in 0..=MAX_BASS as usize {
                let eq = eq(preset, bass as f32);
                let sum: f64 = impulse(&eq.bands(), 48000.0).iter().map(|v| v.abs()).sum();
                assert!(sum * eq.level() <= 1.0 + 1e-9, "{eq:?}");
            }
        }
        // the help text's "up to 10 dB quieter"
        let quietest = (0..PRESETS.len()).map(|p| eq(p, MAX_BASS).level());
        let drop = -20.0 * quietest.fold(1.0, f64::min).log10();
        assert!((9.0..10.0).contains(&drop), "{drop}");
        // against the band at 1 kHz: bass up at the bottom, each preset in its own direction
        let tilt = |e: &Eq, f| gain(e, f) - gain(e, 1000.0);
        near(tilt(&eq(0, 6.0), 20.0), 6.0, 0.3);
        near(tilt(&eq(0, 6.0), 100.0), 3.0, 0.3);
        assert!(tilt(&eq(1, 0.0), 60.0) > 2.0 && tilt(&eq(1, 0.0), 15000.0) < -1.5);
        assert!(tilt(&eq(2, 0.0), 15000.0) > 2.0);
        assert!(tilt(&eq(3, 0.0), 2500.0) > 1.0 && tilt(&eq(3, 0.0), 60.0) < -4.0);
    }

    #[test]
    fn settings_survive_and_bad_ones_are_the_default() {
        for e in [eq(3, 5.0), Eq::default(), eq(1, 0.0)] {
            assert_eq!(Eq::from_settings(&e.settings()), e);
        }
        assert_eq!(Eq::from_settings(&config::Settings::new()), Eq::default());
        for (preset, bass) in [("Loud", "7"), ("", "-1"), ("4", "NaN")] {
            let bad = [("equalizer", "yes"), ("preset", preset), ("bass", bass)];
            let bad = bad.map(|(k, v)| (k.to_string(), v.to_string())).into();
            assert_eq!(Eq::from_settings(&bad), Eq::default());
        }
    }

    #[test]
    fn the_config_targets_only_the_headset() {
        let text = eq(2, 5.0).config();
        assert!(
            text.contains(r#"{ "alsa.components" = "USB046d:0afe" "media.class" = "Audio/Sink" }"#)
        );
        assert!(text.contains(r#"input = "treble:In""#));
        assert_eq!(text.matches('{').count(), text.matches('}').count());
        assert!(!text.contains("volume"), "never the volume");
        assert!(
            eq(2, 5.0)
                .params()
                .contains(r#""bass:Gain" 5.00 "low:Gain" -1.00"#)
        );
    }

    #[test]
    fn versions_and_errors_are_read() {
        let v = |t| wireplumber_version(t);
        assert_eq!(
            v(
                "wireplumber\nCompiled with libwireplumber 0.5.21\nLinked with libwireplumber 0.5.21\n"
            ),
            Some((0, 5))
        );
        assert_eq!(v("Linked with libwireplumber 0.4.17"), Some((0, 4)));
        assert_eq!(v("something else"), None);
        // PipeWire 1.6.12 with a plugin it doesn't have
        let log = "\
[E][06:07:07.009805] mod.rt       | [     module-rt.c:  295 pw_rtkit_bus_get()] Failed to connect to system bus
[W][06:07:07.009807] mod.rt       | [     module-rt.c:  975 rtkit_get_bus()] Realtime scheduling disabled
[E][06:07:07.010569] spa.filter-graph | [  filter-graph.c: 1021 descriptor_load()] cannot create label no_such
[E][06:07:07.010700] default      | [      pipewire.c:  124 main()] failed to create context: No such file or directory
";
        assert_eq!(
            first_error(log).as_deref(),
            Some("cannot create label no_such")
        );
        let log = "[E][06:07:07.0] pw.conf | [ conf.c:  607 load_module()] 0x558227b1b650: could not load it: No such file";
        assert_eq!(
            first_error(log).as_deref(),
            Some("could not load it: No such file")
        );
        assert_eq!(first_error("[W] fine\n"), None);
    }

    #[test]
    fn the_card_is_found_by_its_usb_id() {
        let dir = std::env::temp_dir().join(format!("rgbgui-test-asound-{}", std::process::id()));
        fs::create_dir_all(dir.join("card1")).unwrap();
        fs::write(dir.join("card1/usbid"), "046d:0aaa\n").unwrap();
        assert!(!card_present(&dir));
        fs::create_dir_all(dir.join("card2")).unwrap();
        fs::write(dir.join("card2/usbid"), "046d:0afe\n").unwrap();
        assert!(card_present(&dir));
        fs::remove_dir_all(&dir).unwrap();
        assert!(!card_present(&dir));
    }

    fn tools(run: impl Fn(&str) -> io::Result<String> + Send + Sync + 'static) -> Tools {
        Tools {
            run: Box::new(move |program, _| run(program)),
            pipewire: "/nonexistent",
            dir: std::env::temp_dir().join(format!("rgbgui-test-sound-{}", std::process::id())),
        }
    }

    #[test]
    fn what_is_missing_is_named_and_nothing_starts() {
        let version = |v: &'static str| {
            tools(move |p| {
                Ok(if p == "wireplumber" {
                    v.into()
                } else {
                    String::new()
                })
            })
            .missing()
        };
        assert_eq!(version("Linked with libwireplumber 0.5.0"), None);
        assert_eq!(version("Linked with libwireplumber 1.0.0"), None);
        let old = version("Linked with libwireplumber 0.4.17").unwrap();
        assert!(
            old.contains("0.5 or newer") && old.contains("has 0.4"),
            "{old}"
        );
        let none = tools(|_| Err(io::ErrorKind::NotFound.into()));
        let mut sound = Sound::new(eq(0, 0.0), none);
        let controls = sound.controls().unwrap();
        let why = controls[1].unavailable.as_deref().unwrap();
        assert!(why.contains("pipewire isn't installed"), "{why}");
        assert!(sound.set("equalizer", &Value::Bool(true)).is_err());
        assert!(!sound.checker.filter.running());
    }

    #[test]
    fn what_was_missing_is_asked_again_until_it_is_there() {
        let answers = Arc::new(AtomicBool::new(false));
        let installed = answers.clone();
        let mut sound = Sound::new(
            Eq::default(),
            tools(move |_| match installed.load(Ordering::Relaxed) {
                true => Ok("Linked with libwireplumber 0.5.21".into()),
                false => Err(io::ErrorKind::NotFound.into()),
            }),
        );
        let mut greyed = || {
            let page = sound.controls().unwrap();
            page[1..].iter().filter(|c| c.unavailable.is_some()).count()
        };
        assert_eq!(greyed(), 3);
        answers.store(true, Ordering::Relaxed);
        assert_eq!(greyed(), 0);
        // once all is there, that stays: a check of the running filter finds what goes wrong later
        answers.store(false, Ordering::Relaxed);
        assert_eq!(greyed(), 0);
    }

    #[test]
    fn a_start_that_fails_says_so_and_off_clears_it() {
        let _file = FILE.lock().unwrap_or_else(|e| e.into_inner());
        let version = "Linked with libwireplumber 0.5.21";
        let mut sound = Sound::new(Eq::default(), tools(move |_| Ok(version.into())));
        sound.controls().unwrap();
        assert!(!sound.checker.filter.running(), "off by default");
        sound.set("equalizer", &Value::Bool(true)).unwrap();
        let start = Instant::now();
        while sound.checker.filter.error().is_none() {
            assert!(start.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(20));
        }
        let status = |s: &mut Sound| match &s.controls().unwrap()[0].kind {
            Kind::Readout(text) => text.clone(),
            other => panic!("{other:?}"),
        };
        let text = status(&mut sound);
        assert!(
            text.starts_with("Stopped after 3 failures: it didn't start"),
            "{text}"
        );
        assert_eq!(status(&mut sound), text, "a refresh doesn't start it again");
        sound.set("equalizer", &Value::Bool(false)).unwrap();
        assert_eq!(status(&mut sound), "Off: the headset plays as usual");
        assert_eq!(config::load_in(config::SOUND, ID)["equalizer"], "off");

        // #831: a save that fails is told in a notice, not as the device's error
        let told = || config::notices().contains("latest equalizer changes");
        let file = config::file_path(config::SOUND).unwrap();
        assert!(file.starts_with(std::env::temp_dir()), "{file:?}");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap(); // can't be read or replaced
        sound.set("bass", &Value::Number(2.0)).unwrap();
        assert!(told(), "{}", config::notices());
        std::fs::remove_dir(&file).unwrap();
        sound.set("bass", &Value::Number(3.0)).unwrap();
        assert!(!told(), "{}", config::notices());
        assert_eq!(config::load_in(config::SOUND, ID)["bass"], "3");
    }

    const FILTER: &str = r#"{"id":1,"type":"PipeWire:Interface:Node","info":{"state":"idle","props":{"node.name":"rgbgui_g733_eq"}}},{"id":2,"type":"PipeWire:Interface:Node","info":{"props":{"node.name":"rgbgui_g733_eq_out"}}}"#;
    const HEADSET: &str = r#"{"id":3,"type":"PipeWire:Interface:Node","info":{"state":"idle","props":{"alsa.components":"USB046d:0afe","media.class":"Audio/Sink"}}}"#;
    const LINK: &str = r#"{"id":4,"type":"PipeWire:Interface:Link","info":{"output-node-id":2,"input-node-id":3}}"#;

    /// What the check says and whether it replaced the process, for what the tools answer.
    fn checked(cli: Option<io::ErrorKind>, dump: Option<String>) -> (Option<Status>, bool) {
        let tools = tools(move |program| match (program, cli, &dump) {
            ("pw-cli", Some(e), _) => Err(e.into()),
            ("pw-cli", None, _) => Ok(String::new()),
            (_, _, Some(dump)) => Ok(dump.clone()),
            _ => Err(io::Error::other("pw-dump ended with 1")),
        });
        let checker = Sound::new(eq(0, 0.0), tools).checker.clone();
        let command = || {
            let mut c = Command::new("sleep");
            c.arg("60");
            Ok(c)
        };
        checker.filter.start(command, || None).unwrap();
        while checker.filter.pid().is_none() {
            std::thread::sleep(Duration::from_millis(2));
        }
        let pid = checker.filter.pid();
        let status = checker.check();
        std::thread::sleep(Duration::from_millis(50));
        let replaced = checker.filter.pid() != pid;
        checker.filter.stop();
        (status, replaced)
    }

    /// #706: a node that was there and is gone means that PipeWire restarted.
    #[test]
    fn a_pipewire_restart_isnt_a_failure() {
        let nodes = Arc::new(Mutex::new(FILTER));
        let shown = nodes.clone();
        let tools = tools(move |_| Ok(format!("[{}]", shown.lock().unwrap())));
        let checker = Sound::new(eq(0, 0.0), tools).checker.clone();
        let command = || {
            let mut c = Command::new("sleep");
            c.arg("60");
            Ok(c)
        };
        checker.filter.start(command, || None).unwrap();
        let running = |old| {
            while checker.filter.pid().is_none_or(|p| Some(p) == old) {
                assert_eq!(checker.filter.error(), None);
                std::thread::sleep(Duration::from_millis(2));
            }
            checker.filter.pid()
        };
        let mut pid = running(None);
        for _ in 0..TRIES {
            *nodes.lock().unwrap() = FILTER;
            assert_eq!(checker.check(), Some(Status::Waiting));
            *nodes.lock().unwrap() = HEADSET;
            assert_eq!(checker.check(), Some(Status::Starting));
            pid = running(pid);
        }
        checker.filter.stop();
    }

    #[test]
    fn a_start_waits_for_pipewire_and_the_page_doesnt() {
        let _file = FILE.lock().unwrap_or_else(|e| e.into_inner());
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !done() {
                assert!(start.elapsed() < Duration::from_secs(10), "{what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        // pw-dump hangs until the gate is dropped
        let (gate, closed) = std::sync::mpsc::channel::<()>();
        let (closed, asked) = (Mutex::new(closed), Arc::new(AtomicBool::new(false)));
        let asks = asked.clone();
        let mut sound = Sound::new(
            eq(0, 0.0),
            tools(move |_| {
                asks.store(true, Ordering::Relaxed);
                let _ = closed.lock().unwrap().recv_timeout(Duration::from_secs(10));
                Err(io::ErrorKind::TimedOut.into())
            }),
        );
        sound.missing = Some(None); // the versions aren't asked for
        sound.controls().unwrap();
        until("asked", &|| asked.load(Ordering::Relaxed));
        let start = Instant::now();
        sound.controls().unwrap();
        sound.set("bass", &Value::Number(1.0)).unwrap();
        // half of what pw-dump takes; a slow disk's save fits
        assert!(start.elapsed() < Duration::from_secs(5), "the page waited");
        drop(gate);
        // off and on meanwhile
        sound.set("equalizer", &Value::Bool(false)).unwrap();
        sound.set("equalizer", &Value::Bool(true)).unwrap();
        let sound = &sound;
        until("the page says so", &|| {
            let filter = &sound.checker.filter;
            let said = Kind::Readout("PipeWire doesn't answer; trying again".into());
            filter.running() && filter.away() && sound.page()[0].kind == said
        });
    }

    #[test]
    fn only_a_broken_filter_is_replaced() {
        let dump = |nodes: &[&str]| Some(format!("[{}]", nodes.join(",")));
        let hung = Some(io::ErrorKind::TimedOut);
        let both = || dump(&[FILTER, HEADSET, LINK]);
        assert_eq!(checked(None, both()), (Some(Status::On), false));
        assert_eq!(
            checked(None, dump(&[FILTER])),
            (Some(Status::Waiting), false)
        );
        assert_eq!(checked(hung, both()), (Some(Status::Starting), true));
        assert_eq!(
            checked(None, dump(&[HEADSET])),
            (Some(Status::Starting), true)
        );
        assert_eq!(
            checked(None, dump(&[FILTER, HEADSET])),
            (Some(Status::Unlinked), false)
        );
        // these say nothing about the filter
        assert_eq!(checked(hung, None), (Some(Status::NoPipeWire), false));
        assert_eq!(checked(None, None), (Some(Status::NoPipeWire), false));
        assert_eq!(
            checked(None, Some("[{".into())),
            (Some(Status::NoPipeWire), false)
        );
    }
}
