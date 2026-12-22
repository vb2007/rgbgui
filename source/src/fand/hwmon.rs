//! Motherboard fan headers through hwmon `pwmN` files, and every hwmon temperature (#186).
//!
//! The header side isn't selectable yet: the Super I/O driver (it87) isn't loaded on this
//! machine, and loading it is the user's decision (#75 §1). The binary builds this backend
//! for temperatures only (`headers: false`); the tests drive the headers on a fake tree.

use super::Backend;
use super::control::{FanKind, FanReading, Sensor, SensorClass};
use crate::devices::fans::{channels, chips, device_name, read};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub struct Hwmon {
    root: PathBuf,
    /// Offer the PWM channels for control. False until the user decides on it87.
    headers: bool,
}

impl Hwmon {
    pub fn new(root: &Path, headers: bool) -> Hwmon {
        Hwmon {
            root: root.into(),
            headers,
        }
    }

    /// Each chip directory with its stable name, `<chip name>@<device>` (never `hwmonN`,
    /// which changes across boots).
    fn named(&self) -> Vec<(PathBuf, String)> {
        chips(&self.root)
            .into_iter()
            .map(|d| {
                let name = read(&d, "name").unwrap_or_else(|| "hwmon".into());
                let id = format!("{name}@{}", device_name(&d));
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

    fn sensors(&mut self) -> Vec<Sensor> {
        self.named()
            .into_iter()
            .flat_map(|(dir, chip)| {
                let name = chip.split('@').next().unwrap_or_default().to_string();
                channels(&dir)
                    .into_iter()
                    .filter(|(kind, _)| *kind == "temp")
                    .map(move |(_, n)| {
                        let label = read(&dir, &format!("temp{n}_label"));
                        let celsius = read(&dir, &format!("temp{n}_input"))
                            .and_then(|v| v.parse::<f32>().ok())
                            .map(|m| m / 1000.0);
                        Sensor {
                            id: format!("{chip}/temp{n}"),
                            class: class(&name, label.as_deref()),
                            celsius,
                        }
                    })
            })
            .collect()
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
