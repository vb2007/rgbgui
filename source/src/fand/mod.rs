//! `rgbgui-fand`, the root helper that owns every fan write (#186; design on #75).
//!
//! The GUI never writes a fan: it can't guarantee a restore if it crashes. The helper runs as
//! a systemd service and talks JSON lines on a socket in the `rgbgui` group. It keeps the
//! curves itself and applies them every second whether or not the GUI runs.
//!
//! - [`control`]: the rules, as one pure step.
//! - [`hwmon`], [`gpu`]: the backends, the only code that touches a fan.
//! - [`Helper`]: runs the step against the backends. It saves each fan's state before the
//!   first write and puts it back on release, exit, panic, or `--restore` after a kill.

pub mod client;
pub mod control;
pub mod gpu;
pub mod hwmon;

use control::{Action, Controller, Curve, FanKind, FanReading, Phase, Sensor, Setting};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// One source of fans and temperatures. Fan ids are stable across boots and say which
/// backend owns them (`nvml@<pci>/fanN`, `<chip>@<device>/pwmN`).
pub trait Backend {
    fn owns(&self, id: &str) -> bool;
    /// The fans this backend offers for control.
    fn fans(&mut self) -> Vec<(String, FanKind)>;
    fn sensors(&mut self) -> Vec<Sensor>;
    /// `last` is the duty we last wrote, None before the first write.
    fn read(&mut self, id: &str, last: Option<u8>) -> io::Result<FanReading>;
    /// What `restore` needs to hand the fan back, read before the first write.
    fn save(&mut self, id: &str) -> io::Result<String>;
    fn set(&mut self, id: &str, duty: u8) -> io::Result<()>;
    fn restore(&mut self, id: &str, saved: &str) -> io::Result<()>;
    /// Whether the firmware controls the fan now, so nobody else took it since `restore`.
    /// shortcut: false for motherboard headers, so none is taken back; read it once they are
    /// enabled (#75).
    fn automatic(&mut self, _id: &str) -> io::Result<bool> {
        Ok(false)
    }
    /// Whether no fan needs the temperatures now, so they may be read less often.
    fn idle(&mut self, _idle: bool) {}
}

/// Programs that write fans themselves: one talker per fan (§3.5). Each one's service has the
/// same name as its process, in the distributions' packages and in CoolerControl's own.
const OTHERS: [&str; 3] = ["fancontrol", "coolercontrold", "rgbgui-fand"];

/// Which of `OTHERS` run as their system service, by the processes in `proc`; this process left
/// out. And a line for the log about each one that is only taken for it.
/// Anyone can give a program one of these names, but only root can put it into a system service
/// (#366, #1194).
/// shortcut: one that root starts by hand, in a container or in another slice isn't seen here;
/// only a fan that it then changes under the helper is given up.
pub fn other_talkers(proc: &Path) -> (Vec<String>, Vec<String>) {
    let me = std::process::id();
    let (mut found, mut unsure) = (Vec::new(), Vec::new());
    for entry in fs::read_dir(proc).into_iter().flatten().flatten() {
        let dir = entry.path();
        let pid = entry.file_name().to_str().and_then(|n| n.parse().ok());
        let Some(pid) = pid.filter(|p: &u32| *p != me) else {
            continue;
        };
        let comm = || fs::read_to_string(dir.join("comm")).unwrap_or_default();
        let name = comm().trim().to_string();
        if !OTHERS.contains(&name.as_str()) {
            continue;
        }
        match fs::read(dir.join("cgroup")) {
            Ok(text) if in_service(&text, &name) => {}
            Ok(_) => continue,
            // it ended while we looked
            Err(_) if comm().trim() != name => continue,
            // a path too long for the kernel is no service's, but a user can nest their groups
            Err(e) if e.kind() == io::ErrorKind::InvalidFilename => continue,
            // the safe side: the card goes on controlling its fans
            Err(e) => unsure.push(format!(
                "process {pid} counts as {name}'s service, as its cgroup can't be read: {e}"
            )),
        }
        found.push(name);
    }
    found.sort();
    found.dedup();
    (found, unsure)
}

