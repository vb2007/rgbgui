//! Motherboard fan headers through hwmon `pwmN` files, and every hwmon temperature (#186).
//!
//! The header side isn't selectable yet: the Super I/O driver (it87) isn't loaded on this
//! machine, and loading it is the user's decision (#75 §1). The binary builds this backend
//! for temperatures only (`headers: false`); the tests drive the headers on a fake tree.

use super::Backend;
use super::control::{FanKind, FanReading, Sensor, SensorClass};
use crate::devices::fans::{channels, chips, device_name, read};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A chip's temperatures older than this are unreadable: its reader is stuck.
const MAX_AGE: Duration = Duration::from_secs(2);
/// With the 1 s loop, a limit crossed is acted on within 1.25 s; up to about 1.55 s on a tick
/// where a chip (re)appears with a slow first read (that tick waits up to `NEW_PASS` for it).
const READ_EVERY: Duration = Duration::from_millis(250);
/// While no fan follows a curve (#902): the loop looks at the values once a second anyway. Well
/// below `MAX_AGE`, or a curve picked then would find its temperature unreadable.
/// shortcut: a chip that needs over 0.5 s per read can still look unreadable when a curve is
/// picked; look at this again before motherboard headers are enabled (#75).
const READ_IDLE: Duration = Duration::from_secs(1);
/// How long the threaded backend waits for new readers' first values: at start, and on a
/// later scan that found a chip (appeared, or moved to another hwmonN).
const FIRST_PASS: Duration = Duration::from_secs(1);
const NEW_PASS: Duration = Duration::from_millis(300);

type Slot = Arc<Mutex<Option<(Instant, Vec<Sensor>)>>>;

/// One reader thread per chip, publishing timestamped temperatures. A read can block for a
/// long time (an NVMe temperature is a SMART log fetch that can wait out
/// nvme_core.admin_timeout, 60 s), and a thread stuck in the kernel can't be killed; on its
/// own thread it only makes that chip's values stale, never the control loop.
///
/// Readers are keyed by the chip's identity, never by its `hwmonN` directory: when chips come
/// and go, a number can pass to another chip, and a reader that kept reading the directory would
/// publish the newcomer's temperatures under the old chip's id and failsafe class.
struct Sampler {
    stop: Arc<AtomicBool>,
    idle: Arc<AtomicBool>,
    readers: BTreeMap<String, Reader>,
}

struct Reader {
    dir: PathBuf,
    stop: Arc<AtomicBool>,
    slot: Slot,
    thread: std::thread::JoinHandle<()>,
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// The stable name of the chip in `dir` now, `<chip name>@<device>`.
fn identity(dir: &Path) -> String {
    let name = read(dir, "name").unwrap_or_else(|| "hwmon".into());
    format!("{name}@{}", device_name(dir))
}

pub struct Hwmon {
    root: PathBuf,
    /// Offer the PWM channels for control. False until the user decides on it87.
    headers: bool,
    /// None: read on the caller's thread (tests).
    sampler: Option<Sampler>,
}

impl Hwmon {
    pub fn new(root: &Path, headers: bool) -> Hwmon {
        Hwmon {
            root: root.into(),
            headers,
            sampler: None,
        }
    }

    /// Temperatures read on a thread per chip: for the helper itself.
    /// Waits (at most `FIRST_PASS`) for every chip's first values, so saved curves find
    /// their sensors at start; a stuck read can't hold the start up any longer.
    pub fn threaded(root: &Path, headers: bool) -> Hwmon {
        let sampler = Sampler {
            stop: Arc::default(),
            idle: Arc::default(),
            readers: BTreeMap::new(),
        };
        let mut h = Hwmon {
            sampler: Some(sampler),
            ..Hwmon::new(root, headers)
        };
        h.scan(FIRST_PASS);
        h
    }

