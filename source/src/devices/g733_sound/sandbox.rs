//! The real driver against a private PipeWire and WirePlumber with two fake outputs, a
//! "headset" and "speakers". Run it with `tests/sound-sandbox.sh`: anywhere else it would load
//! a filter into the user's sound session, so it does nothing there.

use super::*;
use std::process::{Child, Stdio};

const RATE: usize = 48000;
/// One in or near every band.
const TONES: [f64; 7] = [40.0, 100.0, 250.0, 400.0, 1000.0, 2500.0, 8000.0];

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Thirty seconds of one repeated second, stereo, 16 bits.
fn wav(path: &str, sample: impl Fn(usize) -> f64) {
    let second: Vec<u8> = (0..RATE)
        .flat_map(|n| {
            let v = ((sample(n) * 32767.0) as i16).to_le_bytes();
            [v[0], v[1], v[0], v[1]]
        })
        .collect();
    let data = second.repeat(30);
    let mut out = Vec::new();
    let u32s = |v: usize| (v as u32).to_le_bytes();
    out.extend(b"RIFF");
    out.extend(u32s(36 + data.len()));
    out.extend(b"WAVEfmt \x10\0\0\0\x01\0\x02\0");
    out.extend(u32s(RATE));
    out.extend(u32s(RATE * 4));
    out.extend(b"\x04\0\x10\0data");
    out.extend(u32s(data.len()));
    out.extend(data);
    fs::write(path, out).unwrap();
}

fn sine(freq: f64, n: usize) -> f64 {
    (std::f64::consts::TAU * freq * n as f64 / RATE as f64).sin()
}

struct Player(Child);

impl Player {
    fn start(file: &str, more: &[&str]) -> Self {
        let mut command = Command::new("pw-play");
        command.args(["-P", "{ node.name = tone }"]).args(more);
        let player = Self(command.arg(file).spawn().unwrap());
        sleep(1000);
        player
    }
    fn signal(&self, signal: i32) {
        // SAFETY: a plain syscall on our own child.
        unsafe { libc::kill(self.0.id() as i32, signal) };
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        sleep(300);
    }
}

/// What the fake headset plays (its left side) while `during` runs, at least a second.
fn record(during: impl FnOnce()) -> Vec<f32> {
    let file = "/tmp/rec.wav";
    // linked by hand: WirePlumber would route a recorder of the headset through the filter
    let props = "{ stream.capture.sink = true node.name = rec node.autoconnect = false }";
    let mut recorder = Command::new("pw-record")
        .args(["-P", props, "--target", "0", "--format", "f32"])
        .args(["--rate", "48000", "--channels", "2", file])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    sleep(400);
    let linked = Command::new("pw-link")
        .args(["headset:monitor_FL", "rec:input_FL"])
        .status()
        .unwrap();
    assert!(linked.success());
    sleep(300);
    during();
    sleep(1100);
    // SAFETY: a plain syscall on our own child.
    unsafe { libc::kill(recorder.id() as i32, libc::SIGINT) };
    recorder.wait().unwrap();
    let bytes = fs::read(file).unwrap();
    let data = bytes.windows(4).position(|w| w == b"data").unwrap() + 8;
    let (samples, _) = bytes[data..].as_chunks::<8>();
    let all: Vec<f32> = samples
        .iter()
        .map(|&[a, b, c, d, ..]| f32::from_le_bytes([a, b, c, d]))
        .collect();
    let from = all.iter().position(|v| v.abs() > 0.001).expect("silence");
    all[from + RATE / 5..].to_vec()
}

/// The level of `freq` in the last second, against the tone's 0.1, in dB.
fn level(sound: &[f32], freq: f64) -> f64 {
    let last = &sound[sound.len() - RATE..];
    let (mut re, mut im) = (0.0, 0.0);
    for (n, v) in last.iter().enumerate() {
        let (sin, cos) = (std::f64::consts::TAU * freq * n as f64 / RATE as f64).sin_cos();
        re += f64::from(*v) * cos;
        im += f64::from(*v) * sin;
    }
    20.0 * (re.hypot(im) * 2.0 / RATE as f64 / 0.1).log10()
}

/// The largest bend between three samples: a click stands out in a steady low tone.
fn bend(sound: &[f32]) -> f32 {
    sound
        .windows(3)
        .map(|w| (w[0] - 2.0 * w[1] + w[2]).abs())
        .fold(0.0, f32::max)
}

