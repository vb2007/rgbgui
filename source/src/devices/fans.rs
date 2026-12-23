//! Fans and temperatures, read-only (#75).
//!
//! Reads the kernel's hwmon sysfs files (`/sys/class/hwmon/*`): temperatures, fan speeds and PWM
//! channels with their `pwmN_enable` mode. It writes nothing. Fan writes wait for the design on
//! #75: a stopped fan can overheat parts.
//!
//! The NVIDIA proprietary driver exposes no hwmon chip. An NVIDIA GPU (`/proc/driver/nvidia/gpus`)
//! is read through the driver's own NVML instead (#185), the app's one optional vendor library,
//! loaded on the first read while no GPU is asleep (runtime-suspended, which NVML would wake);
//! without it the GPU gets a readout saying what to install.

use crate::model::{Control, Device, DeviceKind, Kind, Value};
use crate::nvml;
use std::collections::HashMap;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const HWMON: &str = "/sys/class/hwmon";
const NVIDIA_GPUS: &str = "/proc/driver/nvidia/gpus";

/// One device for every hwmon chip (and NVIDIA GPU) on the machine. Probing only lists sysfs.
pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    let gpu = Path::new(NVIDIA_GPUS).exists();
    if chips(Path::new(HWMON)).is_empty() && !gpu {
        return Ok(Vec::new());
    }
    let nvidia = if gpu { Nvidia::Pending } else { Nvidia::Absent };
    Ok(vec![Box::new(Fans { nvidia })])
}

pub struct Fans {
    nvidia: Nvidia,
}

/// The NVIDIA readout's source: no NVIDIA GPU, NVML not loaded yet, loaded, or why it failed.
enum Nvidia {
    Absent,
    Pending,
    Loaded(Box<dyn nvml::Api>),
    Failed(String),
}

const NO_NVML: &str = "install the NVIDIA driver's NVML (nvidia-utils) for readings";

impl Device for Fans {
    fn id(&self) -> String {
        "hwmon:fans".into()
    }
    fn name(&self) -> String {
        "Fans and temperatures".into()
    }
    fn kind(&self) -> DeviceKind {
        DeviceKind::Other
    }
    /// No lights: scenes leave it out.
    fn has_lighting(&self) -> bool {
        false
    }

    /// Read fresh on every call; the app refreshes read-only values every 30 s.
    fn controls(&mut self) -> io::Result<Vec<Control>> {
        let gpus = gpus(Path::new(NVIDIA_GPUS));
        // NVML's init wakes every GPU, so it waits until none is runtime-suspended.
        if matches!(self.nvidia, Nvidia::Pending) && !gpus.iter().any(|g| asleep(g)) {
            // Loaded once and kept; a failure is shown, not retried.
            self.nvidia = from_load(nvml::load());
        }
        let mut out = sensors(Path::new(HWMON));
        out.extend(nvidia(&self.nvidia, &gpus, &asleep));
        Ok(out)
    }

    fn set(&mut self, _control: &str, _value: &Value) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "fans and temperatures are read-only for now (#75)",
        ))
    }
}

/// Every readout under the hwmon `root`, plus the no-fans note.
fn sensors(root: &Path) -> Vec<Control> {
    // each chip's name read once: a chip can vanish or be renumbered between two reads
    let named: Vec<(PathBuf, String)> = chips(root)
        .into_iter()
        .map(|d| {
            let name = read(&d, "name").unwrap_or_else(|| "hwmon".into());
            (d, name)
        })
        .collect();
    // chips that end up in the same group (two NVMe drives, two network adapters, whose
    // names differ by their bus id) get their device's name in it, so each shows on its own
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (_, name) in &named {
        *seen.entry(chip_label(name)).or_default() += 1;
    }
    let mut out: Vec<Control> = named
        .iter()
        .flat_map(|(dir, name)| {
            let shared = seen.get(&chip_label(name)).is_some_and(|&n| n > 1);
            let device = shared.then(|| device_name(dir));
            read_chip(dir, name, device.as_deref())
        })
        .collect();
    if !out.iter().any(|c| c.id.contains("/fan")) {
        out.push(
            Control::new(
                "no_fans",
                "Fan headers",
                Kind::Readout("no fan sensors in hwmon".into()),
            )
            .group("Motherboard fans"),
        );
    }
    out
}