    /// Every call: stops the readers whose chip isn't in their directory any more (and drops
    /// any whose thread ended), and starts one for each chip that has none, waiting up to
    /// `wait` for the new ones' first values. Only sysfs names and links are read here, never
    /// a chip's sensors, so only that bounded wait can hold the loop.
    fn scan(&mut self, wait: Duration) {
        let named = self.named();
        let Some(s) = self.sampler.as_mut() else {
            return;
        };
        s.readers.retain(|chip, r| {
            let here = named.iter().any(|(d, c)| c == chip && *d == r.dir);
            if !here {
                r.stop.store(true, Ordering::SeqCst);
            }
            here && !r.thread.is_finished()
        });
        let mut new = Vec::new();
        for (dir, chip) in named {
            if s.readers.contains_key(&chip) {
                continue;
            }
            let (stop, slot) = (Arc::<AtomicBool>::default(), Slot::default());
            let (all, own, theirs) = (s.stop.clone(), stop.clone(), slot.clone());
            let idle = s.idle.clone();
            let (at, name) = (dir.clone(), chip.clone());
            let spawned = std::thread::Builder::new()
                .name(format!("hwmon {chip}"))
                .spawn(move || read_chip(&at, &name, &theirs, &all, &own, &idle));
            // on a failed spawn the chip reads as missing, and is tried again at the next scan
            if let Ok(thread) = spawned {
                new.push(slot.clone());
                let reader = Reader {
                    dir,
                    stop,
                    slot,
                    thread,
                };
                s.readers.insert(chip, reader);
            }
        }
        let start = Instant::now();
        let read = |slot: &Slot| slot.lock().unwrap_or_else(|e| e.into_inner()).is_some();
        while !new.iter().all(read) && start.elapsed() < wait {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Each chip directory with its stable name, `<chip name>@<device>` (never `hwmonN`,
    /// which changes across boots).
    fn named(&self) -> Vec<(PathBuf, String)> {
        chips(&self.root)
            .into_iter()
            .map(|d| {
                let id = identity(&d);
                (d, id)
            })
            .collect()
    }

    /// The chip directory and channel number of a fan id `<chip>@<device>/pwmN`. Exactly one
    /// chip must match, or the fan is left alone.
    fn find(&self, id: &str) -> io::Result<(PathBuf, u32)> {
        let (chip, n) = id
            .rsplit_once("/pwm")
            .and_then(|(c, n)| Some((c, n.parse::<u32>().ok()?)))
            .ok_or_else(|| not_found(id))?;
        let mut dirs = self.named().into_iter().filter(|(_, c)| c == chip);
        match (dirs.next(), dirs.next()) {
            (Some((dir, _)), None) if dir.join(format!("pwm{n}")).exists() => Ok((dir, n)),
            _ => Err(not_found(id)),
        }
    }
}

/// A reader's loop, until `scan` stops it. It checks the chip is still the one it was started
/// for before and after each read: while it isn't (gone, or another chip took the directory)
/// it publishes nothing, and it reads again if the chip comes back to the same directory.
fn read_chip(
    dir: &Path,
    chip: &str,
    slot: &Slot,
    all: &AtomicBool,
    own: &AtomicBool,
    idle: &AtomicBool,
) {
    let publish = |v| *slot.lock().unwrap_or_else(|e| e.into_inner()) = v;
    while !all.load(Ordering::SeqCst) && !own.load(Ordering::SeqCst) {
        // the time the read started: a slow read mustn't make its values look newer
        let at = Instant::now();
        let values = (identity(dir) == chip).then(|| chip_sensors(dir, chip));
        match values {
            Some(v) if identity(dir) == chip => publish(Some((at, v))),
            _ => publish(None),
        }
        // `Backend::idle` ends a long wait early
        std::thread::park_timeout(match idle.load(Ordering::SeqCst) {
            true => READ_IDLE,
            false => READ_EVERY,
        });
    }
    publish(None);
}

/// Whether the chip in `dir` is on a PCI graphics card (class 03) that may switch itself off.
/// Its sensors are never read: that wakes a sleeping AMD card before Linux 6.13, and at `READ_EVERY`
/// it keeps an awake one from falling asleep, on current kernels too (#607). No curve the app sets
/// follows one: NVIDIA's temperatures come through NVML.
fn may_sleep(dir: &Path) -> bool {
    let card = dir.join("device");
    read(&card, "class").is_some_and(|c| c.starts_with("0x03"))
        && read(&card, "power/control").as_deref() == Some("auto")
}

/// The temperatures of one chip, `chip` being its stable name.
fn chip_sensors(dir: &Path, chip: &str) -> Vec<Sensor> {
    if may_sleep(dir) {
        return Vec::new();
    }
    let name = chip.split('@').next().unwrap_or_default();
    channels(dir)
        .into_iter()
        .filter(|(kind, _)| *kind == "temp")
        .map(|(_, n)| {
            let label = read(dir, &format!("temp{n}_label"));
            let celsius = read(dir, &format!("temp{n}_input"))
                // whole numbers only, as the kernel prints them: an f32 would take "nan"
                .and_then(|v| v.parse::<i32>().ok())
                .map(|m| m as f32 / 1000.0);
            Sensor {
                id: format!("{chip}/temp{n}"),
                class: class(name, label.as_deref()),
                celsius,
            }
        })
        .collect()
}

fn not_found(id: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("{id}: no such fan channel"),
    )
}

/// §3.8: the only files the helper ever writes.
fn allowed(file: &str) -> bool {
    let Some(rest) = file.strip_prefix("pwm") else {
        return false;
    };
    let n = rest.strip_suffix("_enable").unwrap_or(rest);
    !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
}

fn write(dir: &Path, file: &str, value: &str) -> io::Result<()> {
    if !allowed(file) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{file} is not on the write allowlist"),
        ));
    }
    fs::write(dir.join(file), value)
}