fn node_id(name: &str) -> String {
    let dump = filter::run("pw-dump", &[], LIMIT).unwrap();
    let objects: Vec<Json> = serde_json::from_str(&dump).unwrap();
    let node = objects
        .iter()
        .find(|o| o["info"]["props"]["node.name"] == name);
    node.unwrap_or_else(|| panic!("no {name}"))["id"].to_string()
}

fn default_output() -> String {
    let all = filter::run("pw-metadata", &["0", "default.audio.sink"], LIMIT).unwrap();
    all.lines().last().unwrap_or_default().to_string()
}

/// False anywhere but in the sandbox. Else its fake session is there, and `/tmp/tones.wav`.
fn sandbox() -> bool {
    let real = ["/run/user", "/dev/snd"]
        .iter()
        .any(|p| Path::new(p).exists());
    if std::env::var_os("RGBGUI_SOUND_SANDBOX").is_none() || real {
        eprintln!("skipped: only tests/sound-sandbox.sh runs this");
        return false;
    }
    let output = default_output();
    assert!(
        output.contains("headset"),
        "the fake session isn't there: {output}"
    );
    wav("/tmp/tones.wav", |n| {
        TONES.iter().map(|f| 0.1 * sine(*f, n)).sum()
    });
    true
}

/// One of the sandbox's own daemons, by the variable with its process number.
struct Daemon(&'static [&'static str], i32);

impl Daemon {
    fn new(command: &'static [&'static str], pid: &str) -> Self {
        Self(command, std::env::var(pid).unwrap().parse().unwrap())
    }
    fn end(&self) {
        // SAFETY: plain syscalls on a child of this process: the script's shell became it.
        unsafe {
            libc::kill(self.1, libc::SIGKILL);
            libc::waitpid(self.1, std::ptr::null_mut(), 0);
        }
    }
    fn start(&mut self) {
        let mut command = Command::new(self.0[0]);
        let child = command.args(&self.0[1..]).stderr(Stdio::null()).spawn();
        self.1 = child.unwrap().id() as i32;
        sleep(500);
    }
}

fn daemons() -> [Daemon; 2] {
    [
        Daemon::new(&["pipewire"], "PIPEWIRE_PID"),
        Daemon::new(&["wireplumber", "-p", "policy"], "WIREPLUMBER_PID"),
    ]
}

/// A timed refresh, and the page's status once its check is done.
fn refreshed(sound: &mut Sound) -> String {
    sound.checked = None;
    sound.controls().unwrap();
    let start = Instant::now();
    while sound.checker.busy.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(8) {
        sleep(20);
    }
    match &sound.page()[0].kind {
        Kind::Readout(text) => text.clone(),
        other => panic!("{other:?}"),
    }
}

/// Fails unless the headset plays the equalizer's curve.
fn assert_heard(sound: &Sound, what: &str) {
    let player = Player::start("/tmp/tones.wav", &["--target", "headset"]);
    let got = record(|| ());
    drop(player);
    for f in TONES {
        let (got, want) = (level(&got, f), tests::gain(&sound.eq(), f));
        assert!(
            (got - want).abs() < 0.2,
            "{what}: {f} Hz at {got} dB, not {want}"
        );
    }
    eprintln!("ok: {what}");
}

fn equalizer_on() -> Sound {
    let eq = Eq {
        on: true,
        preset: 3,
        bass: MAX_BASS,
    };
    let mut sound = Sound::new(eq, Tools::system().unwrap());
    sound.controls().unwrap();
    sound
}

/// #706: a PipeWire that restarts or is late isn't the filter's failure.
#[test]
#[ignore = "tests/sound-sandbox.sh runs it"]
fn comes_back_with_pipewire() {
    if !sandbox() {
        return;
    }
    let mut daemons = daemons();
    daemons.iter().for_each(Daemon::end);
    let mut sound = equalizer_on();
    sleep(12_000); // longer than three tries
    let away = "PipeWire doesn't answer; trying again";
    assert_eq!(refreshed(&mut sound), away);
    daemons.iter_mut().for_each(Daemon::start);
    sleep(5000);
    assert_eq!(refreshed(&mut sound), "On");
    assert_heard(&sound, "PipeWire came after the equalizer");
    for _ in 0..=TRIES {
        daemons.iter().for_each(Daemon::end);
        daemons.iter_mut().for_each(Daemon::start);
        sleep(1000);
        assert_eq!(refreshed(&mut sound), "On");
    }
    assert_heard(
        &sound,
        "PipeWire restarted more often than the filter may fail",
    );
    // away while the old filter still runs
    daemons.iter().for_each(Daemon::end);
    assert_eq!(refreshed(&mut sound), away);
    daemons.iter_mut().for_each(Daemon::start);
    sleep(1000);
    assert_eq!(refreshed(&mut sound), "On");
    assert_heard(&sound, "PipeWire was away for a while");
}