/// The NVIDIA GPUs' PCI bus ids (`0000:01:00.0`), sorted.
fn gpus(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    v.sort();
    v
}

fn from_load<A: nvml::Api + 'static>(r: io::Result<A>) -> Nvidia {
    match r {
        Ok(n) => Nvidia::Loaded(Box::new(n)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Nvidia::Failed(NO_NVML.into()),
        Err(e) => Nvidia::Failed(format!("NVML failed: {e}")),
    }
}

/// A laptop's runtime-suspended GPU. Reading this sysfs file doesn't wake it; NVML would.
fn asleep(gpu: &str) -> bool {
    let power = Path::new("/sys/bus/pci/devices").join(gpu).join("power");
    read(&power, "runtime_status").as_deref() == Some("suspended")
}

/// Temperature and fans of each NVIDIA GPU in `gpus`, or the note on why there are none.
/// A GPU for which `asleep` holds is not read.
fn nvidia(state: &Nvidia, gpus: &[String], asleep: &dyn Fn(&str) -> bool) -> Vec<Control> {
    let api = match state {
        Nvidia::Absent => return Vec::new(),
        Nvidia::Failed(why) => {
            return vec![
                Control::new("nvidia", "NVIDIA GPU", Kind::Readout(why.clone())).group("GPU"),
            ];
        }
        Nvidia::Pending => None,
        Nvidia::Loaded(api) => Some(api),
    };
    let shown = |r: io::Result<String>| r.unwrap_or_else(|e| format!("unreadable ({e})"));
    gpus.iter()
        .flat_map(|gpu| {
            if asleep(gpu) {
                return vec![
                    Control::new(
                        &format!("nvidia/{gpu}/asleep"),
                        "NVIDIA GPU",
                        Kind::Readout("GPU asleep".into()),
                    )
                    .group(&format!("NVIDIA GPU ({gpu})")),
                ];
            }
            // not loaded while another GPU sleeps
            let Some(api) = api else { return Vec::new() };
            let group = match api.name(gpu) {
                Ok(name) => format!("GPU ({name}, {gpu})"),
                Err(_) => format!("NVIDIA GPU ({gpu})"),
            };
            let temp = shown(api.temperature(gpu).map(|t| format!("{t} °C")));
            let mut v = vec![Control::new(
                &format!("nvidia/{gpu}/temp"),
                "GPU temperature",
                Kind::Readout(temp),
            )];
            match api.num_fans(gpu) {
                Ok(n) => v.extend((0..n).map(|fan| {
                    let duty = api.fan_duty(gpu, fan).map(|d| format!("duty {d} %"));
                    let value = match (api.fan_rpm(gpu, fan), duty) {
                        (Ok(rpm), Ok(d)) => format!("{rpm} RPM, {d}"),
                        (_, d) => shown(d),
                    };
                    Control::new(
                        &format!("nvidia/{gpu}/fan{}", fan + 1),
                        &format!("Fan {}", fan + 1),
                        Kind::Readout(value),
                    )
                })),
                // a passively cooled card has no fans to show
                Err(e) if e.kind() == io::ErrorKind::Unsupported => {}
                Err(e) => v.push(Control::new(
                    &format!("nvidia/{gpu}/fans"),
                    "Fans",
                    Kind::Readout(format!("unreadable ({e})")),
                )),
            }
            v.into_iter().map(|c| c.group(&group)).collect()
        })
        .collect()
}

/// The hwmon chip directories that have temperatures, fans or PWM channels, sorted. Peripheral
/// batteries (a mouse's or a controller's `power_supply`) are left out.
pub(crate) fn chips(root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|d| {
            let battery = fs::canonicalize(d.join("device"))
                .is_ok_and(|p| p.to_string_lossy().contains("/power_supply/"));
            !battery && !channels(d).is_empty()
        })
        .collect();
    dirs.sort_by_key(|d| hwmon_index(d));
    dirs
}

