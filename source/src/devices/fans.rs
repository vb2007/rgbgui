//! Fans and temperatures, read-only (#75).
//!
//! Reads the kernel's hwmon sysfs files (`/sys/class/hwmon/*`): temperatures, fan speeds and PWM
//! channels with their `pwmN_enable` mode. It writes nothing. Fan writes wait for the design on
//! #75: a stopped fan can overheat parts.
//!
//! The GPU (NVIDIA proprietary driver) has no hwmon chip. Its temperature and fan duty come from
//! `nvidia-smi`, read-only, when `/proc/driver/nvidia/gpus` exists.

use crate::model::{Control, Device, DeviceKind, Kind, Value};
use std::{
    fs, io,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const HWMON: &str = "/sys/class/hwmon";
const NVIDIA_GPUS: &str = "/proc/driver/nvidia/gpus";
const NVIDIA_SMI_TIMEOUT: Duration = Duration::from_secs(2);

/// One device for every hwmon chip and NVIDIA GPU on the machine. Probing only lists sysfs.
pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    let gpu = Path::new(NVIDIA_GPUS).exists();
    if chips(Path::new(HWMON)).is_empty() && !gpu {
        return Ok(Vec::new());
    }
    Ok(vec![Box::new(Fans { gpu })])
}

pub struct Fans {
    gpu: bool,
}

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

    /// Read fresh on every call; the app refreshes read-only values every 30 s.
    fn controls(&mut self) -> io::Result<Vec<Control>> {
        let mut out: Vec<Control> = chips(Path::new(HWMON))
            .iter()
            .flat_map(|dir| read_chip(dir))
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
        if self.gpu {
            out.extend(gpu_controls(nvidia_smi()));
        }
        Ok(out)
    }

    fn set(&mut self, _control: &str, _value: &Value) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "fans and temperatures are read-only for now (#75)",
        ))
    }
}