#[test]
#[ignore = "tests/sound-sandbox.sh runs it"]
fn comes_back_with_the_rest() {
    if !sandbox() {
        return;
    }
    let mut sound = equalizer_on();
    sleep(2500);
    let pid = sound.checker.filter.pid();
    let [_, mut wireplumber] = daemons();
    wireplumber.end();
    wireplumber.start();
    sleep(1500);
    assert_heard(&sound, "WirePlumber restarted");
    filter::run("pw-cli", &["destroy", &node_id("headset")], LIMIT).unwrap();
    sleep(1000);
    assert_eq!(
        refreshed(&mut sound),
        "On, waiting for the headset's sound output"
    );
    let card = "{ factory.name = support.null-audio-sink node.name = headset \
                media.class = Audio/Sink audio.position = [ FL FR ] priority.session = 1000 \
                monitor.channel-volumes = false alsa.components = \"USB046d:0afe\" \
                object.linger = true }";
    filter::run("pw-cli", &["create-node", "adapter", card], LIMIT).unwrap();
    sleep(2000);
    assert!(default_output().contains("headset"), "{}", default_output());
    assert_heard(&sound, "the headset's sound card came back");
    assert_eq!(refreshed(&mut sound), "On");
    assert_eq!(sound.checker.filter.pid(), pid, "replaced");
}