fn number(dir: &Path, file: &str) -> io::Result<u32> {
    read(dir, file)
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| io::Error::other(format!("{file} unreadable")))
}

/// Duty in % to the 0–255 PWM value, rounded up so the floor is never undercut.
fn raw(duty: u8) -> u32 {
    (u32::from(duty.min(100)) * 255).div_ceil(100)
}

/// The failsafe class of a hwmon temperature (§3.2).
fn class(chip: &str, label: Option<&str>) -> SensorClass {
    match chip {
        "coretemp" | "k10temp" => SensorClass::Cpu,
        "nvme" if label == Some("Composite") => SensorClass::Nvme,
        "gigabyte_wmi" => SensorClass::Board,
        c if ["it8", "nct6", "nct5"].iter().any(|p| c.starts_with(p)) => SensorClass::Board,
        _ => SensorClass::Other,
    }
}

impl Backend for Hwmon {
    fn owns(&self, id: &str) -> bool {
        !id.starts_with("nvml@") && id.contains("/pwm")
    }

    fn fans(&mut self) -> Vec<(String, FanKind)> {
        if !self.headers {
            return Vec::new();
        }
        self.named()
            .into_iter()
            .flat_map(|(dir, chip)| {
                channels(&dir)
                    .into_iter()
                    .filter(|(kind, _)| *kind == "pwm")
                    .map(move |(_, n)| {
                        // a header with no label can't be ruled out as CPU or pump: 40 %
                        let label = read(&dir, &format!("fan{n}_label")).map(|l| l.to_lowercase());
                        let cpu_or_pump =
                            label.is_none_or(|l| l.contains("cpu") || l.contains("pump"));
                        (format!("{chip}/pwm{n}"), FanKind::Header { cpu_or_pump })
                    })
            })
            .collect()
    }