fn hwmon_index(dir: &Path) -> u32 {
    dir.file_name()
        .and_then(|n| n.to_str()?.strip_prefix("hwmon")?.parse().ok())
        .unwrap_or(u32::MAX)
}

/// The name of the device a hwmon chip belongs to (`nvme0`, `0000:04:00.0`), from its
/// `device` link; the hwmon directory's own name when there is no link.
pub(crate) fn device_name(dir: &Path) -> String {
    fs::canonicalize(dir.join("device"))
        .ok()
        .and_then(|p| Some(p.file_name()?.to_string_lossy().into_owned()))
        .or_else(|| Some(dir.file_name()?.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

/// `(kind, n)` for each `tempN_input`, `fanN_input` and `pwmN` file, sorted by kind, then n.
pub(crate) fn channels(dir: &Path) -> Vec<(&'static str, u32)> {
    let mut v: Vec<(&'static str, u32)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            ["temp", "fan", "pwm"].into_iter().find_map(|kind| {
                let rest = name.strip_prefix(kind)?;
                let n = match kind {
                    "pwm" => rest,
                    _ => rest.strip_suffix("_input")?,
                };
                Some((kind, n.parse().ok()?))
            })
        })
        .collect();
    v.sort_by_key(|&(kind, n)| (["temp", "fan", "pwm"].iter().position(|k| *k == kind), n));
    v
}

pub(crate) fn read(dir: &Path, file: &str) -> Option<String> {
    Some(fs::read_to_string(dir.join(file)).ok()?.trim().to_string())
}

/// A readable group name for a hwmon chip. Super I/O chips report their model (`it8689`,
/// `it87952`, `nct6798`), so they're matched by prefix.
fn chip_label(name: &str) -> String {
    match name {
        "coretemp" | "k10temp" => format!("CPU ({name})"),
        "gigabyte_wmi" => "Motherboard (Gigabyte WMI)".into(),
        n if ["it8", "nct6", "nct5"].iter().any(|p| n.starts_with(p)) => {
            format!("Motherboard Super I/O ({name})")
        }
        "nvme" => "NVMe SSD".into(),
        "acpitz" => "ACPI thermal zone".into(),
        n if n.starts_with("r8169") => "Network adapter".into(),
        n => n.into(),
    }
}

/// The meaning of a `pwmN_enable` value, by the kernel's hwmon ABI.
fn pwm_mode(enable: Option<&str>) -> String {
    match enable {
        Some("0") => "0, no control (full speed)".into(),
        Some("1") => "1, manual".into(),
        Some(v) => format!("{v}, automatic (chip or BIOS curve)"),
        None => "unknown".into(),
    }
}