#[test]
#[ignore = "tests/sound-sandbox.sh runs it"]
fn in_the_sandbox() {
    if !sandbox() {
        return;
    }
    let before = default_output();
    wav("/tmp/low.wav", |n| 0.5 * sine(50.0, n));
    wav(
        "/tmp/square.wav",
        |n| if n % 960 < 480 { 1.0 } else { -1.0 },
    );

    let mut sound = Sound::new(Eq::default(), Tools::system().unwrap());
    let set = |s: &mut Sound, id: &str, v: Value| s.set(id, &v).unwrap();
    assert_eq!(sound.controls().unwrap()[1].unavailable, None);
    let player = Player::start("/tmp/tones.wav", &[]);
    let plain = record(|| ());
    for f in TONES {
        assert!(
            level(&plain, f).abs() < 0.1,
            "plain: {f} Hz at {}",
            level(&plain, f)
        );
    }

    set(&mut sound, "equalizer", Value::Bool(true));
    sleep(2500);
    let pid = sound.checker.filter.pid().expect("it runs");
    let same = |sound: &Sound, what: &str| {
        assert_eq!(sound.checker.filter.pid(), Some(pid), "{what}: replaced");
        eprintln!("ok: {what}");
    };
    assert_eq!(default_output(), before, "the default output changed");

    // the sound is what the formulas say
    set(&mut sound, "bass", Value::Number(MAX_BASS));
    for preset in 0..PRESETS.len() {
        set(&mut sound, "preset", Value::Index(preset));
        let got = record(|| ());
        for f in TONES {
            let (got, want) = (level(&got, f), tests::gain(&sound.eq(), f));
            assert!(
                (got - want).abs() < 0.2,
                "preset {preset}, {f} Hz: {got} dB, not {want}"
            );
        }
    }
    same(&sound, "every preset with the most bass sounds as computed");
    assert_eq!(sound.checker.check(), Some(Status::On));
    same(&sound, "a check while playing");

    // a frozen app stalls everything it is linked to; that isn't the filter's fault
    player.signal(libc::SIGSTOP);
    sleep(500);
    let status = sound.checker.check();
    eprintln!(
        "an app froze: {status:?}, same filter: {}",
        sound.checker.filter.pid() == Some(pid)
    );
    player.signal(libc::SIGCONT);
    same(&sound, "an app froze");
    drop(player);

    // full scale never clips
    let player = Player::start("/tmp/square.wav", &[]);
    for preset in 0..PRESETS.len() {
        set(&mut sound, "preset", Value::Index(preset));
        let peak = record(|| ()).iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!((0.3..=1.0).contains(&peak), "preset {preset}: peak {peak}");
    }
    same(&sound, "a full-scale square wave never clips");
    drop(player);

    // the check itself can't be heard
    let player = Player::start("/tmp/low.wav", &[]);
    let quiet = bend(&record(|| ()));
    let checked = bend(&record(|| {
        for _ in 0..3 {
            assert_eq!(sound.checker.check(), Some(Status::On));
        }
    }));
    assert!(checked < quiet * 1.5, "a click: {checked} against {quiet}");
    same(&sound, "checks make no click");
    drop(player);

    // what isn't a fault stays
    assert_eq!(sound.checker.check(), Some(Status::On));
    same(&sound, "nothing plays");
    let player = Player::start("/tmp/tones.wav", &["--target", "speakers"]);
    assert_eq!(sound.checker.check(), Some(Status::On));
    same(&sound, "an app plays to the speakers");
    drop(player);

    // PipeWire itself hangs: the filter isn't blamed
    let pipewire: i32 = std::env::var("PIPEWIRE_PID").unwrap().parse().unwrap();
    // SAFETY: plain syscalls on the sandbox's own PipeWire.
    unsafe { libc::kill(pipewire, libc::SIGSTOP) };
    let status = sound.checker.check();
    unsafe { libc::kill(pipewire, libc::SIGCONT) };
    assert_eq!(status, Some(Status::NoPipeWire));
    sleep(500);
    assert_eq!(sound.checker.check(), Some(Status::On));
    same(&sound, "PipeWire froze");

    // a sound thread that hangs is replaced, and the sound comes back
    let player = Player::start("/tmp/tones.wav", &[]);
    let thread = fs::read_dir(format!("/proc/{pid}/task"))
        .unwrap()
        .map(|t| {
            t.unwrap()
                .file_name()
                .to_str()
                .unwrap()
                .parse::<i32>()
                .unwrap()
        })
        .find(|t| *t != pid as i32)
        .unwrap();
    // SAFETY: ptrace on a thread of our own child, whose stop only this thread waits for.
    unsafe {
        assert_eq!(libc::ptrace(libc::PTRACE_SEIZE, thread, 0, 0), 0);
        assert_eq!(libc::ptrace(libc::PTRACE_INTERRUPT, thread, 0, 0), 0);
        libc::waitpid(thread, std::ptr::null_mut(), libc::__WALL);
    }
    assert_eq!(sound.checker.check(), Some(Status::Starting));
    // SAFETY: as above; the killed process is only gone once its tracer has seen this end.
    unsafe { libc::waitpid(thread, std::ptr::null_mut(), libc::__WALL) };
    sleep(5000);
    let second = sound.checker.filter.pid().expect("a new one");
    assert_ne!(second, pid);
    assert_eq!(sound.checker.check(), Some(Status::On));
    record(|| ()); // fails on silence
    eprintln!("ok: a hung sound thread was replaced");

    // the headset goes away while playing, then the equalizer is switched off
    filter::run("pw-cli", &["destroy", &node_id("headset")], LIMIT).unwrap();
    sleep(800);
    assert_eq!(sound.checker.check(), Some(Status::Waiting));
    assert_eq!(sound.checker.filter.pid(), Some(second));
    assert!(
        default_output().contains("speakers"),
        "{}",
        default_output()
    );
    eprintln!("ok: the headset went away");
    drop(player);
    set(&mut sound, "equalizer", Value::Bool(false));
    assert!(!Path::new(&format!("/proc/{second}")).exists());
    let dump = filter::run("pw-dump", &[], LIMIT).unwrap();
    assert!(!look(&dump).unwrap().found, "off takes it out");

    // the log's first error is what the page shows
    let tools = Tools::system().unwrap();
    let mut bad = tools.command(&eq_with_bad_plugin()).unwrap();
    let config = tools.dir.join("g733-sound.conf");
    let text = fs::read_to_string(&config)
        .unwrap()
        .replace("bq_peaking", "no_such");
    fs::write(&config, text).unwrap();
    assert!(!bad.status().unwrap().success());
    let why = first_error(&fs::read_to_string(tools.log()).unwrap());
    let why = why.expect("an error in the log");
    // "cannot create" in PipeWire 1.6, "cannot find" in 1.4
    assert!(why.ends_with("label no_such"), "{why}");
    eprintln!("ok: a missing plugin is named");
}

fn eq_with_bad_plugin() -> Eq {
    Eq {
        on: true,
        ..Eq::default()
    }
}