/// Whether /proc/<pid>/cgroup (`id:controllers:path` lines) names the system service `name` or a
/// group below it. The path counts from its start: a user can choose the names below their own
/// services, colons and bytes that aren't UTF-8 included.
fn in_service(cgroup: &[u8], name: &str) -> bool {
    let service = format!("/system.slice/{name}.service");
    String::from_utf8_lossy(cgroup)
        .lines()
        .filter_map(|l| l.splitn(3, ':').nth(2)?.strip_prefix(&service))
        .any(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// How often curves that couldn't be taken back are tried again (s).
const RETRY_EVERY: f64 = 10.0;

/// A fan handed back for a reason that can pass (#561) is taken again once all has been well for
/// `WELL_FOR` seconds, `TAKE_BACKS` times at most, so a failing card isn't switched back and
/// forth. A fan that then kept its curve for `KEPT_FOR` seconds starts over.
const WELL_FOR: f64 = 30.0;
const TAKE_BACKS: u8 = 3;
const KEPT_FOR: f64 = 3600.0;
/// Loops (1 s each) after a hand-back in which a card that still says "manual" isn't believed,
/// neither for what `status` shows nor for taking the fan back.
const HAND_BACK_SHOWS: u8 = 4;

/// Ends the note of a fan that isn't taken back by itself (#767). The page replaces "it's on
/// automatic now", here and in `BAD_NOTE`, while another program holds the fan (#892).
pub(crate) const AGAIN: &str = "; it's on automatic now. To try again, pick the curve again";

#[derive(Default)]
struct Paused {
    /// Handed back now, not only earlier.
    waiting: bool,
    /// Since when all has been well.
    well: Option<f64>,
    taken: u8,
    last_taken: f64,
}

pub const BEST_EFFORT: &str =
    "stall and prove-writes checks on GPU fans are best effort: NVML may report the intended speed";

/// The saved state of each fan the helper has written, one `id<TAB>saved` per line, kept on
/// disk so that `--restore` can hand the fans back after a kill.
struct State {
    path: PathBuf,
    saved: BTreeMap<String, String>,
}

impl State {
    /// The entries `text` holds, and what's wrong with its other lines.
    fn parse(path: &Path, text: &str) -> (State, Vec<String>) {
        let (mut saved, mut bad) = (BTreeMap::new(), Vec::new());
        for line in text.lines() {
            match line.split_once('\t') {
                Some((id, s)) => _ = saved.insert(id.to_string(), s.to_string()),
                None => bad.push(bad_line(path, line)),
            }
        }
        let path = path.into();
        (State { path, saved }, bad)
    }

    fn persist(&self) -> io::Result<()> {
        let text: String = self
            .saved
            .iter()
            .map(|(id, s)| format!("{id}\t{s}\n"))
            .collect();
        write_atomic(&self.path, &text)
    }
}

/// Write to a temp file, sync, then rename over the target: a crash leaves the old file or
/// the new one, never half of one.
fn write_atomic(path: &Path, text: &str) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = fs::File::create(&tmp)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()?;
    fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// A file's text, "" if there is none. Bytes that aren't text spoil only their own line.
fn read_text(path: &Path) -> io::Result<String> {
    match fs::read(path) {
        Ok(b) => Ok(String::from_utf8_lossy(&b).into_owned()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(io::Error::other(format!(
            "can't read {}: {e}",
            path.display()
        ))),
    }
}

fn bad_line(path: &Path, line: &str) -> String {
    format!("ignored a bad line in {}: {}", path.display(), quoted(line))
}

/// A piece of a file, for the log or a note: cut, and with its control characters escaped.
fn quoted(text: &str) -> String {
    let cut: String = text.chars().take(120).collect();
    format!("{cut:?}")
}

/// Bad lines of fans.conf that are logged and noted; the others are only counted.
const BAD_LINES: usize = 20;
/// The note of a fan whose line in fans.conf is bad.
pub(crate) const BAD_NOTE: &str =
    "its line in fans.conf can't be read, and it's on automatic now; pick a curve to replace it";

/// The curves file: `id<TAB>sensor<TAB>floor<TAB>t:d t:d …` per line. And its bad lines.
fn parse_conf(text: &str) -> (BTreeMap<String, Setting>, Vec<&str>) {
    let mut out = BTreeMap::new();
    let mut bad = Vec::new();
    for line in text.lines() {
        let parsed = (|| {
            let mut f = line.split('\t');
            let (id, sensor, floor, points) = (f.next()?, f.next()?, f.next()?, f.next()?);
            let points = points
                .split(' ')
                .map(|p| {
                    let (t, d) = p.split_once(':')?;
                    Some((t.parse().ok()?, d.parse().ok()?))
                })
                .collect::<Option<Vec<_>>>()?;
            let setting = Setting {
                sensor: sensor.into(),
                curve: Curve::new(points).ok()?,
                floor: floor.parse().ok()?,
            };
            Some((id.to_string(), setting))
        })();
        match parsed {
            Some((id, s)) => _ = out.insert(id, s),
            None if line.trim().is_empty() => {}
            None => bad.push(line),
        }
    }
    (out, bad)
}

fn conf_text<'a>(settings: impl Iterator<Item = (&'a String, &'a Setting)>) -> String {
    settings
        .map(|(id, s)| {
            let points: Vec<String> = s
                .curve
                .points()
                .iter()
                .map(|(t, d)| format!("{t}:{d}"))
                .collect();
            format!("{id}\t{}\t{}\t{}\n", s.sensor, s.floor, points.join(" "))
        })
        .collect()
}

/// How long a request waits for its save, and with it the loop. Tests on a busy machine need long.
const SAVE_WAIT: Duration = Duration::from_millis(if cfg!(test) { 30_000 } else { 500 });

/// Saves fans.conf on a thread of its own: a disk that hangs doesn't hold up the loop that
/// watches the temperatures (#930).
struct Saver {
    /// The numbered texts to save; None once the helper ends.
    texts: Option<Sender<(u64, String)>>,
    done: Receiver<(u64, io::Result<()>)>,
    newest: u64,
    wait: Duration,
}

impl Saver {
    fn new(conf: PathBuf) -> Saver {
        let (texts, todo) = mpsc::channel::<(u64, String)>();
        let (tell, done) = mpsc::channel();
        // if it can't start, `done` says so at the first save
        _ = std::thread::Builder::new()
            .name("save".into())
            .spawn(move || {
                while let Ok(next) = todo.recv() {
                    let (n, text) = todo.try_iter().last().unwrap_or(next);
                    _ = tell.send((n, write_atomic(&conf, &text)));
                }
            });
        Saver {
            texts: Some(texts),
            done,
            newest: 0,
            wait: SAVE_WAIT,
        }
    }

    fn start(&mut self, text: String) {
        self.newest += 1;
        if let Some(texts) = &self.texts {
            _ = texts.send((self.newest, text)); // no thread: `done` says so
        }
    }
}

/// Gives the backend once it's ready.
type Late = Box<dyn FnMut() -> Option<Box<dyn Backend>>>;

pub struct Helper {
    backends: Vec<Box<dyn Backend>>,
    ctl: Controller,
    state: State,
    conf: PathBuf,
    saver: Saver,
    /// fans.conf couldn't be read at the start: its curves aren't known, so it isn't overwritten.
    unread: bool,
    /// fans.conf doesn't hold what runs: it (or a line in it) couldn't be read, or it couldn't be saved,
    /// or that is still under way.
    unsaved: bool,
    settings: BTreeMap<String, Setting>,
    /// Curves from fans.conf whose fan or sensor isn't there (yet): kept in the file and
    /// retried, dropped only by an explicit release.
    pending: BTreeMap<String, Setting>,
    last_retry: f64,
    paused: BTreeMap<String, Paused>,
    /// Makes a backend that wasn't ready at start (`add_when_ready`).
    late: Option<Late>,
    /// Why each fan last left control, or what went wrong with it.
    notes: BTreeMap<String, String>,
    /// Why a fan can't be handed back. It hides the note until that has worked (#492, #767).
    stranded: BTreeMap<String, String>,
    /// Fans just handed back, with the loops since (`HAND_BACK_SHOWS`).
    handed_back: BTreeMap<String, u8>,
    sensors: Vec<Sensor>,
    log: Vec<String>,
}

impl Helper {
    /// Restores whatever an earlier run left in the state file, then takes the saved curves
    /// under control again; each one proves its writes anew.
    pub fn start(backends: Vec<Box<dyn Backend>>, state: &Path, conf: &Path) -> Helper {
        let mut log = Vec::new();
        let mut text = |path| read_text(path).map_err(|e| log.push(e.to_string())).ok();
        let (left, curves) = (text(state), text(conf));
        // shortcut: a state file that can't be read is replaced when the next fan is taken. No
        // harm for GPU fans, whose entry is always the same; solve it before headers are (#75)
        let (state, bad) = State::parse(state, &left.unwrap_or_default());
        log.extend(bad);
        let mut h = Helper {
            backends,
            ctl: Controller::default(),
            state,
            conf: conf.into(),
            saver: Saver::new(conf.into()),
            unread: curves.is_none(),
            unsaved: curves.is_none(),
            settings: BTreeMap::new(),
            pending: BTreeMap::new(),
            last_retry: f64::NEG_INFINITY,
            paused: BTreeMap::new(),
            late: None,
            notes: BTreeMap::new(),
            stranded: BTreeMap::new(),
            handed_back: BTreeMap::new(),
            sensors: Vec::new(),
            log,
        };
        let left: Vec<String> = h.state.saved.keys().cloned().collect();
        for id in left {
            if h.restore(&id) {
                h.log
                    .push(format!("{id}: handed back after an earlier run"));
            }
        }
        let curves = curves.unwrap_or_default();
        let (settings, bad) = parse_conf(&curves);
        // the next save drops them, also the one of a fan that is set to Automatic
        h.unsaved |= !bad.is_empty();
        for line in bad.iter().take(BAD_LINES) {
            h.log.push(bad_line(conf, line));
            // whether that is a fan can't be asked yet: at boot the driver may come late (#301)
            let id = line.split('\t').next().unwrap_or_default();
            if (1..=100).contains(&id.len()) {
                h.notes.insert(id.into(), BAD_NOTE.into());
            }
        }
        if let Some(more @ 1..) = bad.len().checked_sub(BAD_LINES) {
            h.log.push(format!("ignored {more} more bad lines"));
        }
        h.pending = settings;
        h.retry_pending(0.0, true);
        h
    }

    /// `make` is tried with the pending curves until it gives a backend: at boot the helper can
    /// start before the NVIDIA driver is up (#301).
    pub fn add_when_ready(&mut self, make: impl FnMut() -> Option<Box<dyn Backend>> + 'static) {
        self.late = Some(Box::new(make));
    }

    /// Tries the pending curves again, at most every `RETRY_EVERY` seconds.
    fn retry_pending(&mut self, now: f64, log: bool) {
        if now - self.last_retry < RETRY_EVERY {
            return;
        }
        self.last_retry = now;
        if let Some(b) = self.late.as_mut().and_then(|make| make()) {
            self.backends.push(b);
            self.late = None;
        }
        // each stays in `pending` (and so in fans.conf) until its enable succeeds
        for (id, s) in self.pending.clone() {
            if let Err(e) = self.enable(&id, s) {
                if log {
                    let id = quoted(&id);
                    self.log
                        .push(format!("{id}: not taken back yet, retrying: {e}"));
                }
                self.notes.insert(id, e); // shown with its curve, once its fan is there
            }
        }
    }

    /// Lines for the service's log since the last call.
    pub fn take_log(&mut self) -> Vec<String> {
        std::mem::take(&mut self.log)
    }

    fn backend(&mut self, id: &str) -> Option<&mut Box<dyn Backend>> {
        self.backends.iter_mut().find(|b| b.owns(id))
    }

    /// Whether the card controls its fan `id` now. None for any other id, or if it can't be read.
    fn gpu_automatic(&mut self, id: &str) -> Option<bool> {
        let gpu = |(f, kind): &(String, FanKind)| f == id && matches!(kind, FanKind::Gpu { .. });
        if !self.offered().iter().any(gpu) {
            return None;
        }
        self.backend(id)?.automatic(id).ok()
    }

    fn offered(&mut self) -> Vec<(String, FanKind)> {
        self.backends.iter_mut().flat_map(|b| b.fans()).collect()
    }

    /// Takes a fan under control, or gives a controlled one a new curve. Its state is saved
    /// to disk before anything is written; the curve itself isn't (`save_conf`).
    pub fn enable(&mut self, id: &str, setting: Setting) -> Result<(), String> {
        let kind = self
            .offered()
            .into_iter()
            .find(|(f, _)| f == id)
            .map(|(_, k)| k)
            .ok_or("not a fan this helper can control")?;
        if !self.all_sensors().iter().any(|s| s.id == setting.sensor) {
            return Err(format!("no sensor {}", quoted(&setting.sensor)));
        }
        // an entry left by a failed restore holds the real original: never overwrite it
        if !self.ctl.update(id, setting.clone()) && !self.state.saved.contains_key(id) {
            self.keep_state(id)?;
        }
        if !self.ctl.fans().contains_key(id) {
            self.ctl.enable(id, kind, setting.clone());
        }
        self.notes.remove(id);
        self.stranded.remove(id);
        self.pending.remove(id);
        self.settings.insert(id.into(), setting);
        self.pace(); // now, not in the round of its first step
        Ok(())
    }

    /// Puts the fan's own state on disk, before anything is written to it.
    fn keep_state(&mut self, id: &str) -> Result<(), String> {
        let saved = self
            .backend(id)
            .ok_or("no backend")?
            .save(id)
            .map_err(|e| format!("can't read its state to restore later: {e}"))?;
        self.state.saved.insert(id.into(), saved);
        self.state.persist().map_err(|e| {
            self.state.saved.remove(id);
            format!("can't save its state: {e}")
        })
    }

    /// The user hands a fan back: it leaves the curves file too.
    /// Also for a fan the helper already let go of (a stall, another program): its curve and
    /// any restore entry a failed restore kept go too.
    pub fn release(&mut self, id: &str) -> Result<(), String> {
        if !self.state.saved.contains_key(id) {
            if !self.settings.contains_key(id)
                && !self.pending.contains_key(id)
                && self.gpu_automatic(id) != Some(false)
            {
                // the app takes "not controlled" for done, so an earlier change that isn't in
                // the file yet has to get there first
                if self.unsaved {
                    self.save_conf()?;
                }
                self.notes.remove(id);
                return Err("not controlled".into());
            }
            // left to another program (D2), but now it's to be automatic; a card that isn't
            // there has nothing to hand back. On an error the curve stays, to try again
            if self.backend(id).is_some() {
                self.keep_state(id)?;
            }
        }
        self.ctl.release(id, "released");
        self.settings.remove(id);
        self.paused.remove(id);
        self.pending.remove(id);
        // the fan first: the answer waits for the save
        self.run(vec![Action::Release(id.into(), "released".into())]);
        self.save_conf()
    }

    pub fn release_all(&mut self) -> Result<(), String> {
        self.settings.clear();
        self.pending.clear();
        self.paused.clear();
        self.notes.clear();
        self.shutdown("released"); // the fans first, as in `release`
        self.save_conf()
    }

    /// Hands every fan back but keeps the curves for the next start.
    pub fn shutdown(&mut self, why: &str) {
        let actions = self.ctl.release_all(why);
        self.run(actions);
        let left: Vec<String> = self.state.saved.keys().cloned().collect();
        for id in left {
            self.retry_restore(&id);
        }
    }

    /// The error is for the user: the change itself is made all the same.
    fn save_conf(&mut self) -> Result<(), String> {
        self.unsaved = true;
        if self.unread {
            return Err(self.not_saved("it couldn't be read, so it's left as it is"));
        }
        let text = conf_text(self.settings.iter().chain(&self.pending));
        self.saver.start(text);
        let end = Instant::now() + self.saver.wait;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.saver.done.recv_timeout(left) {
                Ok((n, result)) => {
                    let answer = self.saved(n, result);
                    if n == self.saver.newest {
                        return answer;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    let conf = self.conf.display();
                    self.log.push(format!("saving {conf} takes long"));
                    return Err(format!(
                        "this change works, but isn't kept yet: saving {conf} takes long. To make \
                         sure that it's kept, set it again later"
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(self.not_saved("the thread for it doesn't run"));
                }
            }
        }
    }

    /// Save number `n` has ended.
    fn saved(&mut self, n: u64, result: io::Result<()>) -> Result<(), String> {
        result.map_err(|e| self.not_saved(&e.to_string()))?;
        self.unsaved &= n != self.saver.newest;
        self.notes.retain(|_, n| n != BAD_NOTE); // the line went with this save
        Ok(())
    }

    fn not_saved(&mut self, why: &str) -> String {
        let why = format!("can't save {}: {why}", self.conf.display());
        self.log.push(why.clone());
        format!("this change works until the fan helper restarts, but isn't kept: {why}")
    }

    /// Notes the saves that ended after their request was answered.
    fn late_saves(&mut self) {
        while let Ok((n, result)) = self.saver.done.try_recv() {
            _ = self.saved(n, result); // a failed one is in the log
        }
    }

    fn all_sensors(&mut self) -> Vec<Sensor> {
        self.backends.iter_mut().flat_map(|b| b.sensors()).collect()
    }

    /// One loop at `now` (seconds).
    pub fn tick(&mut self, now: f64) {
        self.late_saves();
        self.handed_back.retain(|_, loops| {
            *loops += 1;
            *loops < HAND_BACK_SHOWS
        });
        self.retry_pending(now, false);
        self.sensors = self.all_sensors();
        // in the round of its first write, so no other program can take the fan in between; and
        // never in the round that handed it back, as the card may still say "manual" then
        self.take_back(now);
        let fans: Vec<(String, Option<u8>)> = self
            .ctl
            .fans()
            .iter()
            .map(|(id, f)| (id.clone(), f.duty))
            .collect();
        let mut readings = BTreeMap::new();
        for (id, last) in fans {
            match self.backend(&id).map(|b| b.read(&id, last)) {
                Some(Ok(r)) => _ = readings.insert(id, r),
                Some(Err(e)) => {
                    self.log.push(format!("{id}: read failed: {e}"));
                    self.notes.insert(id, format!("read failed: {e}"));
                }
                None => {}
            }
        }
        let actions = self.ctl.tick(now, &self.sensors, &readings);
        for id in self.run(actions) {
            let p = self.paused.entry(id.clone()).or_default();
            if now - p.last_taken >= KEPT_FOR {
                p.taken = 0;
            }
            (p.waiting, p.well) = (true, None);
            if p.taken >= TAKE_BACKS {
                self.notes.entry(id).or_default().push_str(AGAIN);
            }
        }
        // a fan whose restore failed is out of control and out of the failsafe: retry
        let stranded: Vec<String> = (self.state.saved.keys())
            .filter(|id| !self.ctl.fans().contains_key(*id))
            .cloned()
            .collect();
        for id in stranded {
            self.retry_restore(&id);
        }
        self.pace();
    }

    /// Without a curve that runs, or waits to start or to be taken back, the temperatures are
    /// read less often (#902).
    fn pace(&mut self) {
        let waits = |p: &Paused| p.waiting && p.taken < TAKE_BACKS;
        let idle = self.ctl.fans().is_empty()
            && self.pending.is_empty()
            && !self.paused.values().any(waits);
        self.backends.iter_mut().for_each(|b| b.idle(idle));
    }

    /// Takes the paused fans under control again once their reason has passed.
    fn take_back(&mut self, now: f64) {
        let waiting = (self.paused.iter()).filter(|(_, p)| p.waiting && p.taken < TAKE_BACKS);
        for id in waiting.map(|(id, _)| id.clone()).collect::<Vec<_>>() {
            let well = match self.is_well(&id) {
                Ok(well) => well,
                Err(taken) => {
                    self.paused.remove(&id);
                    self.log.push(format!("{id}: {taken}"));
                    self.notes.insert(id, taken);
                    continue;
                }
            };
            let p = self.paused.get_mut(&id).unwrap();
            if !well {
                p.well = None;
                continue;
            }
            if now - *p.well.get_or_insert(now) < WELL_FOR {
                continue;
            }
            (p.waiting, p.last_taken) = (false, now);
            p.taken += 1;
            let n = p.taken;
            let setting = self.settings[&id].clone();
            let line = match self.enable(&id, setting) {
                Ok(()) => format!("{id}: under its curve again (try {n} of {TAKE_BACKS})"),
                Err(e) => {
                    let p = self.paused.get_mut(&id).unwrap();
                    (p.waiting, p.well) = (true, None);
                    if n >= TAKE_BACKS {
                        self.notes.entry(id.clone()).or_default().push_str(AGAIN);
                    }
                    format!("{id}: not under its curve again: {e}")
                }
            };
            self.log.push(line);
        }
    }

    /// Whether the fan `id` can be taken again: it was handed back, it and its sensors can be
    /// read, and all that it cools is cool enough. The error: another program has it now.
    fn is_well(&mut self, id: &str) -> Result<bool, String> {
        let Some(sensor) = self.settings.get(id).map(|s| s.sensor.clone()) else {
            return Ok(false);
        };
        let read = |s: &Sensor| s.id == sensor && s.celsius.is_some();
        if self.state.saved.contains_key(id) || !self.sensors.iter().any(read) {
            return Ok(false);
        }
        let Some((_, kind)) = self.offered().into_iter().find(|(f, _)| f == id) else {
            return Ok(false);
        };
        if !self.ctl.cool_enough(id, kind, &self.sensors) {
            return Ok(false);
        }
        let just_handed_back = self.handed_back.contains_key(id);
        let Some(b) = self.backend(id) else {
            return Ok(false);
        };
        match b.automatic(id) {
            Ok(true) => Ok(b.read(id, None).is_ok_and(|r| r.speed.is_some())),
            Ok(false) if just_handed_back => Ok(false),
            Ok(false) => {
                Err("another program changed this fan; it was left as that program set it".into())
            }
            Err(_) => Ok(false),
        }
    }

    /// Another try at a fan whose restore failed.
    fn retry_restore(&mut self, id: &str) {
        if self.restore(id) {
            self.log.push(format!("{id}: handed back on a retry"));
        }
    }

    /// Returns the fans handed back for a reason that can pass.
    fn run(&mut self, actions: Vec<Action>) -> Vec<String> {
        let mut paused = Vec::new();
        for a in actions {
            // it has a curve, but isn't taken back by itself
            let ended = matches!(&a, Action::Release(id, _) if self.settings.contains_key(id));
            if let Action::Pause(id, _) = &a {
                paused.push(id.clone());
            }
            match a {
                Action::Set(id, duty) => {
                    let r = match self.backend(&id) {
                        Some(b) => b.set(&id, duty),
                        None => Err(io::Error::other("no backend")),
                    };
                    if let Err(e) = r {
                        self.ctl.release(&id, "write failed");
                        self.log.push(format!("{id}: write {duty} % failed: {e}"));
                        self.notes.insert(id.clone(), format!("write failed: {e}"));
                        self.restore(&id);
                        paused.push(id);
                    }
                }
                Action::Release(id, why) | Action::Pause(id, why) => {
                    let next = if ended { AGAIN } else { "" };
                    self.notes.insert(id.clone(), format!("{why}{next}"));
                    let how = match self.restore(&id) {
                        true => "handed back",
                        false => "not handed back yet",
                    };
                    self.log.push(format!("{id}: {how}: {why}"));
                }
                Action::Forget(id, why) => {
                    self.log.push(format!("{id}: {why}"));
                    self.notes.insert(id.clone(), why);
                    self.state.saved.remove(&id);
                    if let Err(e) = self.state.persist() {
                        self.log.push(format!("can't save the state file: {e}"));
                    }
                }
            }
        }
        paused
    }

    /// Back to the saved state. If that fails the fan goes to 100 % and its entry stays, so
    /// a later `--restore` tries again. True once there's nothing left to hand back.
    fn restore(&mut self, id: &str) -> bool {
        let Some(saved) = self.state.saved.get(id).cloned() else {
            return true;
        };
        let Some(b) = self.backend(id) else {
            // retried every second: log it once, not each time
            let msg = "no backend to restore it; entry kept".to_string();
            if self.stranded.get(id) != Some(&msg) {
                self.log.push(format!("{id}: {msg}"));
                self.stranded.insert(id.into(), msg);
            }
            return false;
        };
        match b.restore(id, &saved) {
            Ok(()) => {
                self.state.saved.remove(id);
                self.stranded.remove(id);
                self.handed_back.insert(id.into(), 0);
                if let Err(e) = self.state.persist() {
                    self.log.push(format!("can't save the state file: {e}"));
                }
                true
            }
            Err(e) => {
                let full = b.set(id, 100);
                let msg = match full {
                    Ok(()) => format!("restore failed ({e}); left at 100 %"),
                    Err(f) => format!("restore failed ({e}), and 100 % failed too ({f})"),
                };
                // retried every second: log a failure once, not each time
                if self.stranded.get(id) != Some(&msg) {
                    self.log.push(format!("{id}: {msg}"));
                    self.stranded.insert(id.into(), msg);
                }
                false
            }
        }
    }

    pub fn status(&mut self) -> Value {
        let offered = self.offered();
        let fans: Vec<Value> = offered
            .iter()
            .map(|(id, kind)| {
                let automatic = match self.ctl.fans().contains_key(id) {
                    true => None,
                    false => (self.gpu_automatic(id))
                        .filter(|automatic| *automatic || !self.handed_back.contains_key(id)),
                };
                if automatic == Some(true) {
                    self.handed_back.remove(id);
                }
                // what the card says counts from here on: off automatic means another program
                let back = |n: &String| n == "released" || n == "handed back on a retry";
                if automatic.is_some() && self.notes.get(id).is_some_and(back) {
                    self.notes.remove(id);
                }
                let f = self.ctl.fans().get(id);
                // a curve that can't start yet is the user's all the same
                let set = self.settings.get(id).or(self.pending.get(id));
                json!({
                    "id": id,
                    "kind": match kind { FanKind::Gpu { .. } => "gpu", FanKind::Header { .. } => "header" },
                    "floor": kind.floor(),
                    "controlled": f.is_some(),
                    "automatic": automatic,
                    "phase": f.map(|f| match f.phase {
                        Phase::ProveFull { .. } => "proving: full speed",
                        Phase::ProveFollow { .. } => "proving: following the curve",
                        Phase::Running => "running",
                    }),
                    "duty": f.and_then(|f| f.duty),
                    "speed": f.and_then(|f| f.speed),
                    "sensor": set.map(|s| s.sensor.clone()),
                    "curve": set.map(|s| s.curve.points().to_vec()),
                    "note": self.stranded.get(id).or(self.notes.get(id)),
                })
            })
            .collect();
        let sensors: Vec<Value> = self
            .sensors
            .iter()
            .map(|s| json!({"id": s.id, "class": format!("{:?}", s.class), "celsius": s.celsius}))
            .collect();
        json!({
            "failsafe": self.ctl.in_failsafe(),
            "unsaved": self.unsaved,
            "fans": fans,
            "sensors": sensors,
            "note": BEST_EFFORT,
        })
    }

    /// One JSON request line to one JSON reply line.
    pub fn handle(&mut self, line: &str) -> String {
        let reply = match serde_json::from_str::<Value>(line) {
            Ok(req) => self.request(&req),
            Err(e) => Err(format!("not JSON: {e}")),
        };
        match reply {
            Ok(v) => json!({"ok": true, "result": v}),
            Err(e) => json!({"ok": false, "error": e}),
        }
        .to_string()
    }

    fn request(&mut self, req: &Value) -> Result<Value, String> {
        self.late_saves();
        let text = |key: &str| {
            req.get(key)
                .and_then(Value::as_str)
                .ok_or(format!("missing {key}"))
        };
        match text("cmd")? {
            "status" => Ok(self.status()),
            "set-curve" => {
                let points = req
                    .get("points")
                    .and_then(Value::as_array)
                    .ok_or("missing points")?
                    .iter()
                    .map(|p| {
                        let t = p.get(0)?.as_f64()? as f32;
                        let d = u8::try_from(p.get(1)?.as_u64()?).ok()?;
                        Some((t, d))
                    })
                    .collect::<Option<Vec<_>>>()
                    .ok_or("points are [[°C, %], …]")?;
                let floor = req
                    .get("floor")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    .min(100) as u8;
                let setting = Setting {
                    sensor: text("sensor")?.into(),
                    curve: Curve::new(points)?,
                    floor,
                };
                self.enable(text("channel")?, setting)?;
                self.paused.remove(text("channel")?);
                self.save_conf().map(|()| Value::Null)
            }
            "release" => self.release(text("channel")?).map(|()| Value::Null),
            "release-all" => self.release_all().map(|()| Value::Null),
            c => Err(format!("unknown cmd {c}")),
        }
    }
}

impl Drop for Helper {
    /// Normal exit, SIGTERM (the loop ends) and a panic's unwind all hand the fans back.
    fn drop(&mut self) {
        self.shutdown("the helper stopped");
        for line in self.take_log() {
            eprintln!("{line}");
        }
        // the fans are back, so the last save may take its time; systemd ends a wait without end
        self.saver.texts = None;
        while let Ok((n, result)) = self.saver.done.recv() {
            _ = self.saved(n, result);
        }
        for line in self.take_log() {
            eprintln!("{line}");
        }
    }
}

/// `--restore`: hand back every fan in the state file, after a kill or a crash. Returns the
/// ids that couldn't be restored, whose entries stay for the next try, and any bad line.
pub fn restore_file(backends: &mut [Box<dyn Backend>], path: &Path) -> io::Result<Vec<String>> {
    // no state file: the helper never wrote a fan (or isn't installed as a service), so there's
    // nothing to hand back, and no /run/rgbgui-fand to write one into
    if !path.exists() {
        return Ok(Vec::new());
    }
    let (mut state, mut failed) = State::parse(path, &read_text(path)?);
    let ids: Vec<String> = state.saved.keys().cloned().collect();
    for id in ids {
        let saved = state.saved[&id].clone();
        let r = match backends.iter_mut().find(|b| b.owns(&id)) {
            Some(b) => b
                .restore(&id, &saved)
                .or_else(|e| b.set(&id, 100).and(Err(e))),
            None => Err(io::Error::other("no backend")),
        };
        match r {
            Ok(()) => _ = state.saved.remove(&id),
            Err(e) => failed.push(format!("{id}: {e}")),
        }
    }
    state.persist()?;
    Ok(failed)
}

#[cfg(test)]
mod tests {
    use super::gpu::tests::{FakeGpu, PCI};
    use super::gpu::{Nvidia, POLICY_MANUAL};
    use super::hwmon::Hwmon;
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    struct Paths {
        dir: PathBuf,
    }

    impl Paths {
        fn new(test: &str) -> Paths {
            let dir =
                std::env::temp_dir().join(format!("rgbgui-fand-h-{}-{test}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Paths { dir }
        }
        fn state(&self) -> PathBuf {
            self.dir.join("state")
        }
        fn conf(&self) -> PathBuf {
            self.dir.join("fans.conf")
        }
    }

    impl Drop for Paths {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn fan0() -> String {
        format!("nvml@{PCI}/fan0")
    }

    fn helper(g: &FakeGpu, p: &Paths) -> Helper {
        Helper::start(
            vec![Box::new(Nvidia::new(g.clone()))],
            &p.state(),
            &p.conf(),
        )
    }

    /// Has no fans; notes whether the helper is idle.
    struct Pace(Rc<Cell<bool>>);
    impl Backend for Pace {
        fn owns(&self, _: &str) -> bool {
            false
        }
        fn fans(&mut self) -> Vec<(String, FanKind)> {
            Vec::new()
        }
        fn sensors(&mut self) -> Vec<Sensor> {
            Vec::new()
        }
        fn read(&mut self, id: &str, _: Option<u8>) -> io::Result<FanReading> {
            Err(io::Error::other(id))
        }
        fn save(&mut self, id: &str) -> io::Result<String> {
            Err(io::Error::other(id))
        }
        fn set(&mut self, id: &str, _: u8) -> io::Result<()> {
            Err(io::Error::other(id))
        }
        fn restore(&mut self, id: &str, _: &str) -> io::Result<()> {
            Err(io::Error::other(id))
        }
        fn idle(&mut self, idle: bool) {
            self.0.set(idle);
        }
    }

    /// #902: idle only without a curve that runs or waits, and no longer from the pick on.
    #[test]
    fn the_helper_is_idle_only_while_no_curve_runs_or_waits() {
        let (g, p) = (FakeGpu::new(50), Paths::new("idle"));
        let idle = Rc::new(Cell::new(false));
        let start = || {
            let pace = Pace(idle.clone());
            let gpu = Nvidia::new(g.clone());
            Helper::start(vec![Box::new(gpu), Box::new(pace)], &p.state(), &p.conf())
        };
        let mut h = start();
        h.tick(0.0);
        assert!(idle.get(), "nothing picked yet");
        assert!(h.handle(&curve_req()).contains(r#""ok":true"#));
        assert!(!idle.get(), "before its first step");
        run_for(&mut h, 1..20);
        assert!(!idle.get(), "running");
        // unreadable for a moment: handed back, but it waits to be taken again
        g.s.borrow_mut().fail = true;
        h.tick(20.0);
        g.s.borrow_mut().fail = false;
        assert!(!run_for(&mut h, 21..23) && !idle.get(), "paused");
        h.release(&fan0()).unwrap();
        h.tick(23.0);
        assert!(idle.get(), "on Automatic");
        drop(h);
        // a curve whose sensor isn't there (yet)
        let line = format!("{}\tnvml@{PCI}/gone\t0\t40:30 70:80\n", fan0());
        fs::write(p.conf(), line).unwrap();
        let mut h = start();
        h.tick(0.0);
        assert!(!idle.get(), "waits for its sensor");
    }

    /// What the page shows for the first fan.
    fn note(h: &mut Helper) -> String {
        let note = &h.status()["fans"][0]["note"];
        note.as_str().unwrap_or_default().into()
    }

    fn curve_req() -> String {
        format!(
            r#"{{"cmd":"set-curve","channel":"{}","sensor":"nvml@{PCI}/temp","points":[[40,30],[70,80]]}}"#,
            fan0()
        )
    }

    /// Anyone can name a program `fancontrol`; only root's own programs count (#366).
    #[test]
    fn only_a_system_service_counts_as_another_talker() {
        let p = Paths::new("talkers");
        let process = |pid: &str, name: &str, cgroup: &[u8]| {
            let dir = p.dir.join(pid);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("comm"), format!("{name}\n")).unwrap();
            fs::write(dir.join("cgroup"), [cgroup, b"\n"].concat()).unwrap();
        };
        let user = "0::/user.slice/user-1001.slice";
        let not_it = [
            format!("{user}/session-3.scope"),
            // a user's own service, and names that only end like the system's
            format!("{user}/user@1001.service/app.slice/fancontrol.service"),
            format!("{user}/user@1001.service/system.slice/fancontrol.service"),
            format!("{user}/user@1001.service/x:/system.slice/fancontrol.service"),
            // another service's
            "0::/system.slice/cron.service".into(),
            "0::/system.slice/coolercontrold.service".into(),
            "0::/system.slice/fancontrol.service.d".into(),
            // containers: Docker, Podman, systemd-nspawn, and a system in one
            "0::/system.slice/docker-0123abcd.scope".into(),
            "0::/machine.slice/libpod-0123abcd.scope/container".into(),
            "0::/machine.slice/systemd-nspawn@x.service/payload/system.slice/fancontrol.service"
                .into(),
            "0::/".into(),
            "".into(),
        ];
        for (i, cgroup) in not_it.iter().enumerate() {
            process(&(20 + i).to_string(), "fancontrol", cgroup.as_bytes());
        }
        process("50", "fancontrol", b"0::/user.slice/\xff\xfe");
        process("51", "sshd", b"0::/system.slice/fancontrol.service");
        let own = std::process::id().to_string();
        process(&own, "rgbgui-fand", b"0::/system.slice/rgbgui-fand.service");
        process("self", "fancontrol", b"0::/system.slice/fancontrol.service"); // no process id
        assert_eq!(other_talkers(&p.dir), (vec![], vec![]));

        // the packages of Arch, Fedora, Debian and Ubuntu, and CoolerControl's
        process("60", "fancontrol", b"0::/system.slice/fancontrol.service");
        process(
            "61",
            "fancontrol",
            b"0::/system.slice/fancontrol.service/main",
        );
        let cooler = "0::/system.slice/coolercontrold.service";
        process("62", "coolercontrold", cooler.as_bytes());
        let (found, unsure) = other_talkers(&p.dir);
        assert_eq!(found, ["coolercontrold", "fancontrol"]);
        assert!(unsure.is_empty(), "{unsure:?}");
        fs::remove_dir_all(p.dir.join("62")).unwrap();
        // systemd's line among cgroup v1's
        let v1 = "4:memory:/system.slice\n1:name=systemd:/system.slice/coolercontrold.service";
        process("63", "coolercontrold", v1.as_bytes());
        assert_eq!(other_talkers(&p.dir).0, ["coolercontrold", "fancontrol"]);
    }

    #[test]
    fn a_fan_program_whose_cgroup_cant_be_read_counts_and_is_logged() {
        let p = Paths::new("talkers-unsure");
        let dir = p.dir.join("70");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("comm"), "fancontrol\n").unwrap();
        for missing in [true, false] {
            if !missing {
                fs::create_dir(dir.join("cgroup")).unwrap(); // reading a folder fails
            }
            let (found, unsure) = other_talkers(&p.dir);
            assert_eq!(found, ["fancontrol"]);
            assert_eq!(unsure.len(), 1);
            let said = "process 70 counts as fancontrol's service, as its cgroup can't be read: ";
            assert!(unsure[0].starts_with(said), "{unsure:?}");
        }
        fs::remove_file(dir.join("comm")).unwrap(); // ended while we looked
        assert_eq!(other_talkers(&p.dir), (vec![], vec![]));

        // a user's, in groups nested so deep that the kernel says "File name too long"
        fs::write(dir.join("comm"), "fancontrol\n").unwrap();
        fs::remove_dir(dir.join("cgroup")).unwrap();
        std::os::unix::fs::symlink("x".repeat(300), dir.join("cgroup")).unwrap();
        let error = fs::read(dir.join("cgroup")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENAMETOOLONG));
        assert_eq!(other_talkers(&p.dir), (vec![], vec![]));
    }

    #[test]
    fn the_state_is_on_disk_before_the_first_write_and_gone_after_release() {
        let (g, p) = (FakeGpu::new(50), Paths::new("state"));
        let mut h = helper(&g, &p);
        assert!(h.handle(&curve_req()).contains(r#""ok":true"#));
        assert_eq!(
            fs::read_to_string(p.state()).unwrap(),
            format!("{}\tdefault\n", fan0())
        );
        assert!(
            g.s.borrow().writes.is_empty(),
            "nothing is written before the first tick"
        );
        h.tick(0.0);
        assert_eq!(
            g.s.borrow().writes,
            [format!("SetFanSpeed_v2({PCI}, 0, 100)")]
        );
        assert!(
            h.handle(&format!(r#"{{"cmd":"release","channel":"{}"}}"#, fan0()))
                .contains("true")
        );
        assert_eq!(
            g.s.borrow().writes.last().unwrap(),
            &format!("SetDefaultFanSpeed_v2({PCI}, 0)")
        );
        assert_eq!(fs::read_to_string(p.state()).unwrap(), "");
        assert_eq!(fs::read_to_string(p.conf()).unwrap(), "");
    }

    /// Ticks once a second through `seconds`; whether the fan is under its curve at the end.
    fn run_for(h: &mut Helper, seconds: std::ops::Range<u32>) -> bool {
        seconds.for_each(|t| h.tick(f64::from(t)));
        h.ctl.fans().contains_key(&fan0())
    }

    /// #561: the card can't be read for 2 s. The fan gets its curve back 30 s after that, three
    /// times at most, and the user's own pick starts over.
    #[test]
    fn a_fan_gets_its_curve_back_after_a_short_read_error() {
        let (g, p) = (FakeGpu::new(50), Paths::new("read-error"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        let error = |h: &mut Helper, t: u32| {
            assert!(run_for(h, t..t + 20), "{t}: under its curve");
            g.s.borrow_mut().fail = true;
            assert!(!run_for(h, t + 20..t + 22));
            g.s.borrow_mut().fail = false;
            assert!(!run_for(h, t + 22..t + 51), "{t}: too early");
            assert_eq!(g.s.borrow().fans[0], (0, 40), "{t}: the card has it");
        };
        for t in [0, 100, 200] {
            error(&mut h, t);
            assert!(run_for(&mut h, t + 51..t + 100), "{t}: {:?}", h.notes);
            assert_eq!(h.ctl.fans()[&fan0()].phase, Phase::Running);
        }
        error(&mut h, 300);
        assert!(!run_for(&mut h, 351..1000), "a failing card is left alone");
        assert_eq!(note(&mut h), format!("can't read the fan back{AGAIN}"));
        h.handle(&curve_req());
        error(&mut h, 1000);
        assert!(run_for(&mut h, 1051..1100), "picked again: starts over");
        // kept for an hour: the earlier errors don't count any more
        for t in [1100, 1200, 4900, 5000] {
            error(&mut h, t);
            assert!(run_for(&mut h, t + 51..t + 100), "{t}");
            run_for(&mut h, 1300..if t == 1200 { 4900 } else { 0 });
        }
    }

    /// #561: a fan is only taken back for a reason that has passed.
    #[test]
    fn a_fan_stays_with_who_took_it_or_with_the_card_when_it_ignores_writes() {
        let (g, p) = (FakeGpu::new(50), Paths::new("not-back"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        run_for(&mut h, 0..20);
        g.s.borrow_mut().fail = true;
        run_for(&mut h, 20..22);
        g.s.borrow_mut().fail = false;
        run_for(&mut h, 22..30);
        g.s.borrow_mut().fans[0] = (POLICY_MANUAL, 70); // another program, while it waits
        assert!(!run_for(&mut h, 30..200));
        assert_eq!(g.s.borrow().fans[0], (POLICY_MANUAL, 70));
        assert!(note(&mut h).ends_with("left as that program set it"));

        let (g, p) = (FakeGpu::new(50), Paths::new("no-effect"));
        g.s.borrow_mut().stuck = true;
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        assert!(!run_for(&mut h, 0..200));
        let writes = g.s.borrow().writes.len();
        assert!(!run_for(&mut h, 200..400));
        assert_eq!(g.s.borrow().writes.len(), writes, "not tried again");
        assert!(note(&mut h).ends_with(AGAIN), "{:?}", h.notes);

        // the card is well again, but its state can't be saved, so no try works
        let (g, p) = (FakeGpu::new(50), Paths::new("no-try-works"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        run_for(&mut h, 0..20);
        g.s.borrow_mut().fail = true;
        run_for(&mut h, 20..22);
        g.s.borrow_mut().fail = false;
        run_for(&mut h, 22..30);
        fs::create_dir(p.state().with_extension("tmp")).unwrap();
        run_for(&mut h, 30..110);
        assert_eq!(note(&mut h), "can't read the fan back", "a try is left");
        assert!(!run_for(&mut h, 110..200));
        assert_eq!(note(&mut h), format!("can't read the fan back{AGAIN}"));
    }

    /// #561: a fan that already ran at the top can't be checked while its card is too hot, as it
    /// has to stay at 100 %. It gets its curve back once the card has been cooler for 30 s.
    #[test]
    fn a_fan_that_couldnt_be_checked_in_the_heat_is_checked_again_later() {
        let (g, p) = (FakeGpu::new(86), Paths::new("hot-top"));
        g.s.borrow_mut().fans[0] = (POLICY_MANUAL, 100);
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        let slowed = || g.s.borrow().writes.iter().any(|w| !w.ends_with("0, 100)"));
        assert!(run_for(&mut h, 0..10) && !slowed(), "100 % all the time");
        assert!(!run_for(&mut h, 10..60), "still hot");
        assert!(h.notes[&fan0()].starts_with("couldn't be checked"));
        g.s.borrow_mut().temp = 80; // below the limit, but not cool yet
        assert!(!run_for(&mut h, 60..100));
        g.s.borrow_mut().temp = 75;
        assert!(!run_for(&mut h, 100..130));
        assert!(run_for(&mut h, 130..150), "{:?}", h.notes);
        assert_eq!(h.ctl.fans()[&fan0()].phase, Phase::Running);
    }

    /// #561: the heat isn't forgotten with a read error: no fan is slowed at 80 °C after a failsafe.
    #[test]
    fn a_read_error_doesnt_end_the_failsafe_early() {
        let (g, p) = (FakeGpu::new(50), Paths::new("hot-error"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        run_for(&mut h, 0..20);
        g.s.borrow_mut().temp = 86;
        run_for(&mut h, 20..25);
        g.s.borrow_mut().temp = 80;
        run_for(&mut h, 25..60);
        assert_eq!(g.s.borrow().fans[0], (POLICY_MANUAL, 100));
        g.s.borrow_mut().fail = true;
        run_for(&mut h, 60..62);
        g.s.borrow_mut().fail = false;
        assert!(
            !run_for(&mut h, 62..200),
            "left to the card until it's cool"
        );
        g.s.borrow_mut().temp = 75;
        assert!(run_for(&mut h, 200..240));
    }

    /// #561: a fan is taken and written in one round, so a program that takes it before that isn't
    /// overwritten. A card that says "manual" for a moment after the hand-back is no such program.
    #[test]
    fn a_fan_is_taken_back_in_one_round_and_not_in_the_one_that_handed_it_back() {
        let (g, p) = (FakeGpu::new(50), Paths::new("one-round"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        run_for(&mut h, 0..20);
        g.s.borrow_mut().fail_speed = true;
        g.s.borrow_mut().slow_default = true;
        assert!(!run_for(&mut h, 20..21));
        g.s.borrow_mut().fail_speed = false;
        assert!(!run_for(&mut h, 21..23)); // still "manual" for two rounds
        g.s.borrow_mut().fans[0] = (0, 40); // now the hand-back shows
        let taken = (23..60).find(|t| run_for(&mut h, *t..*t + 1));
        assert_eq!(taken, Some(53), "{:?}", h.notes);
        assert_eq!(
            g.s.borrow().fans[0],
            (POLICY_MANUAL, 100),
            "written at once"
        );
    }

    /// A card that stays "manual" after the hand-back is another program's, from the fourth round on.
    #[test]
    fn a_fan_that_stays_manual_after_a_hand_back_is_left_to_another_program() {
        let (g, p) = (FakeGpu::new(50), Paths::new("stays-manual"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        run_for(&mut h, 0..20);
        g.s.borrow_mut().fail_speed = true;
        g.s.borrow_mut().slow_default = true;
        assert!(!run_for(&mut h, 20..21));
        g.s.borrow_mut().fail_speed = false;
        g.s.borrow_mut().writes.clear();
        let mut blamed = |t| {
            run_for(&mut h, t..t + 1);
            note(&mut h).contains("another program changed this fan")
        };
        assert_eq!((21..60).find(|t| blamed(*t)), Some(24));
        assert!(!run_for(&mut h, 25..90));
        assert_eq!(g.s.borrow().writes, [""; 0], "left alone");
    }

    /// The next save hangs until something opens the pipe, and then fails: it can't be synced.
    fn hang_saves(p: &Paths) -> PathBuf {
        let pipe = p.conf().with_extension("tmp");
        let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: a valid path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        pipe
    }

    /// Ends the hanging save; the ones after it get the disk.
    fn free_saves(pipe: &Path) -> fs::File {
        let aside = pipe.with_extension("aside");
        fs::rename(pipe, &aside).unwrap();
        fs::File::options()
            .read(true)
            .write(true)
            .open(aside)
            .unwrap()
    }

    /// #930: while the disk hangs, the fans follow their curves and can be handed back, and the
    /// answers say that nothing is kept yet, "not controlled" included. Its error comes late.
    #[test]
    fn a_hanging_save_holds_up_no_fan() {
        let (g, p) = (FakeGpu::new(50), Paths::new("hangs"));
        let mut h = helper(&g, &p);
        h.saver.wait = Duration::from_millis(50);
        let pipe = hang_saves(&p);
        let not_yet = |r: String| assert!(r.contains("isn't kept yet"), "{r}");
        not_yet(h.handle(&curve_req()));
        assert!(run_for(&mut h, 0..20), "under its curve");
        assert_eq!(h.status()["fans"][0]["phase"], "running");
        g.s.borrow_mut().temp = 95;
        run_for(&mut h, 20..23);
        assert_eq!(g.s.borrow().fans[0], (POLICY_MANUAL, 100), "failsafe");
        let release = json!({"cmd": "release", "channel": fan0()}).to_string();
        not_yet(h.handle(&release));
        assert_eq!(g.s.borrow().fans[0], (0, 40), "handed back");
        not_yet(h.handle(&release));
        assert_eq!(h.status()["unsaved"], true);
        assert!(!h.take_log().iter().any(|l| l.contains("can't save")));

        let _disk = free_saves(&pipe);
        for t in 23.. {
            assert!(t < 2000, "never saved");
            std::thread::sleep(Duration::from_millis(5));
            h.tick(f64::from(t));
            if h.status()["unsaved"] == false {
                break;
            }
        }
        assert_eq!(fs::read_to_string(p.conf()).unwrap(), "");
        assert!(h.take_log().iter().any(|l| l.contains("can't save")));
        assert!(h.handle(&release).contains("not controlled"));
    }

    /// #930: the last of quick picks is what's on the disk once the helper has ended, however
    /// long that takes, and the fans don't wait for it.
    #[test]
    fn the_end_waits_for_the_last_save_but_hands_the_fans_back_first() {
        let (g, p) = (FakeGpu::new(50), Paths::new("last-save"));
        let mut h = helper(&g, &p);
        h.saver.wait = Duration::from_millis(50);
        let pipe = hang_saves(&p);
        for to in ["80", "90", "70"] {
            let r = h.handle(&curve_req().replace("[70,80]", &format!("[70,{to}]")));
            assert!(r.contains("isn't kept yet"), "{r}");
        }
        run_for(&mut h, 0..3);
        let state = p.state();
        let disk = std::thread::spawn(move || {
            let back = (0..500).any(|_| {
                std::thread::sleep(Duration::from_millis(10));
                fs::read_to_string(&state).unwrap().is_empty()
            });
            (back, free_saves(&pipe))
        });
        drop(h);
        let conf = fs::read_to_string(p.conf()).unwrap();
        assert!(conf.contains("40:30 70:70"), "{conf}");
        assert!(disk.join().unwrap().0, "still held during the save");
    }

    /// #929: a save waits for the disk, so the fan has to be handed back before it. Here the save
    /// hangs until the state file shows the hand-back, and then fails: a pipe can't be synced.
    #[test]
    fn automatic_hands_the_fan_back_before_it_saves() {
        for cmd in ["release", "release-all"] {
            let (g, p) = (FakeGpu::new(50), Paths::new(&format!("before-{cmd}")));
            let mut h = helper(&g, &p);
            h.handle(&curve_req());
            run_for(&mut h, 0..20);
            let pipe = hang_saves(&p);
            let state = p.state();
            let disk = std::thread::spawn(move || {
                let back = (0..200).any(|_| {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    fs::read_to_string(&state).unwrap().is_empty()
                });
                let end = fs::File::options().read(true).write(true).open(pipe);
                (back, end.unwrap()) // the save goes on
            });
            let r = h.handle(&json!({"cmd": cmd, "channel": fan0()}).to_string());
            assert!(disk.join().unwrap().0, "{cmd}: still held during the save");
            assert_eq!(g.s.borrow().fans[0], (0, 40), "{cmd}");
            assert!(r.contains("isn't kept"), "{cmd}: {r}");
        }
    }

    /// #848: another program left the fan at a fixed speed. The helper lets it be, until the user
    /// picks Automatic; the card's own fan is never written.
    #[test]
    fn automatic_takes_a_fan_back_from_another_program() {
        let (g, p) = (FakeGpu::new(50), Paths::new("held"));
        g.s.borrow_mut().fans[0] = (POLICY_MANUAL, 35);
        let mut h = helper(&g, &p);
        run_for(&mut h, 0..5);
        let automatic = |h: &mut Helper| {
            let status = h.status();
            [0, 1].map(|i| status["fans"][i]["automatic"].clone())
        };
        assert_eq!(automatic(&mut h), [json!(false), json!(true)]);
        let release = |fan| format!(r#"{{"cmd":"release","channel":"nvml@{PCI}/fan{fan}"}}"#);
        assert!(h.handle(&release(1)).contains("not controlled"));
        assert!(g.s.borrow().writes.is_empty(), "left alone until now");
        assert!(h.handle(&release(0)).contains(r#""ok":true"#));
        assert!(h.handle(&release(0)).contains("not controlled"), "once");
        run_for(&mut h, 5..10);
        assert_eq!(
            g.s.borrow().writes,
            [format!("SetDefaultFanSpeed_v2({PCI}, 0)")]
        );
        assert_eq!(automatic(&mut h), [json!(true), json!(true)]);
        g.s.borrow_mut().fans[0] = (POLICY_MANUAL, 35);
        g.s.borrow_mut().fail = true;
        assert!(
            h.handle(&release(0)).contains("not controlled"),
            "unreadable"
        );
    }

    /// #868: "released" stands for a card that still says "manual" for a moment. Once it says
    /// "automatic", the note goes, so that another program's hold shows.
    #[test]
    fn the_note_on_a_hand_back_goes_once_the_card_says_automatic() {
        let (g, p) = (FakeGpu::new(50), Paths::new("note-goes"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        run_for(&mut h, 0..20);
        g.s.borrow_mut().slow_default = true;
        h.release(&fan0()).unwrap();
        let shown = |h: &mut Helper| {
            let fan = h.status()["fans"][0].take();
            (fan["automatic"].clone(), fan["note"].clone())
        };
        for _ in 0..2 {
            assert_eq!(shown(&mut h), (Value::Null, json!("released")));
        }
        g.s.borrow_mut().fans[0] = (0, 40); // now the hand-back shows
        h.status();
        assert_eq!(shown(&mut h), (json!(true), Value::Null));
        g.s.borrow_mut().fans[0] = (POLICY_MANUAL, 35);
        assert_eq!(shown(&mut h), (json!(false), Value::Null));
    }

    /// #892: another program can take the fan before the card has said "automatic". It shows a
    /// few seconds later, and a start's own hand-back never passes for another program.
    #[test]
    fn another_program_shows_even_if_the_card_never_said_automatic() {
        let (g, p) = (FakeGpu::new(50), Paths::new("never-automatic"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        run_for(&mut h, 0..20);
        g.s.borrow_mut().slow_default = true;
        h.release(&fan0()).unwrap();
        let automatic = |h: &mut Helper| h.status()["fans"][0]["automatic"].take();
        assert_eq!(automatic(&mut h), Value::Null);
        run_for(&mut h, 20..20 + u32::from(HAND_BACK_SHOWS));
        assert_eq!(automatic(&mut h), json!(false));
        assert_eq!(note(&mut h), "");

        drop(h);
        fs::write(p.state(), format!("{}\tdefault\n", fan0())).unwrap();
        assert_eq!(automatic(&mut helper(&g, &p)), Value::Null);
    }

    #[test]
    fn dropping_the_helper_hands_back_but_keeps_the_curve() {
        let (g, p) = (FakeGpu::new(50), Paths::new("drop"));
        {
            let mut h = helper(&g, &p);
            h.handle(&curve_req());
            h.tick(0.0);
        }
        assert_eq!(
            g.s.borrow().fans[0],
            (0, 40),
            "back to the driver's control"
        );
        assert_eq!(fs::read_to_string(p.state()).unwrap(), "");
        assert!(fs::read_to_string(p.conf()).unwrap().starts_with(&fan0()));
        // the next start takes it again and proves it anew
        let mut h = helper(&g, &p);
        h.tick(10.0);
        assert_eq!(g.s.borrow().fans[0], (POLICY_MANUAL, 100));
    }

    #[test]
    fn a_panic_unwinding_through_the_helper_hands_the_fans_back() {
        let (g, p) = (FakeGpu::new(50), Paths::new("panic"));
        let g2 = g.clone();
        let (state, conf) = (p.state(), p.conf());
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let mut h = Helper::start(vec![Box::new(Nvidia::new(g2))], &state, &conf);
            h.handle(&curve_req());
            h.tick(0.0);
            panic!("boom");
        }));
        assert!(r.is_err());
        assert_eq!(g.s.borrow().fans[0], (0, 40));
        assert_eq!(fs::read_to_string(p.state()).unwrap(), "");
    }

    #[test]
    fn restore_after_a_kill_reads_the_state_file() {
        let (g, p) = (FakeGpu::new(50), Paths::new("kill"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        h.tick(0.0);
        std::mem::forget(h); // SIGKILL: no Drop
        assert_eq!(g.s.borrow().fans[0], (POLICY_MANUAL, 100));
        let mut b: Vec<Box<dyn Backend>> = vec![Box::new(Nvidia::new(g.clone()))];
        assert!(restore_file(&mut b, &p.state()).unwrap().is_empty());
        assert_eq!(g.s.borrow().fans[0], (0, 40));
        assert_eq!(fs::read_to_string(p.state()).unwrap(), "");
        // and the next start hands back anything left, before anything else
        fs::write(p.state(), format!("{}\tdefault\n", fan0())).unwrap();
        g.s.borrow_mut().fans[0] = (POLICY_MANUAL, 33);
        let mut h = helper(&g, &p);
        assert_eq!(g.s.borrow().fans[0], (0, 40));
        h.tick(0.0);
        assert_eq!(
            g.s.borrow().fans[0],
            (POLICY_MANUAL, 100),
            "re-taken from fans.conf, proving"
        );
        drop(h);
        assert_eq!(g.s.borrow().fans[0], (0, 40));
    }

    /// uninstall.sh runs --restore whether or not the helper ever ran.
    #[test]
    fn restore_with_no_state_file_has_nothing_to_do() {
        let p = Paths::new("nostate");
        let missing = p.dir.join("no-run-dir/state");
        let mut b: Vec<Box<dyn Backend>> = vec![Box::new(Nvidia::new(FakeGpu::new(50)))];
        assert!(restore_file(&mut b, &missing).unwrap().is_empty());
        assert!(!missing.exists());
    }

    #[test]
    fn a_crash_mid_write_leaves_a_whole_state_file() {
        let p = Paths::new("atomic");
        fs::write(p.state(), "a\tdefault\n").unwrap();
        // a temp file a crash left behind is never read
        fs::write(p.state().with_extension("tmp"), "b\tdef").unwrap();
        let text = read_text(&p.state()).unwrap();
        assert_eq!(State::parse(&p.state(), &text).0.saved.len(), 1);
        write_atomic(&p.state(), "c\tdefault\n").unwrap();
        assert_eq!(fs::read_to_string(p.state()).unwrap(), "c\tdefault\n");
        // never in place: without its temp file a write fails, and the old text stays (#713)
        fs::create_dir(p.state().with_extension("tmp")).unwrap();
        write_atomic(&p.state(), "d\tdefault\n").unwrap_err();
        assert_eq!(fs::read_to_string(p.state()).unwrap(), "c\tdefault\n");
    }

    #[test]
    fn a_lost_card_keeps_the_entry_and_is_restored_once_it_answers() {
        let (g, p) = (FakeGpu::new(50), Paths::new("failrestore"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        h.tick(0.0);
        // the card stops answering: the read fails, the fan is released, the restore fails
        g.s.borrow_mut().fail = true;
        h.tick(1.0);
        assert!(h.ctl.fans().is_empty());
        assert!(fs::read_to_string(p.state()).unwrap().contains(&fan0()));
        assert!(h.stranded[&fan0()].starts_with("restore failed"));
        // retried while running, not only at exit, and the page hears of it (#492)
        g.s.borrow_mut().fail = false;
        h.tick(2.0);
        assert_eq!(fs::read_to_string(p.state()).unwrap(), "");
        assert_eq!(g.s.borrow().fans[0], (0, 40));
        assert_eq!(note(&mut h), "can't read the fan back", "the reason (#767)");
        // the same when "release-all" is what hands it back
        h.handle(&curve_req());
        h.tick(3.0);
        g.s.borrow_mut().fail = true;
        h.tick(4.0);
        assert!(h.stranded[&fan0()].starts_with("restore failed"));
        g.s.borrow_mut().fail = false;
        h.handle(r#"{"cmd":"release-all"}"#);
        assert_eq!(g.s.borrow().fans[0], (0, 40));
        assert_eq!(note(&mut h), "", "no curve, no reason");
    }

    #[test]
    fn a_failed_restore_falls_back_to_full_speed_and_keeps_the_original_state() {
        let (g, p) = (FakeGpu::new(50), Paths::new("fallback"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        for t in 0..=12 {
            h.tick(t as f64);
        }
        assert_eq!(
            g.s.borrow().fans[0],
            (POLICY_MANUAL, 47),
            "settled below full speed"
        );
        g.s.borrow_mut().fail_default = true;
        assert!(
            h.handle(&format!(r#"{{"cmd":"release","channel":"{}"}}"#, fan0()))
                .contains("true")
        );
        assert_eq!(
            g.s.borrow().fans[0],
            (POLICY_MANUAL, 100),
            "left at full speed"
        );
        assert_eq!(
            g.s.borrow().writes.last().unwrap(),
            &format!("SetFanSpeed_v2({PCI}, 0, 100)")
        );
        let entry = format!("{}\tdefault\n", fan0());
        assert_eq!(fs::read_to_string(p.state()).unwrap(), entry);
        // still failing a second later: no new log line
        h.take_log();
        h.tick(13.0);
        assert!(h.take_log().is_empty());
        // re-enabled meanwhile: the kept entry is the original, never our manual state
        h.handle(&curve_req());
        assert_eq!(fs::read_to_string(p.state()).unwrap(), entry);
        g.s.borrow_mut().fail_default = false;
        drop(h);
        assert_eq!(g.s.borrow().fans[0], (0, 40));
        assert_eq!(fs::read_to_string(p.state()).unwrap(), "");
    }

    #[test]
    fn restore_after_a_kill_falls_back_to_full_speed_and_keeps_the_entry() {
        let (g, p) = (FakeGpu::new(50), Paths::new("killfallback"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        for t in 0..=12 {
            h.tick(t as f64);
        }
        std::mem::forget(h); // SIGKILL at 47 %
        g.s.borrow_mut().fail_default = true;
        let mut b: Vec<Box<dyn Backend>> = vec![Box::new(Nvidia::new(g.clone()))];
        assert_eq!(restore_file(&mut b, &p.state()).unwrap().len(), 1);
        assert_eq!(g.s.borrow().fans[0], (POLICY_MANUAL, 100));
        assert_eq!(
            g.s.borrow().writes.last().unwrap(),
            &format!("SetFanSpeed_v2({PCI}, 0, 100)")
        );
        assert!(fs::read_to_string(p.state()).unwrap().contains(&fan0()));
    }

    #[test]
    fn releasing_a_fan_already_let_go_drops_its_curve() {
        let (g, p) = (FakeGpu::new(50), Paths::new("releaselet"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        h.tick(0.0);
        h.tick(1.0);
        g.s.borrow_mut().fans[0] = (POLICY_MANUAL, 70); // another program
        h.tick(2.0);
        assert!(h.ctl.fans().is_empty(), "forgotten");
        assert_eq!(g.s.borrow().fans[0], (POLICY_MANUAL, 70), "left alone");
        let r = h.handle(&format!(r#"{{"cmd":"release","channel":"{}"}}"#, fan0()));
        assert!(r.contains("true"), "{r}");
        assert_eq!(fs::read_to_string(p.conf()).unwrap(), "");
        // the user asked for automatic, whoever set it last (#409)
        assert_eq!(g.s.borrow().fans[0], (0, 40), "handed back");
        assert_eq!(fs::read_to_string(p.state()).unwrap(), "");
        drop(h);
        let mut h = helper(&g, &p);
        h.tick(10.0);
        assert_eq!(g.s.borrow().fans[0], (0, 40), "not taken back");
    }

    #[test]
    fn curves_that_cant_be_taken_back_at_start_stay_and_are_retried() {
        let (g, p) = (FakeGpu::new(50), Paths::new("pending"));
        let line = |fan: &str| format!("nvml@{PCI}/{fan}\tnvml@{PCI}/temp\t0\t40:30 70:80\n");
        let other = "nvml@0000:02:00.0/fan0\tnvml@0000:02:00.0/temp\t0\t40:30\n".to_string();
        fs::write(p.conf(), format!("{}{}{other}", line("fan0"), line("fan1"))).unwrap();
        g.s.borrow_mut().fail = true; // NVML not up yet at boot
        let mut h = helper(&g, &p);
        assert!(h.ctl.fans().is_empty());
        g.s.borrow_mut().fail = false;
        // a curve set meanwhile doesn't drop the pending ones from the file
        h.handle(&curve_req());
        let conf = fs::read_to_string(p.conf()).unwrap();
        assert!(
            conf.contains(&line("fan1")) && conf.contains(&other),
            "{conf}"
        );
        h.tick(10.0);
        assert_eq!(h.ctl.fans().len(), 2, "fan1 taken back on the retry");
        // the card that isn't there stays pending until released by name
        assert!(fs::read_to_string(p.conf()).unwrap().contains(&other));
        h.handle(r#"{"cmd":"release","channel":"nvml@0000:02:00.0/fan0"}"#);
        assert!(!fs::read_to_string(p.conf()).unwrap().contains(&other));
    }

    /// #409: with its state not on disk nothing is written, so it isn't reported as done.
    #[test]
    fn a_hand_back_that_cant_be_made_says_so_and_can_be_tried_again() {
        let (g, p) = (FakeGpu::new(50), Paths::new("unmade"));
        let run = p.dir.join("run");
        fs::create_dir(&run).unwrap();
        let gpu = vec![Box::new(Nvidia::new(g.clone())) as Box<dyn Backend>];
        let mut h = Helper::start(gpu, &run.join("state"), &p.conf());
        h.handle(&curve_req());
        h.tick(0.0);
        h.tick(1.0);
        g.s.borrow_mut().fans[0] = (POLICY_MANUAL, 33); // another program
        h.tick(2.0);
        fs::remove_dir_all(&run).unwrap();
        let release = format!(r#"{{"cmd":"release","channel":"{}"}}"#, fan0());
        for _ in 0..2 {
            let r = h.handle(&release);
            assert!(r.contains("can't save its state"), "{r}");
            assert_eq!(g.s.borrow().fans[0], (POLICY_MANUAL, 33));
        }
        fs::create_dir(&run).unwrap();
        assert!(h.handle(&release).contains(r#""ok":true"#));
        assert_eq!(g.s.borrow().fans[0], (0, 40), "handed back");
        assert!(h.handle(&release).contains("not controlled"));
    }

    /// #409: a full disk, say. The change works, and the user learns that it won't last.
    #[test]
    fn a_change_that_cant_be_saved_is_made_and_says_so() {
        let (g, p) = (FakeGpu::new(50), Paths::new("unsaved"));
        let conf = p.dir.join("not-there/fans.conf");
        let mut h = Helper::start(vec![Box::new(Nvidia::new(g.clone()))], &p.state(), &conf);
        let unsaved = |r: String| {
            assert!(
                r.contains(r#""ok":false"#) && r.contains("isn't kept"),
                "{r}"
            );
        };
        unsaved(h.handle(&curve_req()));
        h.tick(0.0);
        assert_eq!(g.s.borrow().fans[0], (POLICY_MANUAL, 100), "taken");
        let release = format!(r#"{{"cmd":"release","channel":"{}"}}"#, fan0());
        unsaved(h.handle(&release));
        assert_eq!(g.s.borrow().fans[0], (0, 40), "handed back");
        unsaved(h.handle(&release)); // the file may still have its old curve
        fs::create_dir(conf.parent().unwrap()).unwrap();
        assert!(h.handle(&release).contains("not controlled"));
        assert_eq!(fs::read_to_string(&conf).unwrap(), "", "saved on the way");
        fs::remove_dir_all(conf.parent().unwrap()).unwrap();
        unsaved(h.handle(&curve_req()));
        unsaved(h.handle(r#"{"cmd":"release-all"}"#));
        assert!(h.ctl.fans().is_empty());
        assert!(h.take_log().iter().any(|l| l.contains("can't save")));
    }

    /// #409: a damaged line costs itself, never the other curves, and the log names it.
    #[test]
    fn a_damaged_line_in_the_curves_file_leaves_the_other_curves_alone() {
        let (g, p) = (FakeGpu::new(50), Paths::new("damaged"));
        let line = |fan: u8| format!("nvml@{PCI}/fan{fan}\tnvml@{PCI}/temp\t0\t40:30 70:80\n");
        let text = [line(0).as_bytes(), b"nvml\xff@\n", line(1).as_bytes()].concat();
        fs::write(p.conf(), &text).unwrap();
        let mut h = helper(&g, &p);
        assert_eq!(h.ctl.fans().len(), 2);
        assert!(h.take_log().iter().any(|l| l.contains("bad line")));
        assert_eq!(
            fs::read(p.conf()).unwrap(),
            text,
            "the start changes nothing"
        );
        assert!(h.handle(&curve_req()).contains(r#""ok":true"#));
        let kept = fs::read_to_string(p.conf()).unwrap();
        assert!(kept.contains(&line(1)), "{kept}");
    }

    /// #409, and the page says so, also when the driver comes late, until the user picks a curve
    /// or Automatic. A file full of rubbish doesn't fill the log.
    #[test]
    fn a_fan_whose_line_cant_be_read_says_so() {
        let (g, p) = (FakeGpu::new(50), Paths::new("bad-note"));
        let line =
            |fan: u8, end: &str| format!("nvml@{PCI}/fan{fan}\tnvml@{PCI}/temp\t0\t40:30 {end}\n");
        let rubbish = format!("\x1b[31m{}\n", "x".repeat(5000)).repeat(100);
        fs::write(p.conf(), line(0, "70:75%") + &line(1, "70:80") + &rubbish).unwrap();
        let start = || {
            let mut h = Helper::start(Vec::new(), &p.state(), &p.conf());
            let gpu = g.clone();
            h.add_when_ready(move || Some(Box::new(Nvidia::new(gpu.clone()))));
            h.tick(10.0);
            assert_eq!(note(&mut h), BAD_NOTE);
            assert_eq!(h.ctl.fans().len(), 1, "the other fan has its curve");
            h
        };
        let mut h = start();
        let log = h.take_log().join("\n");
        assert!(
            log.contains("70:75%") && log.contains("ignored 81 more"),
            "{log}"
        );
        assert!(log.len() < 10_000 && !log.contains('\x1b'), "{log}");
        assert!(h.handle(&curve_req()).contains(r#""ok":true"#));
        assert_eq!(note(&mut h), "");
        drop(h);

        fs::write(p.conf(), line(0, "70:75%") + &line(1, "70:80")).unwrap();
        let release = format!(r#"{{"cmd":"release","channel":"{}"}}"#, fan0());
        let mut h = start();
        assert!(h.handle(&release).contains("not controlled"));
        assert_eq!(note(&mut h), "");
        assert_eq!(
            fs::read_to_string(p.conf()).unwrap(),
            line(1, "70:80"),
            "for good"
        );
        drop(h);

        // a change to the other fan writes the file without the bad line: the note goes too (#892)
        fs::write(p.conf(), line(0, "70:75%") + &line(1, "70:80")).unwrap();
        let mut h = start();
        h.release(&format!("nvml@{PCI}/fan1")).unwrap();
        assert_eq!(fs::read_to_string(p.conf()).unwrap(), "");
        assert_eq!(note(&mut h), "");
    }

    #[test]
    fn a_curve_that_follows_an_unknown_sensor_says_so_and_stays_in_the_file() {
        let (g, p) = (FakeGpu::new(50), Paths::new("bad-sensor"));
        let line = format!("{}\tnvml@{PCI}/tmep\x1b\t0\t40:30 70:80\n", fan0());
        fs::write(p.conf(), &line).unwrap();
        let mut h = helper(&g, &p);
        let shown = note(&mut h);
        assert!(
            shown.contains(r#"no sensor "nvml@"#) && shown.contains("tmep"),
            "{shown}"
        );
        assert!(!shown.contains('\x1b') && !h.take_log().join("").contains('\x1b'));
        assert_eq!(fs::read_to_string(p.conf()).unwrap(), line);
        assert!(h.handle(&curve_req()).contains(r#""ok":true"#));
        assert_eq!(note(&mut h), "");
    }

    /// #409: a curves file that can't be read isn't one without curves.
    #[test]
    fn a_curves_file_that_cant_be_read_is_never_overwritten() {
        let (g, p) = (FakeGpu::new(50), Paths::new("unread"));
        fs::create_dir(p.conf()).unwrap(); // reading it fails, also for root
        let mut h = helper(&g, &p);
        assert!(h.take_log().iter().any(|l| l.contains("can't read")));
        fs::remove_dir(p.conf()).unwrap();
        fs::write(p.conf(), "readable now, but not known to the helper").unwrap();
        let r = h.handle(&curve_req());
        assert!(r.contains("couldn't be read"), "{r}");
        assert_eq!(h.ctl.fans().len(), 1, "works all the same");
        assert!(
            fs::read_to_string(p.conf())
                .unwrap()
                .starts_with("readable now")
        );
    }

    /// #409: the other fans are handed back, and `--restore` doesn't call it a success.
    #[test]
    fn a_damaged_or_unreadable_state_file_is_reported() {
        let (g, p) = (FakeGpu::new(50), Paths::new("badstate"));
        let mut b: Vec<Box<dyn Backend>> = vec![Box::new(Nvidia::new(g.clone()))];
        g.s.borrow_mut().fans[0] = (POLICY_MANUAL, 33);
        let text = [b"\xff\n", format!("{}\tdefault\n", fan0()).as_bytes()].concat();
        fs::write(p.state(), text).unwrap();
        let failed = restore_file(&mut b, &p.state()).unwrap();
        assert!(
            matches!(&failed[..], [l] if l.contains("bad line")),
            "{failed:?}"
        );
        assert_eq!(g.s.borrow().fans[0], (0, 40), "handed back");
        fs::remove_file(p.state()).unwrap();
        fs::create_dir(p.state()).unwrap();
        assert!(restore_file(&mut b, &p.state()).is_err());
    }

    /// At boot, before the NVIDIA driver is up, there is no GPU backend at all (#301).
    #[test]
    fn a_saved_curve_waits_for_a_backend_that_comes_late() {
        let (g, p) = (FakeGpu::new(50), Paths::new("late"));
        let line = format!("{}\tnvml@{PCI}/temp\t0\t40:30 70:80\n", fan0());
        fs::write(p.conf(), &line).unwrap();
        let mut h = Helper::start(Vec::new(), &p.state(), &p.conf());
        let up = std::rc::Rc::new(std::cell::Cell::new(false));
        let (ready, gpu) = (up.clone(), g.clone());
        h.add_when_ready(move || {
            ready
                .get()
                .then(|| Box::new(Nvidia::new(gpu.clone())) as Box<dyn Backend>)
        });
        for t in 0..=20 {
            h.tick(f64::from(t));
        }
        assert!(h.ctl.fans().is_empty() && !p.state().exists());
        assert_eq!(fs::read_to_string(p.conf()).unwrap(), line, "kept");
        up.set(true);
        for t in 21..=30 {
            h.tick(f64::from(t));
        }
        assert!(h.ctl.fans().contains_key(&fan0()), "taken on the retry");
        assert_eq!(g.s.borrow().fans[0], (POLICY_MANUAL, 100), "proving");
        assert_eq!(fs::read_to_string(p.conf()).unwrap(), line);
        for t in 31..=50 {
            h.tick(f64::from(t));
        }
        assert_eq!(h.backends.len(), 1, "added once");
    }

    /// A crash left a fan manual, and the GPU comes late at the next start.
    #[test]
    fn a_fan_left_by_a_crash_waits_for_a_late_gpu_and_is_logged_once_handed_back() {
        let (g, p) = (FakeGpu::new(50), Paths::new("late-crash"));
        fs::write(p.state(), format!("{}\tdefault\n", fan0())).unwrap();
        let mut h = Helper::start(Vec::new(), &p.state(), &p.conf());
        let log = h.take_log().join("\n");
        assert!(
            !log.contains("handed back") && log.contains("entry kept"),
            "{log}"
        );
        assert!(fs::read_to_string(p.state()).unwrap().contains(&fan0()));
        let gpu = g.clone();
        h.add_when_ready(move || Some(Box::new(Nvidia::new(gpu.clone()))));
        h.tick(10.0);
        assert_eq!(
            h.take_log(),
            [format!("{}: handed back on a retry", fan0())]
        );
        assert_eq!(
            g.s.borrow().writes,
            [format!("SetDefaultFanSpeed_v2({PCI}, 0)")]
        );
        assert_eq!(fs::read_to_string(p.state()).unwrap(), "");
    }

    #[test]
    fn requests_are_checked() {
        let (g, p) = (FakeGpu::new(50), Paths::new("requests"));
        let mut h = helper(&g, &p);
        let bad = [
            "nope".to_string(),
            r#"{"cmd":"fly"}"#.into(),
            r#"{"cmd":"set-curve","channel":"nvml@x/fan0","sensor":"s","points":[[40,30]]}"#.into(),
            curve_req().replace(&format!("nvml@{PCI}/temp"), "nope"),
            curve_req().replace("[70,80]", "[70,180]"),
            r#"{"cmd":"release","channel":"x"}"#.into(),
        ];
        for req in bad {
            assert!(h.handle(&req).contains(r#""ok":false"#), "{req}");
        }
        assert!(g.s.borrow().writes.is_empty());
        let status: Value = serde_json::from_str(&h.handle(r#"{"cmd":"status"}"#)).unwrap();
        assert_eq!(status["result"]["fans"].as_array().unwrap().len(), 2);
        assert_eq!(status["result"]["note"], BEST_EFFORT);
    }

    #[test]
    fn a_hot_gpu_puts_every_controlled_fan_at_full_speed() {
        let (g, p) = (FakeGpu::new(50), Paths::new("hot"));
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        h.handle(&curve_req().replace("/fan0", "/fan1"));
        for t in 0..=12 {
            h.tick(t as f64);
        }
        assert_eq!(g.s.borrow().fans.map(|f| f.1), [47, 47]);
        g.s.borrow_mut().temp = 86;
        h.tick(13.0);
        h.tick(13.0); // a second tick in the same second writes nothing
        assert_eq!(g.s.borrow().fans.map(|f| f.1), [100, 100]);
    }

    /// #481, from the sensor file to the fan: a board chip also lists the processor, open inputs
    /// and nonsense. None of them makes a cool card too hot, and its own heat still counts.
    #[test]
    fn a_board_chips_inputs_dont_make_a_cool_card_too_hot() {
        for (chip, n, label, value) in [
            ("gigabyte_wmi", 3, None, 87.0),          // the processor
            ("gigabyte_wmi", 4, None, 100.0),         // nonsense
            ("nct6798", 3, Some("AUXTIN0"), 91.0f32), // nothing connected
        ] {
            let name = format!("{chip}-{n}");
            let (root, g, p) = (
                hwmon::tests::fake(&name),
                FakeGpu::new(50),
                Paths::new(&name),
            );
            let d = root.join("hwmon4");
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("name"), chip).unwrap();
            fs::write(
                d.join(format!("temp{n}_input")),
                format!("{}", value * 1000.0),
            )
            .unwrap();
            if let Some(l) = label {
                fs::write(d.join(format!("temp{n}_label")), l).unwrap();
            }
            let backends: Vec<Box<dyn Backend>> = vec![
                Box::new(Hwmon::new(&root, false)),
                Box::new(Nvidia::new(g.clone())),
            ];
            let mut h = Helper::start(backends, &p.state(), &p.conf());
            h.handle(&curve_req());
            for t in 0..=60 {
                h.tick(f64::from(t));
            }
            let seen = h.sensors.iter().any(|s| {
                s.id.starts_with(chip) && s.class.limit() == Some(85.0) && s.celsius == Some(value)
            });
            assert!(seen, "{name}: {:?}", h.sensors);
            assert!(!h.ctl.in_failsafe(), "{name}");
            assert_eq!(g.s.borrow().fans[0], (POLICY_MANUAL, 47), "{name}");
            g.s.borrow_mut().temp = 86;
            h.tick(61.0);
            assert_eq!(g.s.borrow().fans[0], (POLICY_MANUAL, 100), "{name}");
        }
    }

    /// #767: the page tells of the failed hand-back while it lasts, then of the reason again.
    #[test]
    fn a_failed_hand_back_doesnt_hide_the_reason_for_good() {
        let (g, p) = (FakeGpu::new(50), Paths::new("reason"));
        (g.s.borrow_mut().stuck, g.s.borrow_mut().fail_default) = (true, true);
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        run_for(&mut h, 0..5);
        assert!(note(&mut h).starts_with("restore failed"), "{:?}", h.notes);
        g.s.borrow_mut().fail_default = false;
        run_for(&mut h, 5..7);
        let n = note(&mut h);
        assert!(
            n.starts_with("the fan didn't take") && n.ends_with(AGAIN),
            "{n}"
        );
        // picked again, it starts anew; Automatic leaves no reason
        h.handle(&curve_req());
        assert_eq!(note(&mut h), "");
        h.release(&fan0()).unwrap();
        assert_eq!(note(&mut h), "");
    }

    #[test]
    fn a_gpu_fan_that_ignores_writes_is_handed_back() {
        let (g, p) = (FakeGpu::new(50), Paths::new("stuck"));
        g.s.borrow_mut().stuck = true;
        let mut h = helper(&g, &p);
        h.handle(&curve_req());
        // stuck: the target never becomes ours, so the first read after a write is foreign
        h.tick(0.0);
        h.tick(1.0);
        assert!(h.ctl.fans().is_empty());
        assert!(h.notes[&fan0()].contains("didn't take"), "{:?}", h.notes);
        assert_eq!(
            g.s.borrow().writes.last().unwrap(),
            &format!("SetDefaultFanSpeed_v2({PCI}, 0)")
        );
    }

    #[test]
    fn header_fans_on_the_fake_tree_are_saved_written_and_restored() {
        let root = hwmon::tests::fake("helper");
        let p = Paths::new("headers");
        let mut h = Helper::start(
            vec![Box::new(Hwmon::new(&root, true))],
            &p.state(),
            &p.conf(),
        );
        let id = "it8689@it87.2624/pwm2";
        let req = format!(
            r#"{{"cmd":"set-curve","channel":"{id}","sensor":"coretemp@coretemp.0/temp1","points":[[40,30],[70,80]]}}"#
        );
        assert!(h.handle(&req).contains("true"), "{}", h.handle(&req));
        h.tick(0.0);
        assert_eq!(hwmon::tests::file(&root, "pwm2"), "255");
        assert_eq!(hwmon::tests::file(&root, "pwm2_enable"), "1");
        drop(h);
        // automatic again; its duty is the chip's own business then (not written back)
        assert_eq!(hwmon::tests::file(&root, "pwm2_enable"), "2");
    }

    #[test]
    fn a_header_another_program_changes_goes_back_to_its_saved_mode() {
        let root = hwmon::tests::fake("foreignheader");
        let p = Paths::new("foreignheader");
        let mut h = Helper::start(
            vec![Box::new(Hwmon::new(&root, true))],
            &p.state(),
            &p.conf(),
        );
        let id = "it8689@it87.2624/pwm2";
        let req = format!(
            r#"{{"cmd":"set-curve","channel":"{id}","sensor":"coretemp@coretemp.0/temp1","points":[[40,30],[70,80]]}}"#
        );
        h.handle(&req);
        for t in 0..=2 {
            h.tick(t as f64);
        }
        assert_eq!(hwmon::tests::file(&root, "pwm2_enable"), "1");
        // fancontrol (say) writes its own duty
        fs::write(root.join("hwmon3/pwm2"), "200").unwrap();
        h.tick(3.0);
        assert!(h.ctl.fans().is_empty());
        assert_eq!(hwmon::tests::file(&root, "pwm2_enable"), "2");
        // automatic again; its duty is the chip's own business then (not written back)
        assert_eq!(fs::read_to_string(p.state()).unwrap(), "");
    }

    /// With temperatures read on their own threads, a saved curve still comes back at start,
    /// not only at the first retry 10 s later.
    #[test]
    fn a_saved_header_curve_comes_back_at_start_with_threaded_reads() {
        crate::one_of_20_tries(|| {
            let root = hwmon::tests::fake("threadedstart");
            let p = Paths::new("threadedstart");
            let id = "it8689@it87.2624/pwm2";
            fs::write(
                p.conf(),
                format!("{id}\tcoretemp@coretemp.0/temp1\t0\t40:30 70:80\n"),
            )
            .unwrap();
            // the CPU temperature takes 200 ms to read (a FIFO a writer fills late)
            let cpu = root.join("hwmon1/temp1_input");
            fs::remove_file(&cpu).unwrap();
            let fifo = std::ffi::CString::new(cpu.to_str().unwrap()).unwrap();
            // SAFETY: a valid NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
            let fed = cpu.clone();
            let late = std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(200));
                fs::write(&fed, "45000\n").unwrap();
            });
            let mut h = Helper::start(
                vec![Box::new(Hwmon::threaded(&root, true))],
                &p.state(),
                &p.conf(),
            );
            let (back, log) = (h.ctl.fans().contains_key(id), h.take_log());
            late.join().unwrap();
            drop(h);
            // in case the reader is blocked on the FIFO again (else it's asleep and stops on drop)
            hwmon::tests::release_fifo(&cpu);
            match back && !log.iter().any(|l| l.contains("not taken back")) {
                true => Ok(()),
                false => Err(format!("{log:?}")),
            }
        });
    }

    /// A restore that fails keeps the original entry; enabling the fan again must not replace
    /// it with our own manual state.
    #[test]
    fn re_enabling_after_a_failed_header_restore_keeps_the_original() {
        use std::os::unix::fs::PermissionsExt;
        let root = hwmon::tests::fake("reenable");
        let p = Paths::new("reenable");
        let mut h = Helper::start(
            vec![Box::new(Hwmon::new(&root, true))],
            &p.state(),
            &p.conf(),
        );
        let id = "it8689@it87.2624/pwm2";
        let req = format!(
            r#"{{"cmd":"set-curve","channel":"{id}","sensor":"coretemp@coretemp.0/temp1","points":[[40,30],[70,80]]}}"#
        );
        h.handle(&req);
        h.tick(0.0);
        // the mode can't be written back: the restore fails and the entry stays
        let enable = root.join("hwmon3/pwm2_enable");
        fs::set_permissions(&enable, fs::Permissions::from_mode(0o444)).unwrap();
        if fs::write(&enable, "1").is_ok() {
            return; // running as root: permissions can't make the write fail
        }
        let original = format!("{id}\tenable=2 pwm=90\n");
        h.handle(&format!(r#"{{"cmd":"release","channel":"{id}"}}"#));
        assert_eq!(fs::read_to_string(p.state()).unwrap(), original);
        h.handle(&req);
        assert_eq!(
            fs::read_to_string(p.state()).unwrap(),
            original,
            "not our manual state"
        );
        fs::set_permissions(&enable, fs::Permissions::from_mode(0o644)).unwrap();
        drop(h);
        assert_eq!(hwmon::tests::file(&root, "pwm2_enable"), "2");
        assert_eq!(fs::read_to_string(p.state()).unwrap(), "");
    }
}