/// The hwmon chip directories that have temperatures, fans or PWM channels, sorted. Peripheral
/// batteries (a mouse's or a controller's `power_supply`) are left out.
fn chips(root: &Path) -> Vec<PathBuf> {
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

/// `(kind, n)` for each `tempN_input`, `fanN_input` and `pwmN` file, sorted by kind, then n.
fn channels(dir: &Path) -> Vec<(&'static str, u32)> {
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

fn read(dir: &Path, file: &str) -> Option<String> {
    Some(fs::read_to_string(dir.join(file)).ok()?.trim().to_string())
}

/// A readable group name for a hwmon chip.
fn chip_label(name: &str) -> String {
    match name {
        "coretemp" | "k10temp" => format!("CPU ({name})"),
        "gigabyte_wmi" => "Motherboard (Gigabyte WMI)".into(),
        "it87" | "nct6775" | "nct6683" => format!("Motherboard Super I/O ({name})"),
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

/// One readout per temperature, fan and PWM channel of the chip at `dir`.
fn read_chip(dir: &Path) -> Vec<Control> {
    let name = read(dir, "name").unwrap_or_else(|| "hwmon".into());
    let group = chip_label(&name);
    let chip = dir
        .file_name()
        .map_or(name.clone(), |n| n.to_string_lossy().into());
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
                            format!("{:.1} °C", (m / 100.0).round() / 10.0)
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
                            d * 100 / 255,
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

/// `nvidia-smi`'s CSV, one line per GPU, or empty when it fails or takes longer than
/// [`NVIDIA_SMI_TIMEOUT`]: it runs on the device worker, so a hang would hold up every device.
fn nvidia_smi() -> String {
    let mut cmd = Command::new("nvidia-smi");
    cmd.args([
        "--query-gpu=index,name,temperature.gpu,fan.speed",
        "--format=csv,noheader,nounits",
    ]);
    output_within(cmd, NVIDIA_SMI_TIMEOUT)
}

/// The command's stdout if it succeeds within `timeout`; otherwise it is killed and this is empty.
fn output_within(mut cmd: Command, timeout: Duration) -> String {
    let Ok(mut child) = cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
        return String::new();
    };
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if start.elapsed() < timeout => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return String::new();
            }
        }
    }
    // The output is a few lines, well under the pipe buffer, so it can't block the child.
    let mut out = String::new();
    let _ = child.stdout.take().map(|mut o| o.read_to_string(&mut out));
    out
}

/// Readouts from `nvidia-smi` CSV lines: `index, name, temperature, fan %`.
fn gpu_controls(csv: String) -> Vec<Control> {
    let mut out = Vec::new();
    for line in csv.lines() {
        let f: Vec<&str> = line.split(',').map(str::trim).collect();
        let [index, name, temp, fan] = f[..] else {
            continue;
        };
        let group = format!("GPU {index} ({name})");
        let known = |v: &str| !v.is_empty() && !v.starts_with('[') && v != "N/A";
        let temp = if known(temp) {
            format!("{temp} °C")
        } else {
            "unknown".into()
        };
        let fan = if known(fan) {
            format!("{fan} %")
        } else {
            "unknown".into()
        };
        out.push(
            Control::new(
                &format!("gpu{index}/temp"),
                "Temperature",
                Kind::Readout(temp),
            )
            .group(&group),
        );
        out.push(
            Control::new(&format!("gpu{index}/fan"), "Fan duty", Kind::Readout(fan)).group(&group),
        );
    }
    if out.is_empty() {
        out.push(
            Control::new(
                "gpu",
                "NVIDIA GPU",
                Kind::Readout("nvidia-smi gave no reading".into()),
            )
            .group("GPU"),
        );
    }
    out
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
                    ("name", "it87"),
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
        let c = read_chip(&root.join("hwmon7"));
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
                .all(|c| c.group.as_deref() == Some("Motherboard Super I/O (it87)"))
        );
        fs::remove_dir_all(root).unwrap();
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

    #[test]
    fn gpu_lines_parse_and_unknowns_say_so() {
        let c = gpu_controls("0, NVIDIA GeForce RTX 4060 Ti, 38, 0\n1, Other, [N/A], N/A\n".into());
        let got: Vec<(&str, &str)> = c.iter().map(|c| (&*c.id, readout(c))).collect();
        assert_eq!(
            got,
            [
                ("gpu0/temp", "38 °C"),
                ("gpu0/fan", "0 %"),
                ("gpu1/temp", "unknown"),
                ("gpu1/fan", "unknown")
            ]
        );
        assert_eq!(
            c[0].group.as_deref(),
            Some("GPU 0 (NVIDIA GeForce RTX 4060 Ti)")
        );
        assert_eq!(
            readout(&gpu_controls(String::new())[0]),
            "nvidia-smi gave no reading"
        );
    }

    #[test]
    fn a_hung_command_is_killed_at_the_timeout() {
        let t = Instant::now();
        let mut sleep = Command::new("sleep");
        sleep.arg("5");
        assert_eq!(output_within(sleep, Duration::from_millis(100)), "");
        assert!(t.elapsed() < Duration::from_secs(2));
        let mut echo = Command::new("echo");
        echo.arg("0, GPU, 40, 0");
        assert_eq!(
            output_within(echo, Duration::from_secs(2)),
            "0, GPU, 40, 0\n"
        );
        assert_eq!(
            output_within(Command::new("false"), Duration::from_secs(2)),
            ""
        );
    }

    #[test]
    fn set_is_refused() {
        let e = Fans { gpu: false }.set("x", &Value::Trigger).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Unsupported);
    }

    /// Reads the real machine; prints what the app would show. Read-only.
    #[test]
    #[ignore]
    fn prints_this_machine() {
        let mut f = Fans {
            gpu: Path::new(NVIDIA_GPUS).exists(),
        };
        for c in f.controls().unwrap() {
            println!("{:?} | {} | {}", c.group, c.label, readout(&c));
        }
    }
}