    /// Threaded: the readers' latest values, unreadable once older than `MAX_AGE`; a chip
    /// whose reader never got a value through isn't listed.
    fn sensors(&mut self) -> Vec<Sensor> {
        self.scan(NEW_PASS);
        let Some(s) = &self.sampler else {
            return (self.named().iter())
                .flat_map(|(dir, chip)| chip_sensors(dir, chip))
                .collect();
        };
        let mut out = Vec::new();
        for r in s.readers.values() {
            let guard = r.slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, values)) = guard.as_ref() {
                let fresh = at.elapsed() <= MAX_AGE;
                out.extend(values.iter().map(|v| Sensor {
                    celsius: v.celsius.filter(|_| fresh),
                    ..v.clone()
                }));
            }
        }
        out
    }

    fn idle(&mut self, idle: bool) {
        let Some(s) = &self.sampler else {
            return;
        };
        if s.idle.swap(idle, Ordering::SeqCst) && !idle {
            s.readers.values().for_each(|r| r.thread.thread().unpark());
        }
    }

    /// The mode must still be manual (1) and the duty ours (within the chip's rounding).
    fn read(&mut self, id: &str, last: Option<u8>) -> io::Result<FanReading> {
        let (dir, n) = self.find(id)?;
        let enable = number(&dir, &format!("pwm{n}_enable"))?;
        let pwm = number(&dir, &format!("pwm{n}"))?;
        // it87 reports manual 255 as mode 0 ("full speed") on channels without an on/off bit
        let ours = |d: u8| enable == 1 || (enable == 0 && raw(d) == 255);
        let foreign = last.is_some_and(|d| !ours(d) || pwm.abs_diff(raw(d)) > 3);
        Ok(FanReading {
            speed: read(&dir, &format!("fan{n}_input")).and_then(|v| v.parse().ok()),
            foreign,
        })
    }

    fn save(&mut self, id: &str) -> io::Result<String> {
        let (dir, n) = self.find(id)?;
        let enable = number(&dir, &format!("pwm{n}_enable"))?;
        let pwm = number(&dir, &format!("pwm{n}"))?;
        Ok(format!("enable={enable} pwm={pwm}"))
    }

    fn set(&mut self, id: &str, duty: u8) -> io::Result<()> {
        let (dir, n) = self.find(id)?;
        if number(&dir, &format!("pwm{n}_enable"))? != 1 {
            write(&dir, &format!("pwm{n}_enable"), "1")?;
        }
        write(&dir, &format!("pwm{n}"), &raw(duty).to_string())
    }

    /// The saved value, not a constant: automatic is 2 on it87, but other chips differ.
    fn restore(&mut self, id: &str, saved: &str) -> io::Result<()> {
        let (dir, n) = self.find(id)?;
        let field = |key: &str| {
            saved
                .split(' ')
                .find_map(|kv| kv.strip_prefix(key)?.strip_prefix('='))
                .and_then(|v| v.parse::<u32>().ok())
                .ok_or_else(|| io::Error::other(format!("{id}: bad saved state {saved:?}")))
        };
        let (enable, pwm) = (field("enable")?, field("pwm")?);
        // the duty only matters in manual mode, and then goes first; newer it87 chips refuse a
        // duty write (EBUSY) while a channel is automatic, so only then
        if enable == 1 {
            write(&dir, &format!("pwm{n}"), &pwm.to_string())?;
        }
        write(&dir, &format!("pwm{n}_enable"), &enable.to_string())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fake hwmon tree: an it8689 with two headers (pwm1 unlabelled, pwm2 "SYS_FAN1"), a
    /// coretemp and an NVMe drive. The `device` links point into the tree itself.
    /// A temp dir that removes itself.
    pub(crate) struct Tree(PathBuf);

    impl std::ops::Deref for Tree {
        type Target = PathBuf;
        fn deref(&self) -> &PathBuf {
            &self.0
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn fake(test: &str) -> Tree {
        let root = std::env::temp_dir().join(format!("rgbgui-fand-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        type Chip<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);
        let chips: [Chip; 3] = [
            (
                "hwmon3",
                "it87.2624",
                &[
                    ("name", "it8689"),
                    ("temp1_input", "41000"),
                    ("fan1_input", "1200"),
                    ("fan2_input", "800"),
                    ("fan2_label", "SYS_FAN1"),
                    ("pwm1", "128"),
                    ("pwm1_enable", "2"),
                    ("pwm2", "90"),
                    ("pwm2_enable", "2"),
                    ("pwm2_auto_point1_pwm", "60"),
                ],
            ),
            (
                "hwmon1",
                "coretemp.0",
                &[
                    ("name", "coretemp"),
                    ("temp1_input", "45000"),
                    ("temp1_label", "Package id 0"),
                ],
            ),
            (
                "hwmon2",
                "nvme0",
                &[
                    ("name", "nvme"),
                    ("temp1_input", "38850"),
                    ("temp1_label", "Composite"),
                ],
            ),
        ];
        for (dir, device, files) in chips {
            let d = root.join(dir);
            fs::create_dir_all(&d).unwrap();
            for (f, v) in files {
                fs::write(d.join(f), format!("{v}\n")).unwrap();
            }
            let target = root.join("devices").join(device);
            fs::create_dir_all(&target).unwrap();
            std::os::unix::fs::symlink(&target, d.join("device")).unwrap();
        }
        Tree(root)
    }

    /// Opens a FIFO for writing and closes it, without blocking: a reader stuck in its open
    /// gets EOF and moves on; with no reader there, nothing happens.
    pub(crate) fn release_fifo(path: &Path) {
        use std::os::unix::fs::OpenOptionsExt;
        let _ = fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path);
    }

    pub(crate) fn file(root: &Path, f: &str) -> String {
        fs::read_to_string(root.join("hwmon3").join(f))
            .unwrap()
            .trim()
            .into()
    }

    #[test]
    fn headers_are_offered_only_when_asked_and_are_named_by_chip_and_device() {
        let root = fake("offer");
        assert!(Hwmon::new(&root, false).fans().is_empty());
        let fans = Hwmon::new(&root, true).fans();
        assert_eq!(
            fans,
            [
                (
                    "it8689@it87.2624/pwm1".to_string(),
                    FanKind::Header { cpu_or_pump: true }
                ),
                (
                    "it8689@it87.2624/pwm2".to_string(),
                    FanKind::Header { cpu_or_pump: false }
                ),
            ]
        );
    }

    #[test]
    fn temperatures_get_their_failsafe_class() {
        let root = fake("sensors");
        let s = Hwmon::new(&root, false).sensors();
        let get = |id: &str| s.iter().find(|s| s.id == id).unwrap();
        assert_eq!(get("coretemp@coretemp.0/temp1").class, SensorClass::Cpu);
        assert_eq!(get("coretemp@coretemp.0/temp1").celsius, Some(45.0));
        assert_eq!(get("nvme@nvme0/temp1").class, SensorClass::Nvme);
        assert_eq!(get("it8689@it87.2624/temp1").class, SensorClass::Board);
        // not a number: unreadable, like any other text (#409)
        let input = Hwmon::new(&root, false).named();
        let (dir, _) = input
            .iter()
            .find(|(_, c)| c == "coretemp@coretemp.0")
            .unwrap();
        fs::write(dir.join("temp1_input"), "nan\n").unwrap();
        let s = Hwmon::new(&root, false).sensors();
        let cpu = s.iter().find(|s| s.class == SensorClass::Cpu).unwrap();
        assert_eq!(cpu.celsius, None);
    }

    #[test]
    fn a_graphics_card_that_may_switch_itself_off_isnt_read() {
        let root = fake("sleepy");
        let card = root.join("devices/0000:03:00.0");
        fs::create_dir_all(card.join("power")).unwrap();
        let d = root.join("hwmon4");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("name"), "amdgpu\n").unwrap();
        fs::write(d.join("temp1_input"), "50000\n").unwrap();
        std::os::unix::fs::symlink(&card, d.join("device")).unwrap();
        let read = |class: &str, control: &str| {
            fs::write(card.join("class"), class).unwrap();
            fs::write(card.join("power/control"), control).unwrap();
            let s = Hwmon::new(&root, false).sensors();
            assert_eq!(s.iter().filter(|s| !s.id.starts_with("amdgpu@")).count(), 3);
            s.iter().any(|s| s.id == "amdgpu@0000:03:00.0/temp1")
        };
        assert!(!read("0x030000\n", "auto\n"));
        assert!(!read("0x038000\n", "auto\n"), "a card without a screen");
        // it always stays on: nothing to keep awake
        assert!(read("0x030000\n", "on\n"));
        // another kind of device is read as before, whatever its power setting
        assert!(read("0x010802\n", "auto\n"));
        // and it doesn't hold up the start
        read("0x030000\n", "auto\n");
        let start = Instant::now();
        assert_eq!(Hwmon::threaded(&root, false).sensors().len(), 3);
        assert!(start.elapsed() < FIRST_PASS, "{:?}", start.elapsed());
    }

    #[test]
    fn set_save_and_restore_touch_only_pwm_and_enable() {
        let root = fake("write");
        let mut h = Hwmon::new(&root, true);
        let id = "it8689@it87.2624/pwm2";
        let saved = h.save(id).unwrap();
        assert_eq!(saved, "enable=2 pwm=90");
        h.set(id, 30).unwrap();
        assert_eq!(
            (file(&root, "pwm2_enable"), file(&root, "pwm2")),
            ("1".into(), "77".into())
        );
        let r = h.read(id, Some(30)).unwrap();
        assert_eq!(
            r,
            FanReading {
                speed: Some(800),
                foreign: false
            }
        );
        h.restore(id, &saved).unwrap();
        // back to automatic; the duty isn't written in automatic mode
        assert_eq!(
            (file(&root, "pwm2_enable"), file(&root, "pwm2")),
            ("2".into(), "77".into())
        );
        assert_eq!(file(&root, "pwm2_auto_point1_pwm"), "60");
        assert!(!allowed("pwm2_auto_point1_pwm") && !allowed("fan1_min") && !allowed("pwm"));
        assert!(allowed("pwm2") && allowed("pwm12_enable"));
    }

    #[test]
    fn a_changed_mode_or_duty_is_someone_else() {
        let root = fake("foreign");
        let mut h = Hwmon::new(&root, true);
        let id = "it8689@it87.2624/pwm1";
        h.set(id, 50).unwrap();
        assert!(!h.read(id, Some(50)).unwrap().foreign);
        fs::write(root.join("hwmon3/pwm1"), "200").unwrap();
        assert!(h.read(id, Some(50)).unwrap().foreign);
        h.set(id, 50).unwrap();
        fs::write(root.join("hwmon3/pwm1_enable"), "2").unwrap();
        assert!(h.read(id, Some(50)).unwrap().foreign);
        // before our first write nothing is foreign
        assert!(!h.read(id, None).unwrap().foreign);
    }

    /// it87 without the on/off bit: manual 255 reads back as mode 0.
    #[test]
    fn full_speed_reading_back_as_mode_0_is_still_ours() {
        let root = fake("mode0");
        let mut h = Hwmon::new(&root, true);
        let id = "it8689@it87.2624/pwm1";
        h.set(id, 100).unwrap();
        fs::write(root.join("hwmon3/pwm1_enable"), "0").unwrap();
        assert!(!h.read(id, Some(100)).unwrap().foreign);
        // at any other duty, mode 0 is someone else
        h.set(id, 60).unwrap();
        fs::write(root.join("hwmon3/pwm1_enable"), "0").unwrap();
        assert!(h.read(id, Some(60)).unwrap().foreign);
    }

    /// A channel saved in automatic mode is restored without touching its duty, which newer
    /// it87 chips refuse in automatic mode.
    #[test]
    fn an_automatic_channel_is_restored_by_its_mode_alone() {
        use std::os::unix::fs::PermissionsExt;
        let root = fake("ebusy");
        let mut h = Hwmon::new(&root, true);
        let id = "it8689@it87.2624/pwm2";
        let pwm = root.join("hwmon3/pwm2");
        fs::set_permissions(&pwm, fs::Permissions::from_mode(0o444)).unwrap();
        if fs::write(&pwm, "90").is_ok() {
            return; // running as root: permissions can't make the write fail
        }
        fs::write(root.join("hwmon3/pwm2_enable"), "1").unwrap();
        h.restore(id, "enable=2 pwm=90").unwrap();
        assert_eq!(file(&root, "pwm2_enable"), "2");
        fs::set_permissions(&pwm, fs::Permissions::from_mode(0o644)).unwrap();
        // a manual original gets its duty back first
        h.restore(id, "enable=1 pwm=120").unwrap();
        assert_eq!(
            (file(&root, "pwm2_enable"), file(&root, "pwm2")),
            ("1".into(), "120".into())
        );
    }

    /// A read that blocks (here a FIFO with no writer, as an NVMe read waiting out its
    /// timeout) holds up neither the caller nor the other chips; its values go stale.
    #[test]
    fn a_blocked_chip_read_goes_stale_without_holding_up_the_loop() {
        let root = fake("blocked");
        let nvme = root.join("hwmon2/temp1_input");
        let mut h = Hwmon::threaded(&root, false);
        let start = Instant::now();
        let fresh = |s: &[Sensor], id: &str| s.iter().any(|s| s.id == id && s.celsius.is_some());
        while !fresh(&h.sensors(), "nvme@nvme0/temp1") {
            assert!(start.elapsed() < Duration::from_secs(3), "no first values");
            std::thread::sleep(Duration::from_millis(20));
        }
        fs::remove_file(&nvme).unwrap();
        let fifo = std::ffi::CString::new(nvme.to_str().unwrap()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        std::thread::sleep(MAX_AGE + READ_EVERY * 2);
        let t = Instant::now();
        let s = h.sensors();
        assert!(
            t.elapsed() < Duration::from_millis(100),
            "{:?}",
            t.elapsed()
        );
        assert!(
            s.iter()
                .any(|s| s.id == "nvme@nvme0/temp1" && s.celsius.is_none()),
            "{s:?}"
        );
        assert!(fresh(&s, "coretemp@coretemp.0/temp1"), "{s:?}");
        drop(h);
        // let the stuck reader go: a writer opens and closes the FIFO
        release_fifo(&nvme);
    }

    /// A chip whose read takes longer than `MAX_AGE` (a slow second sensor) publishes values
    /// stamped with the read's start: already stale, never fresh-looking.
    #[test]
    fn a_slow_read_is_stamped_with_its_start() {
        let root = fake("slowstamp");
        let slow = root.join("hwmon1/temp2_input");
        let fifo = std::ffi::CString::new(slow.to_str().unwrap()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        let path = slow.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(MAX_AGE + Duration::from_millis(500));
            fs::write(&path, "50000\n").unwrap();
        });
        let mut h = Hwmon::threaded(&root, false);
        writer.join().unwrap();
        let start = Instant::now();
        let cpu = loop {
            let s = h.sensors();
            if let Some(t) = s.iter().find(|s| s.id == "coretemp@coretemp.0/temp1") {
                break t.clone();
            }
            assert!(start.elapsed() < Duration::from_secs(2), "{s:?}");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(cpu.celsius, None, "a 2.5 s old reading counted as fresh");
        drop(h);
        // in case the reader is blocked on the FIFO again (else it's asleep and stops on drop)
        release_fifo(&slow);
    }

    /// A chip that leaves and comes back under the same hwmonN between two loop ticks is read
    /// again (its reader waits, it isn't left dead).
    #[test]
    fn a_chip_that_leaves_and_returns_between_ticks_is_read_again() {
        let root = fake("outandback");
        let mut h = Hwmon::threaded(&root, false);
        let nvme = |s: &[Sensor]| {
            s.iter()
                .find(|s| s.id == "nvme@nvme0/temp1")
                .and_then(|s| s.celsius)
        };
        assert_eq!(nvme(&h.sensors()), Some(38.85));
        // between two ticks: no sensors() call while it's away
        fs::rename(root.join("hwmon2"), root.join("away")).unwrap();
        std::thread::sleep(READ_EVERY * 3);
        fs::rename(root.join("away"), root.join("hwmon2")).unwrap();
        fs::write(root.join("hwmon2/temp1_input"), "80000").unwrap();
        let start = Instant::now();
        while nvme(&h.sensors()) != Some(80.0) {
            assert!(start.elapsed() < Duration::from_secs(2), "never read again");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// #902: idle, a chip is read once a second; a picked curve gets a fresh reading at once.
    #[test]
    fn an_idle_reader_waits_longer_and_wakes_at_once() {
        let root = fake("idle");
        let mut h = Hwmon::threaded(&root, false);
        let set = |t: &str| fs::write(root.join("hwmon2/temp1_input"), t).unwrap();
        // until the reader has published `t`: how long that took
        let wait = |h: &mut Hwmon, t: f32| {
            let start = Instant::now();
            let shows = |s: &Sensor| s.id == "nvme@nvme0/temp1" && s.celsius == Some(t);
            while !h.sensors().iter().any(shows) {
                assert!(start.elapsed() < Duration::from_secs(5), "never read");
                std::thread::sleep(Duration::from_millis(10));
            }
            start.elapsed()
        };
        h.idle(true);
        set("41000");
        wait(&mut h, 41.0); // from here on the reader is in a long wait
        set("42000");
        let idle = wait(&mut h, 42.0);
        assert!(idle > READ_EVERY * 2, "{idle:?}");
        set("43000");
        h.idle(false);
        let woken = wait(&mut h, 43.0);
        assert!(woken < READ_IDLE * 3 / 4, "{woken:?}");
        set("44000");
        let busy = wait(&mut h, 44.0);
        assert!(busy < READ_IDLE * 3 / 4, "{busy:?}");
    }

    /// The NVMe leaves hwmon2 for hwmon7 (hot), and drivetemp takes hwmon2: each chip's
    /// values stay under its own id and class, none twice, none missing.
    #[test]
    fn a_chip_moving_to_another_hwmon_number_keeps_its_id_and_class() {
        let root = fake("swap");
        let mut h = Hwmon::threaded(&root, false);
        let get = |s: &[Sensor], id: &str| -> Vec<(SensorClass, Option<f32>)> {
            s.iter()
                .filter(|s| s.id == id)
                .map(|s| (s.class, s.celsius))
                .collect()
        };
        assert_eq!(
            get(&h.sensors(), "nvme@nvme0/temp1"),
            [(SensorClass::Nvme, Some(38.85))]
        );
        fs::rename(root.join("hwmon2"), root.join("hwmon7")).unwrap();
        fs::write(root.join("hwmon7/temp1_input"), "80000").unwrap();
        let d = root.join("hwmon2");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("name"), "drivetemp\n").unwrap();
        fs::write(d.join("temp1_input"), "30000\n").unwrap();
        let sda = root.join("devices/sda");
        fs::create_dir_all(&sda).unwrap();
        std::os::unix::fs::symlink(&sda, d.join("device")).unwrap();
        let start = Instant::now();
        loop {
            let s = h.sensors();
            let nvme = get(&s, "nvme@nvme0/temp1");
            let drive = get(&s, "drivetemp@sda/temp1");
            if nvme == [(SensorClass::Nvme, Some(80.0))]
                && drive == [(SensorClass::Other, Some(30.0))]
            {
                break;
            }
            assert!(nvme.len() <= 1, "nvme listed twice: {s:?}");
            assert!(
                !nvme.contains(&(SensorClass::Nvme, Some(30.0))),
                "drivetemp's value as the NVMe's: {s:?}"
            );
            assert!(start.elapsed() < Duration::from_secs(3), "{s:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn an_id_matching_no_chip_or_a_renumbered_one_is_found_by_name() {
        let root = fake("find");
        let mut h = Hwmon::new(&root, true);
        assert!(h.read("it8689@it87.9999/pwm1", None).is_err());
        assert!(h.read("it8689@it87.2624/pwm7", None).is_err());
        fs::rename(root.join("hwmon3"), root.join("hwmon5")).unwrap();
        assert!(h.read("it8689@it87.2624/pwm1", None).is_ok());
    }
}