/// One readout per temperature, fan and PWM channel of the chip `name` at `dir`. `device`
/// tells chips in the same group apart.
fn read_chip(dir: &Path, name: &str, device: Option<&str>) -> Vec<Control> {
    let group = match device {
        Some(d) => format!("{} ({d})", chip_label(name)),
        None => chip_label(name),
    };
    let chip = dir
        .file_name()
        .map_or(name.to_string(), |n| n.to_string_lossy().into());
    channels(dir)
        .into_iter()
        .map(|(kind, n)| {
            let label = read(dir, &format!("{kind}{n}_label"));
            let (default, value) = match kind {
                "temp" => (
                    format!("Temperature {n}"),
                    read(dir, &format!("temp{n}_input"))
                        .and_then(|v| v.parse::<f64>().ok())
                        .map_or("unreadable".into(), |m| {
                            // + 0.0 turns a rounded -0.0 (-40 millidegrees) into 0.0
                            format!("{:.1} °C", (m / 100.0).round() / 10.0 + 0.0)
                        }),
                ),
                "fan" => (
                    format!("Fan {n}"),
                    read(dir, &format!("fan{n}_input"))
                        .map_or("unreadable".into(), |v| format!("{v} RPM")),
                ),
                _ => (
                    format!("PWM {n}"),
                    match read(dir, &format!("pwm{n}")).and_then(|v| v.parse::<u32>().ok()) {
                        Some(d) => format!(
                            "{d}/255 ({} %), mode {}",
                            u64::from(d) * 100 / 255,
                            pwm_mode(read(dir, &format!("pwm{n}_enable")).as_deref())
                        ),
                        None => "unreadable".into(),
                    },
                ),
            };
            let file = if kind == "pwm" {
                format!("pwm{n}")
            } else {
                format!("{kind}{n}_input")
            };
            Control::new(
                &format!("{chip}/{file}"),
                &label.unwrap_or(default),
                Kind::Readout(value),
            )
            .group(&group)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake `/sys/class/hwmon` under the temp dir, unique per test.
    fn fake(test: &str, chips: &[(&str, &[(&str, &str)])]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rgbgui-fans-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (dir, files) in chips {
            let d = root.join(dir);
            fs::create_dir_all(&d).unwrap();
            for (f, v) in *files {
                fs::write(d.join(f), format!("{v}\n")).unwrap();
            }
        }
        root
    }

    fn readout(c: &Control) -> &str {
        match &c.kind {
            Kind::Readout(s) => s,
            k => panic!("{k:?}"),
        }
    }

    #[test]
    fn reads_temperatures_fans_and_pwm_with_labels_and_modes() {
        let root = fake(
            "chip",
            &[(
                "hwmon7",
                &[
                    ("name", "it8689"),
                    ("temp1_input", "42850"),
                    ("temp1_label", "CPU"),
                    ("temp2_input", "39000"),
                    ("fan1_input", "1234"),
                    ("pwm1", "128"),
                    ("pwm1_enable", "2"),
                    ("pwm2", "255"),
                    ("pwm2_enable", "1"),
                    ("temp1_max", "90000"),
                ],
            )],
        );
        let c = read_chip(&root.join("hwmon7"), "it8689", None);
        let got: Vec<(&str, &str, &str)> =
            c.iter().map(|c| (&*c.id, &*c.label, readout(c))).collect();
        assert_eq!(
            got,
            [
                ("hwmon7/temp1_input", "CPU", "42.9 °C"),
                ("hwmon7/temp2_input", "Temperature 2", "39.0 °C"),
                ("hwmon7/fan1_input", "Fan 1", "1234 RPM"),
                (
                    "hwmon7/pwm1",
                    "PWM 1",
                    "128/255 (50 %), mode 2, automatic (chip or BIOS curve)"
                ),
                ("hwmon7/pwm2", "PWM 2", "255/255 (100 %), mode 1, manual"),
            ]
        );
        assert!(
            c.iter()
                .all(|c| c.group.as_deref() == Some("Motherboard Super I/O (it8689)"))
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_peripheral_battery_is_left_out_by_its_power_supply_link() {
        // a controller's battery hwmon has a temperature too: only its link sets it apart
        let root = fake(
            "battery",
            &[
                ("hwmon3", &[("name", "steam_xyz"), ("temp1_input", "30000")]),
                ("hwmon4", &[("name", "nvme"), ("temp1_input", "40000")]),
                ("power_supply/steam-xyz", &[]),
            ],
        );
        std::os::unix::fs::symlink(
            root.join("power_supply/steam-xyz"),
            root.join("hwmon3/device"),
        )
        .unwrap();
        let names: Vec<String> = chips(&root)
            .iter()
            .map(|d| read(d, "name").unwrap())
            .collect();
        assert_eq!(names, ["nvme"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn no_fans_say_so() {
        let root = fake(
            "nofans",
            &[("hwmon0", &[("name", "acpitz"), ("temp1_input", "16800")])],
        );
        let c = sensors(&root);
        let get = |id: &str| readout(c.iter().find(|c| c.id == id).unwrap()).to_string();
        assert_eq!(get("no_fans"), "no fan sensors in hwmon");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn chips_with_the_same_name_get_their_device_in_the_group() {
        let root = fake(
            "twins",
            &[
                ("hwmon1", &[("name", "nvme"), ("temp1_input", "40000")]),
                ("hwmon2", &[("name", "nvme"), ("temp1_input", "41000")]),
                ("hwmon3", &[("name", "acpitz"), ("temp1_input", "16800")]),
                ("dev/nvme0", &[]),
                ("dev/nvme1", &[]),
            ],
        );
        for (h, d) in [("hwmon1", "nvme0"), ("hwmon2", "nvme1")] {
            std::os::unix::fs::symlink(root.join("dev").join(d), root.join(h).join("device"))
                .unwrap();
        }
        let groups: Vec<String> = sensors(&root)
            .iter()
            .filter_map(|c| c.group.clone())
            .collect();
        assert_eq!(
            groups,
            [
                "NVMe SSD (nvme0)",
                "NVMe SSD (nvme1)",
                "ACPI thermal zone",
                "Motherboard fans"
            ]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn two_network_adapters_with_bus_ids_in_their_names_stay_apart() {
        let root = fake(
            "nics",
            &[
                (
                    "hwmon1",
                    &[("name", "r8169_0_400:00"), ("temp1_input", "44000")],
                ),
                (
                    "hwmon2",
                    &[("name", "r8169_0_500:00"), ("temp1_input", "45000")],
                ),
                ("dev/0000:04:00.0", &[]),
                ("dev/0000:05:00.0", &[]),
            ],
        );
        for (h, d) in [("hwmon1", "0000:04:00.0"), ("hwmon2", "0000:05:00.0")] {
            std::os::unix::fs::symlink(root.join("dev").join(d), root.join(h).join("device"))
                .unwrap();
        }
        let groups: Vec<String> = sensors(&root)
            .iter()
            .filter_map(|c| c.group.clone())
            .filter(|g| g.starts_with("Network"))
            .collect();
        assert_eq!(
            groups,
            [
                "Network adapter (0000:04:00.0)",
                "Network adapter (0000:05:00.0)"
            ]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn readouts_survive_odd_values() {
        let root = fake(
            "odd",
            &[(
                "hwmon9",
                &[
                    ("name", "x"),
                    ("temp1_input", "-40"),
                    ("pwm1", "4294967295"),
                ],
            )],
        );
        let c = read_chip(&root.join("hwmon9"), "x", None);
        assert_eq!(readout(&c[0]), "0.0 °C");
        assert!(readout(&c[1]).starts_with("4294967295/255"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn super_io_chips_are_known_by_their_model_prefix() {
        for n in ["it8689", "it87952", "it87", "nct6798", "nct5585"] {
            assert_eq!(chip_label(n), format!("Motherboard Super I/O ({n})"));
        }
        assert_eq!(chip_label("amdgpu"), "amdgpu");
    }

    #[test]
    fn chips_skip_empty_ones_and_sort_by_number() {
        let root = fake(
            "list",
            &[
                ("hwmon10", &[("name", "nvme"), ("temp1_input", "40000")]),
                ("hwmon2", &[("name", "acpitz"), ("temp1_input", "16800")]),
                (
                    "hwmon1",
                    &[("name", "hidpp_battery_4"), ("in0_input", "4000")],
                ),
            ],
        );
        let names: Vec<String> = chips(&root)
            .iter()
            .map(|d| read(d, "name").unwrap())
            .collect();
        assert_eq!(names, ["acpitz", "nvme"]);
        fs::remove_dir_all(root).unwrap();
    }

    /// A fake NVML: one GPU with a name, a temperature and these fans' `(duty, rpm)`.
    struct FakeNvml {
        fans: io::Result<Vec<(u32, Option<u32>)>>,
        temp: Option<u32>,
    }

    impl nvml::Api for FakeNvml {
        fn name(&self, _: &str) -> io::Result<String> {
            Ok("NVIDIA GeForce RTX 4060 Ti".into())
        }
        fn temperature(&self, _: &str) -> io::Result<u32> {
            self.temp.ok_or_else(|| io::Error::other("GPU is lost"))
        }
        fn num_fans(&self, _: &str) -> io::Result<u32> {
            match &self.fans {
                Ok(f) => Ok(f.len() as u32),
                Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
            }
        }
        fn fan_duty(&self, _: &str, fan: u32) -> io::Result<u32> {
            Ok(self.fans.as_ref().unwrap()[fan as usize].0)
        }
        fn fan_rpm(&self, _: &str, fan: u32) -> io::Result<u32> {
            self.fans.as_ref().unwrap()[fan as usize]
                .1
                .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "no"))
        }
    }

    fn shown(state: &Nvidia) -> Vec<(String, String, String)> {
        shown_asleep(state, false)
    }

    fn shown_asleep(state: &Nvidia, sleeping: bool) -> Vec<(String, String, String)> {
        nvidia(state, &["0000:01:00.0".into()], &|_| sleeping)
            .iter()
            .map(|c| {
                let group = c.group.clone().unwrap_or_default();
                (group, c.label.clone(), readout(c).to_string())
            })
            .collect()
    }

    #[test]
    fn nvidia_gpu_shows_temperature_and_fans_with_stopped_fans_as_zero() {
        let fake = FakeNvml {
            fans: Ok(vec![(0, Some(0)), (30, None)]),
            temp: Some(39),
        };
        let g = "GPU (NVIDIA GeForce RTX 4060 Ti, 0000:01:00.0)";
        assert_eq!(
            shown(&Nvidia::Loaded(Box::new(fake))),
            [
                (g.into(), "GPU temperature".into(), "39 °C".into()),
                (g.into(), "Fan 1".into(), "0 RPM, duty 0 %".into()),
                (g.into(), "Fan 2".into(), "duty 30 %".into()),
            ]
        );
    }

    #[test]
    fn nvidia_read_errors_show_and_a_fanless_card_shows_no_fans() {
        let fake = FakeNvml {
            fans: Err(io::Error::new(io::ErrorKind::Unsupported, "Not Supported")),
            temp: None,
        };
        let s = shown(&Nvidia::Loaded(Box::new(fake)));
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].2, "unreadable (GPU is lost)");
        let fake = FakeNvml {
            fans: Err(io::Error::other("Unknown Error")),
            temp: Some(40),
        };
        let s = shown(&Nvidia::Loaded(Box::new(fake)));
        assert_eq!(s[1].1, "Fans");
        assert_eq!(s[1].2, "unreadable (Unknown Error)");
    }

    #[test]
    fn a_sleeping_gpu_is_not_read() {
        let fake = || FakeNvml {
            fans: Ok(vec![(0, Some(0))]),
            temp: Some(39),
        };
        let s = shown_asleep(&Nvidia::Loaded(Box::new(fake())), true);
        let g = "NVIDIA GPU (0000:01:00.0)";
        assert_eq!(s, [(g.into(), "NVIDIA GPU".into(), "GPU asleep".into())]);
        assert_eq!(shown_asleep(&Nvidia::Pending, true), s);
        assert!(shown(&Nvidia::Pending).is_empty());
    }

    #[test]
    fn missing_nvml_says_what_to_install_and_an_old_one_says_why() {
        let missing = io::Error::new(io::ErrorKind::NotFound, "libnvidia-ml.so.1 not found");
        let old = io::Error::new(
            io::ErrorKind::Unsupported,
            "NVML too old: nvmlDeviceGetName missing; update the NVIDIA driver",
        );
        assert_eq!(
            shown(&from_load(Err::<FakeNvml, _>(old))),
            [(
                "GPU".into(),
                "NVIDIA GPU".into(),
                "NVML failed: NVML too old: nvmlDeviceGetName missing; update the NVIDIA driver"
                    .into()
            )]
        );
        assert_eq!(
            shown(&from_load(Err::<FakeNvml, _>(missing))),
            [(
                "GPU".into(),
                "NVIDIA GPU".into(),
                "install the NVIDIA driver's NVML (nvidia-utils) for readings".into()
            )]
        );
        assert!(shown(&Nvidia::Absent).is_empty());
    }

    #[test]
    fn set_is_refused() {
        let e = Fans {
            nvidia: Nvidia::Absent,
        }
        .set("x", &Value::Trigger)
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
    }

    /// Reads the real machine; prints what the app would show. Read-only.
    #[test]
    #[ignore]
    fn prints_this_machine() {
        let mut f = probe().unwrap().pop().unwrap();
        for c in f.controls().unwrap() {
            println!("{:?} | {} | {}", c.group, c.label, readout(&c));
        }
    }
}
