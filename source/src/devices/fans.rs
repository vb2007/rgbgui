//! Fans and temperatures (#75).
//!
//! Reads the kernel's hwmon sysfs files (`/sys/class/hwmon/*`): temperatures, fan speeds and PWM
//! channels with their `pwmN_enable` mode. It writes no fan itself: a curve the user picks goes
//! to the root helper `rgbgui-fand` (#196, #260), which keeps the floors, the failsafe and the
//! restore on exit, and keeps running the curves when the app is closed.
//!
//! The NVIDIA proprietary driver exposes no hwmon chip. An NVIDIA GPU (`/proc/driver/nvidia/gpus`)
//! is read through the driver's own NVML instead (#185), the app's one optional vendor library,
//! loaded on the first read while no GPU is asleep (runtime-suspended, which NVML would wake);
//! without it the GPU gets a readout saying what to install.

use crate::fand::client::{exchange, request as fand, socket as fand_socket};
use crate::fand::control::{Curve, FLOOR};
use crate::fand::other_talkers;
use crate::model::{Control, Device, DeviceKind, Kind, Value, Watcher, is_refusal, refusal};
use crate::nvml;
use serde_json::{Value as Json, json};
use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const HWMON: &str = "/sys/class/hwmon";
pub const NVIDIA_GPUS: &str = "/proc/driver/nvidia/gpus";

/// How long one read of the page waits for the chips, all together.
const CHIP_WAIT: Duration = Duration::from_secs(1);

/// The chip reads that haven't come back, by directory, chip name and device.
type Stuck = HashMap<(PathBuf, String, String), Receiver<Vec<Control>>>;

/// One device for every hwmon chip (and NVIDIA GPU) on the machine. Probing only lists sysfs.
pub fn probe() -> io::Result<Vec<Box<dyn Device>>> {
    let gpu = Path::new(NVIDIA_GPUS).exists();
    if chips(Path::new(HWMON)).is_empty() && !gpu {
        return Ok(Vec::new());
    }
    let nvidia = if gpu { Nvidia::Pending } else { Nvidia::Absent };
    Ok(vec![Box::new(Fans {
        nvidia,
        stuck: Stuck::new(),
        fand: fand_socket(),
        heard: Heard::default(),
        picked: None,
    })])
}

pub struct Fans {
    nvidia: Nvidia,
    stuck: Stuck,
    /// rgbgui-fand's socket.
    fand: PathBuf,
    heard: Heard,
    /// Tells the watcher that a curve was picked.
    picked: Option<Sender<()>>,
}

/// What the last requests to the helper brought.
#[derive(Default)]
struct Heard {
    /// Its last status.
    status: Option<Json>,
    /// It didn't answer the last request in time.
    silent: bool,
}

/// How long a read of the page waits for a helper that didn't answer the last time (#1108): this
/// runs on the thread that serves every device. A change by the user always gets the whole time.
/// shortcut: a helper that always takes longer than this counts as silent until the next change;
/// ask it on a thread of its own, as the chips are, if one turns up.
const SILENT_WAIT: Duration = Duration::from_millis(500);

/// After a pick the page is read this often, until the helper is done with its check of the fan
/// (about 10 s): the timed refresh alone would show "testing" for up to 30 s.
const READS: u32 = 4;
const READ_EVERY: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 4000 });

/// The NVIDIA readout's source: no NVIDIA GPU, NVML not loaded yet, loaded, or why it failed.
enum Nvidia {
    Absent,
    Pending,
    Loaded(Box<dyn nvml::Api>),
    Failed(String),
}

const NO_NVML: &str =
    "install the rest of NVIDIA's driver (nvidia-utils) for readings, then restart RGB GUI";

/// Also without NVIDIA's own driver, so it doesn't say that there's no NVIDIA card.
const NVIDIA_ONLY: &str = "RGB GUI can only control the fans of NVIDIA graphics cards, with \
     NVIDIA's own driver";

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
        let mut out = sensors(Path::new(HWMON), &mut self.stuck);
        out.extend(nvidia(&self.nvidia, &gpus, &asleep));
        let mut fans = fan_control(&self.fand, &mut self.heard);
        // the helper would have no fan to control here, so don't tell the user to set it up
        if matches!(self.nvidia, Nvidia::Absent)
            && let [only] = &mut fans[..]
            && only.id == "fand"
        {
            only.kind = Kind::Readout(NVIDIA_ONLY.into());
        }
        out.extend(fans);
        // the helper's and the drivers' reasons start small
        for c in &mut out {
            if let Kind::Readout(t) = &mut c.kind
                && let Some(first) = t.get_mut(..1)
            {
                first.make_ascii_uppercase();
            }
        }
        Ok(out)
    }

    fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
        let (fan, row) = control
            .strip_prefix(FAN)
            .and_then(|c| c.rsplit_once(CURVE))
            .unwrap_or_default();
        let done = match (row, own_at(row), value) {
            ("", _, Value::Index(i)) if !fan.is_empty() => {
                set_curve(&self.fand, fan, Change::Pick(*i), &mut self.heard)
            }
            (_, Some(i), Value::Number(duty)) => {
                set_curve(&self.fand, fan, Change::Move(i, *duty), &mut self.heard)
            }
            _ => Err(refusal(
                io::ErrorKind::Unsupported,
                "only the fan curves can be set",
            )),
        };
        // also after an error: the helper may run the curve all the same, only not have saved it
        if !matches!(&done, Err(e) if is_refusal(e))
            && let Some(picked) = &self.picked
        {
            let _ = picked.send(());
        }
        done
    }

    fn watcher(&mut self) -> Option<Watcher> {
        let (picked, picks) = channel();
        self.picked = Some(picked.clone());
        let mut left = 0;
        Some(Box::new(move || {
            let _open = &picked; // without the device it waits on, like every other watcher
            if left == 0 {
                let _ = picks.recv();
                left = READS;
            }
            while picks.recv_timeout(READ_EVERY).is_ok() {
                left = READS;
            }
            left -= 1;
            Ok(())
        }))
    }
}

/// The curves the user can pick, as (°C, duty %) points. Automatic hands the fan back to the
/// card or the BIOS, and is what every fan shows until the user picks another. The helper
/// never runs a fan below its floor.
const PRESETS: [(&str, &[(f32, u8)]); 5] = [
    ("Automatic", &[]),
    ("Quiet", &[(40.0, 30), (60.0, 40), (75.0, 70), (85.0, 100)]),
    (
        "Balanced",
        &[(40.0, 35), (60.0, 55), (75.0, 80), (85.0, 100)],
    ),
    ("Performance", &[(35.0, 50), (55.0, 70), (70.0, 100)]),
    ("Full speed", &[(0.0, 100)]),
];

/// The last choice, after the presets: a curve of the user's own, with a slider for each of these
/// temperatures (°C), in steps of `OWN_STEP` %. No preset has the same ones.
const CUSTOM: usize = PRESETS.len();
const OWN: [u8; 5] = [40, 50, 60, 70, 80];
const OWN_STEP: u8 = 5;
/// Its fixed end, as the presets have it: a card this hot is in the helper's failsafe anyway.
const OWN_END: (f32, u8) = (85.0, 100);
/// What Custom starts from on a fan that has no curve yet.
const BALANCED: usize = 2;

const NO_FANS: &str = "the fan helper found no fan it can control. After an update of the NVIDIA \
     driver, restart the PC; otherwise see: journalctl -u rgbgui-fand";
/// Also after a line of fans.conf that can't be read. A readout starts with a capital here, which a
/// file's name mustn't.
const UNSAVED: &str = "a restart may change what is set here, as fans.conf couldn't be read or \
     saved. Picking a fan's curve again may save it. If this line stays, see: journalctl -u \
     rgbgui-fand. Once the file can be read, restart the helper and pick the curves again";
/// The same words at every try, so that a screen reader isn't told again.
const SILENT: &str = "the fan helper isn't answering";
const FAN: &str = "fand:";
const CURVE: &str = ".curve";
const OWN_HELP: &str = "From 85 °C on, the fan always runs at full speed. A slider moves the \
     others along where needed, so that the fan never slows down as it gets hotter. Picking \
     another curve replaces these speeds.";

/// On the first fan's "Curve" only: it's the same for all of them.
const CURVE_HELP: &str = "Automatic leaves the fan to the PC, as without RGB GUI. A curve works \
     without the app too, and gives full speed when it gets hot. Switched from Automatic, the fan \
     first runs loud for about 5 s, as a test.";

/// The slider of the control id's end `.40`, by its place in `OWN`.
fn own_at(id: &str) -> Option<usize> {
    let at = id.strip_prefix('.')?;
    OWN.iter().position(|t| t.to_string() == at)
}

/// The curve the helper keeps for a fan, or None while it has none.
fn curve_of(fan: &Json) -> Option<Curve> {
    let points = fan["curve"].as_array()?.iter();
    let points = points.map(|p| Some((p[0].as_f64()? as f32, u8::try_from(p[1].as_u64()?).ok()?)));
    Curve::new(points.collect::<Option<_>>()?).ok()
}

/// The choice a fan is set to: Automatic while the helper keeps no curve for it, Custom for a
/// curve that is no preset (from the sliders, or written into fans.conf by hand). A fan the
/// helper handed back (a stall, a failed write) keeps its curve and shows it, with the note
/// saying why, so picking Automatic is what clears it.
fn choice_of(fan: &Json) -> usize {
    if fan["curve"].is_null() {
        return 0;
    }
    let curve = curve_of(fan);
    let points = curve.as_ref().map(Curve::points);
    let preset = PRESETS.iter().position(|(_, p)| Some(*p) == points);
    preset.unwrap_or(CUSTOM)
}

/// The lowest speed the sliders offer: the helper's own minimum for this fan.
fn own_floor(fan: &Json) -> u8 {
    let floor = fan["floor"].as_u64().map_or(FLOOR, |f| f.min(100) as u8);
    floor.max(FLOOR).next_multiple_of(OWN_STEP)
}

/// What the sliders show for `curve`: its speeds at their temperatures, rounded to their step,
/// and never falling with the heat.
fn own_duties(curve: &Curve, floor: u8) -> [u8; OWN.len()] {
    let mut least = floor;
    OWN.map(|t| {
        least = least.max(own_step(curve.duty(t.into()).into()));
        least
    })
}

fn own_step(duty: f32) -> u8 {
    (duty.clamp(0.0, 100.0) / f32::from(OWN_STEP)).round() as u8 * OWN_STEP
}

fn own_points(duties: [u8; OWN.len()]) -> Vec<(f32, u8)> {
    let points = OWN.iter().map(|&t| f32::from(t)).zip(duties);
    points.chain([OWN_END]).collect()
}

/// `[[50.0, 60], [70.0, 80]]` → "50 °C → 60 %, 70 °C → 80 %".
fn curve_text(curve: &Json) -> String {
    let points: Vec<String> = curve
        .as_array()
        .into_iter()
        .flatten()
        // the helper keeps °C as f32: printed as one, 37.3 stays 37.3
        .map(|p| {
            format!(
                "{} °C → {} %",
                p[0].as_f64().unwrap_or(f64::NAN) as f32,
                p[1]
            )
        })
        .collect();
    points.join(", ")
}

/// `nvml@<pci>/fanN` → "GPU fan N+1" (with the card's bus id when `cards` > 1);
/// `<chip>@<device>/pwmN` → "Fan header N (<chip>)".
fn fan_label(id: &str, cards: usize) -> String {
    let (owner, channel) = id.rsplit_once('/').unwrap_or(("", id));
    if let Some(n) = channel
        .strip_prefix("fan")
        .and_then(|n| n.parse::<u32>().ok())
        && let Some(pci) = owner.strip_prefix("nvml@")
    {
        return match cards {
            0 | 1 => format!("GPU fan {}", n + 1),
            _ => format!("GPU fan {} ({pci})", n + 1),
        };
    }
    let chip = owner.split('@').next().unwrap_or(owner);
    match channel.strip_prefix("pwm") {
        Some(n) => format!("Fan header {n} ({chip})"),
        None => id.to_string(),
    }
}

/// The temperature a fan follows: its own card's for a GPU fan, the CPU's for a header.
fn sensor_for(fan: &str, status: &Json) -> Option<String> {
    if let Some(card) = fan.strip_prefix("nvml@").and_then(|f| f.rsplit_once('/')) {
        return Some(format!("nvml@{}/temp", card.0));
    }
    status["sensors"]
        .as_array()?
        .iter()
        .find(|s| s["class"] == "Cpu")
        .and_then(|s| s["id"].as_str())
        .map(String::from)
}

/// What the user reads when the helper can't be reached or refuses.
fn why(e: &io::Error) -> String {
    // the tests' results mustn't depend on what this PC runs
    let proc = if cfg!(test) { "/dev/null" } else { "/proc" };
    why_beside(e, &other_talkers(Path::new(proc)).0)
}

/// `others`: the fan programs whose service runs now. The helper refuses to start beside them,
/// but its own process among them means it did start, so then they aren't the reason (#366).
fn why_beside(e: &io::Error, others: &[String]) -> String {
    let refused = !others.is_empty() && !others.iter().any(|o| o == "rgbgui-fand");
    match e.kind() {
        // the helper's own refusal
        io::ErrorKind::Other => e.to_string(),
        io::ErrorKind::PermissionDenied => {
            "join the rgbgui group, then log in again:\nsudo usermod -aG rgbgui $USER".into()
        }
        _ if refused => {
            let names: Vec<&str> = others
                .iter()
                .map(|o| match o.as_str() {
                    "coolercontrold" => "CoolerControl",
                    o => o,
                })
                .collect();
            format!(
                "only one program can control the fans. Running now: {}. To use the fan helper \
                 instead, once it's installed:\nsudo systemctl disable --now {}; sudo systemctl \
                 enable --now rgbgui-fand.socket rgbgui-fand.service",
                names.join(" and "),
                others.join(" ")
            )
        }
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            "the fan helper isn't running; once it's installed:\n\
             sudo systemctl enable --now rgbgui-fand.socket rgbgui-fand.service"
                .into()
        }
        // a timeout already says so
        io::ErrorKind::TimedOut => e.to_string(),
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe => {
            "the fan helper closed the connection before it answered (a change may still apply)"
                .into()
        }
        _ => format!("the fan helper didn't answer: {e}"),
    }
}

/// What the user changed on a fan: another choice in its list, or one of Custom's sliders (its
/// place in `OWN`, and the speed in %).
enum Change {
    Pick(usize),
    Move(usize, f32),
}

/// Errors carry the same words as the section, as `Other`: a missing helper isn't a
/// disconnected device, nor a missing device permission.
fn set_curve(socket: &Path, fan: &str, change: Change, heard: &mut Heard) -> io::Result<()> {
    let done = send_curve(socket, fan, change);
    heard.silent = is_timeout(&done);
    done.map_err(|e| match is_refusal(&e) {
        true => e,
        false => io::Error::other(why(&e)),
    })
}

fn is_timeout<T>(r: &io::Result<T>) -> bool {
    matches!(r, Err(e) if e.kind() == io::ErrorKind::TimedOut)
}

fn send_curve(socket: &Path, fan: &str, change: Change) -> io::Result<()> {
    if let Change::Pick(0) = change {
        return match fand(socket, &json!({"cmd": "release", "channel": fan})) {
            // nothing to hand back: it already runs on its own
            Err(e) if e.to_string() == "not controlled" => Ok(()),
            r => r.map(drop),
        };
    }
    let status = fand(socket, &json!({"cmd": "status"})).map_err(|e| match e.kind() {
        // the change itself wasn't sent yet; the same kind, as `set_curve` looks at it
        io::ErrorKind::TimedOut => {
            io::Error::new(e.kind(), format!("{SILENT}. Nothing was changed"))
        }
        _ => e,
    })?;
    let mut fans = status["fans"].as_array().into_iter().flatten();
    let now = fans.find(|f| f["id"] == fan).unwrap_or(&Json::Null);
    let floor = own_floor(now);
    let own = curve_of(now).filter(|_| choice_of(now) == CUSTOM);
    // a custom curve keeps the temperature it follows, which fans.conf may set to another one
    let kept = match (&change, &own) {
        (Change::Pick(CUSTOM) | Change::Move(..), Some(_)) => now["sensor"].as_str(),
        _ => None,
    };
    let sensor = kept.map(String::from).or_else(|| sensor_for(fan, &status));
    // shortcut: a minimum speed written into fans.conf by hand isn't kept, as the helper doesn't
    // report it; add it to the helper's status if somebody uses one
    let points = match (change, own) {
        // unless fans.conf is behind: then it's sent once more, so that the helper saves it
        (Change::Pick(CUSTOM), Some(_))
            if now["controlled"] == true && status["unsaved"] != true =>
        {
            return Ok(());
        }
        // picked again for a fan the helper handed back
        (Change::Pick(CUSTOM), Some(own)) => own.points().to_vec(),
        (Change::Pick(CUSTOM), None) => {
            let balanced = || Curve::new(PRESETS[BALANCED].1.to_vec());
            let from = curve_of(now).map_or_else(balanced, Ok);
            own_points(own_duties(&from.map_err(io::Error::other)?, floor))
        }
        (Change::Pick(preset), _) => match PRESETS.get(preset) {
            Some((_, points)) => points.to_vec(),
            None => return Err(refusal(io::ErrorKind::Other, "no such curve")),
        },
        (Change::Move(i, duty), Some(own)) => {
            let duty = own_step(duty).clamp(floor, 100);
            let mut duties = own_duties(&own, floor);
            duties[..i].iter_mut().for_each(|d| *d = duty.min(*d));
            duties[i..].iter_mut().for_each(|d| *d = duty.max(*d));
            duties[i] = duty;
            own_points(duties)
        }
        // never a way onto a curve: the fan may be on Automatic again by now
        (Change::Move(..), None) => {
            return Err(refusal(
                io::ErrorKind::Other,
                "this fan isn't on a custom curve now",
            ));
        }
    };
    let sensor = sensor.ok_or_else(|| {
        refusal(
            io::ErrorKind::Other,
            "no CPU temperature for this fan to follow",
        )
    })?;
    let points: Vec<_> = points.iter().map(|(t, d)| json!([t, d])).collect();
    fand(
        socket,
        &json!({"cmd": "set-curve", "channel": fan, "sensor": sensor, "points": points}),
    )
    .map(drop)
}

/// The "Fan control" section: each fan the helper offers (GPU fans first) with its curve, or
/// one line saying why there's no fan control. While the helper doesn't answer, its last status
/// stays, without what may have changed since, and with a line saying so.
fn fan_control(socket: &Path, heard: &mut Heard) -> Vec<Control> {
    const GROUP: &str = "Fan control";
    let line = |t: String| Control::new("fand", "Fan control", Kind::Readout(t)).group(GROUP);
    let req = json!({"cmd": "status"});
    let answer = match heard.silent {
        true => exchange(socket, &req, SILENT_WAIT),
        false => fand(socket, &req),
    };
    heard.silent = is_timeout(&answer);
    let silent = heard.silent;
    let status = match answer {
        Ok(s) => heard.status.insert(s),
        Err(e) if silent => match &heard.status {
            Some(s) if s["fans"].as_array().is_some_and(|f| !f.is_empty()) => s,
            _ => return vec![line(why(&io::Error::new(e.kind(), SILENT)))],
        },
        Err(e) => {
            heard.status = None;
            return vec![line(why(&e))];
        }
    };
    let mut out = Vec::new();
    let mut fans: Vec<&Json> = status["fans"].as_array().into_iter().flatten().collect();
    // the failsafe drives only the fans the helper controls
    let failsafe = status["failsafe"] == true && fans.iter().any(|f| f["controlled"] == true);
    let mut cards: Vec<&str> = fans
        .iter()
        .filter_map(|f| f["id"].as_str()?.strip_prefix("nvml@")?.split('/').next())
        .collect();
    cards.sort();
    cards.dedup();
    if fans.is_empty() {
        out.push(line(NO_FANS.into()));
    }
    fans.sort_by_key(|f| f["kind"] != "gpu"); // stable: the helper's order within each kind
    for fan in fans {
        let Some(id) = fan["id"].as_str() else {
            continue;
        };
        let group = fan_label(id, cards.len());
        let choice = choice_of(fan);
        let names = PRESETS.iter().map(|(name, _)| *name).chain(["Custom"]);
        let curve = Control::new(
            &format!("{FAN}{id}{CURVE}"),
            "Curve",
            Kind::Choice {
                options: names.map(String::from).collect(),
                index: Some(choice),
            },
        )
        .group(&group);
        let first = !out.iter().any(|c| c.id.ends_with(CURVE));
        out.push(match first {
            true => curve.help(CURVE_HELP),
            false => curve,
        });
        let own = curve_of(fan).filter(|_| choice == CUSTOM);
        let duties = own.as_ref().map(|c| own_duties(c, own_floor(fan)));
        for (t, duty) in OWN.iter().zip(duties.into_iter().flatten()) {
            let slider = Control::new(
                &format!("{FAN}{id}{CURVE}.{t}"),
                &format!("At {t} °C"),
                Kind::Slider {
                    value: duty.into(),
                    min: own_floor(fan).into(),
                    max: 100.0,
                    step: OWN_STEP.into(),
                    unit: "%".into(),
                },
            )
            .group(&group);
            out.push(match OWN.last() == Some(t) {
                true => slider.help(OWN_HELP),
                false => slider,
            });
        }
        // written into fans.conf by hand: the sliders don't show all of it
        if let Some(c) = own
            && duties.is_none_or(|d| own_points(d) != c.points())
        {
            out.push(
                Control::new(
                    &format!("{FAN}{id}.custom"),
                    "Custom curve",
                    Kind::Readout(curve_text(&fan["curve"])),
                )
                .group(&group),
            );
        }
        // the same rows always, so that a picked curve or a refresh moves no other fan's
        if fan["kind"] != "gpu" {
            // (a GPU's own section above shows its fans' duty)
            let duty = fan["duty"].as_u64().filter(|_| !silent);
            let duty = duty.map_or("—".into(), |duty| format!("{duty} %"));
            let id = format!("{FAN}{id}.duty");
            out.push(Control::new(&id, "Speed", Kind::Readout(duty)).group(&group));
        }
        let mut note = fan["note"].as_str().map(String::from);
        // two of the helper's notes say this without knowing it (`AGAIN` and `BAD_NOTE` there)
        if fan["automatic"] == false {
            note =
                note.map(|n| n.replace("it's on automatic now", "another program has set it now"));
        }
        let state = match (note.as_deref(), fan["phase"].as_str()) {
            _ if silent => "helper not answering".into(),
            // its curve is kept, but the helper doesn't run it (handed back, left to another
            // program, or a restore that failed): the note says which
            (note, _) if fan["controlled"] != true && !fan["curve"].is_null() => match note {
                Some(n) => format!("not following its curve: {n}"),
                None => "not following its curve".into(),
            },
            // the helper doesn't say which card is hot, so only if there's one
            _ if failsafe
                && cards.len() == 1
                && fan["kind"] == "gpu"
                && fan["controlled"] == true =>
            {
                "too hot: full speed".into()
            }
            // no curve here, yet the card doesn't control it. With a note it was only just handed
            // back, and the card may still say so
            (None, None) if fan["automatic"] == false => "set by another program".into(),
            // the helper's notes on a fan that is back on Automatic as it should be
            (None | Some("released" | "handed back on a retry"), None) => "automatic".into(),
            // a new curve first proves its writes: about 5 s loud, then about 5 s down to the curve
            (Some(state), _) | (None, Some(state)) if state.starts_with("proving") => {
                let state = state.replace("proving", "testing");
                // short: a second line, in a narrow window with a large font, would move the next
                // fan's sliders when it comes and goes
                let follows = match fan["duty"] == 100 {
                    true => "full speed", // as with the curve "Full speed"
                    false => "slowing",
                };
                let state = state.replace("following the curve", follows);
                format!("{state}, 5 s")
            }
            (Some(state), _) | (None, Some(state)) => state.into(),
        };
        out.push(
            Control::new(&format!("{FAN}{id}.state"), "State", Kind::Readout(state)).group(&group),
        );
    }
    // last, so that they move no fan's sliders when they come and go
    if status["unsaved"] == true && out.iter().any(|c| c.id.ends_with(CURVE)) {
        let kind = Kind::Readout(UNSAVED.into());
        out.push(Control::new("fand:unsaved", "Saved curves", kind).group(GROUP));
    }
    if silent {
        let e = io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{SILENT}. The curves are from its last answer"),
        );
        out.push(line(why(&e)));
    } else if failsafe {
        out.push(
            Control::new(
                "fand:failsafe",
                "Failsafe",
                Kind::Readout("too hot: the hot card's fans run at full speed".into()),
            )
            .group(GROUP),
        );
    }
    out
}

/// Every readout under the hwmon `root`, plus the no-fans note.
///
/// Each chip is read on a thread of its own (#368): a read can block (an NVMe temperature for up
/// to 60 s, see `fand::hwmon`), and this runs on the thread that serves every device. A chip that
/// doesn't answer in time says so, and isn't read again until its read has come back. Not the
/// helper's `Sampler`: its threads read for as long as they live.
/// shortcut: a chip that always takes longer than `CHIP_WAIT` never shows a value; keep the
/// late one if such a chip turns up.
fn sensors(root: &Path, stuck: &mut Stuck) -> Vec<Control> {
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
    let reads: Vec<_> = named
        .into_iter()
        .map(|(dir, name)| {
            let device = device_name(&dir);
            let group = match seen.get(&chip_label(&name)) {
                Some(&n) if n > 1 => format!("{} ({device})", chip_label(&name)),
                _ => chip_label(&name),
            };
            let key = (dir.clone(), name.clone(), device);
            // what came back since the last time is old by now: read again
            let waiting = stuck
                .remove(&key)
                .filter(|r| matches!(r.try_recv(), Err(TryRecvError::Empty)));
            let late = waiting.is_some();
            let read = waiting.unwrap_or_else(|| {
                let (tx, rx) = channel();
                let group = group.clone();
                // if it can't start, `tx` is dropped, and the chip doesn't answer
                let _ = std::thread::Builder::new()
                    .name("hwmon".into())
                    .spawn(move || tx.send(read_chip(&dir, &name, &group)));
                rx
            });
            (key, group, late, read)
        })
        .collect();
    let end = Instant::now() + CHIP_WAIT;
    let mut out = Vec::new();
    let mut silent = false;
    for (key, group, late, read) in reads {
        let wait = match late {
            true => Duration::ZERO,
            false => end.saturating_duration_since(Instant::now()),
        };
        match read.recv_timeout(wait) {
            Ok(controls) => out.extend(controls),
            Err(e) => {
                silent = true;
                let id = format!("{}@{}/silent", key.1, key.2);
                let state = Kind::Readout("not answering".into());
                out.push(Control::new(&id, "Sensors", state).group(&group));
                if e == RecvTimeoutError::Timeout {
                    stuck.insert(key, read);
                }
            }
        }
    }
    // a silent chip may have fans, and so may a sleeping graphics card
    let fans = |c: &Control| c.id.contains("/fan") || c.id.ends_with("/asleep");
    if !silent && !out.iter().any(fans) {
        out.push(
            Control::new(
                "no_fans",
                "Fan headers",
                Kind::Readout("no fan sensors found".into()),
            )
            .group("Motherboard fans"),
        );
    }
    out
}

/// The NVIDIA GPUs' PCI bus ids (`0000:01:00.0`), sorted.
pub(crate) fn gpus(dir: &Path) -> Vec<String> {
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
        Err(e) => Nvidia::Failed(format!("couldn't read from NVIDIA's driver: {e}")),
    }
}

/// A laptop's runtime-suspended GPU. Reading this sysfs file doesn't wake it; NVML would.
fn asleep(gpu: &str) -> bool {
    suspended(&Path::new("/sys/bus/pci/devices").join(gpu))
}

fn suspended(device: &Path) -> bool {
    read(device, "power/runtime_status").as_deref() == Some("suspended")
}

/// The same for a sensor chip's `device`, if that's a PCI graphics card (class 03): reading an
/// AMD card's sensors wakes it, or fails on newer kernels.
pub(crate) fn gpu_asleep(device: &Path) -> bool {
    read(device, "class").is_some_and(|c| c.starts_with("0x03")) && suspended(device)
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
                    let duty = api.fan_duty(gpu, fan).map(|d| format!("{d} %"));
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
        "coretemp" | "k10temp" => "CPU".into(),
        "gigabyte_wmi" => "Motherboard (Gigabyte WMI)".into(),
        n if ["it8", "nct6", "nct5"].iter().any(|p| n.starts_with(p)) => {
            format!("Motherboard ({name})")
        }
        "nvme" => "NVMe SSD".into(),
        "acpitz" => "System (from the BIOS)".into(),
        "amdgpu" => "AMD graphics card".into(),
        "jc42" | "spd5118" => "RAM".into(),
        n if n.starts_with("r8169") => "Network adapter".into(),
        n => n.into(),
    }
}

/// The meaning of a `pwmN_enable` value, by the kernel's hwmon ABI.
fn pwm_mode(enable: Option<&str>) -> String {
    match enable {
        Some("0") => "no control (full speed)".into(),
        Some("1") => "manual".into(),
        Some(_) => "automatic (chip or BIOS curve)".into(),
        None => "mode unknown".into(),
    }
}

/// One readout per temperature, fan and PWM channel of the chip `name` at `dir`.
fn read_chip(dir: &Path, name: &str, group: &str) -> Vec<Control> {
    let chip = dir
        .file_name()
        .map_or(name.to_string(), |n| n.to_string_lossy().into());
    if gpu_asleep(&dir.join("device")) {
        return vec![
            Control::new(
                &format!("{chip}/asleep"),
                "Graphics card",
                Kind::Readout("GPU asleep".into()),
            )
            .group(group),
        ];
    }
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
                    format!("Fan output {n}"),
                    match read(dir, &format!("pwm{n}")).and_then(|v| v.parse::<u32>().ok()) {
                        Some(d) => format!(
                            "{} %, {}",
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
            .group(group)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fand::{AGAIN, BAD_NOTE};
    use std::io::{BufRead, BufReader, Write};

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

    /// #368: a named pipe blocks its reader as a drive that doesn't answer would.
    #[test]
    fn a_chip_that_doesnt_answer_holds_up_nothing_else() {
        let chips: [(&str, &[(&str, &str)]); 2] = [
            ("hwmon1", &[("name", "nvme"), ("temp2_input", "1000")]),
            ("hwmon2", &[("name", "k10temp"), ("temp1_input", "42000")]),
        ];
        let root = fake("stuck", &chips);
        let pipe = root.join("hwmon1/temp1_input");
        let path = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let page = |stuck: &mut Stuck| {
            let start = Instant::now();
            let rows: Vec<String> = sensors(&root, stuck)
                .iter()
                .map(|c| format!("{}: {}", c.label, readout(c)))
                .collect();
            (rows, start.elapsed(), stuck.len())
        };

        let mut stuck = Stuck::new();
        crate::one_of_20_tries(|| {
            stuck.clear();
            // the second time it's known: no wait, and no second thread
            for limit in [CHIP_WAIT * 5, CHIP_WAIT] {
                let (rows, took, waiting) = page(&mut stuck);
                let silent = rows == ["Sensors: not answering", "Temperature 1: 42.0 °C"];
                if !silent || waiting != 1 || took >= limit {
                    return Err(format!("{rows:?}, {waiting} waiting, {took:?}"));
                }
            }
            Ok(())
        });

        // it answers: what the old read brought isn't shown, a new one is
        let mut answer = fs::OpenOptions::new().write(true).open(&pipe).unwrap();
        fs::remove_file(&pipe).unwrap();
        fs::write(&pipe, "55000\n").unwrap();
        answer.write_all(b"99000\n").unwrap();
        drop(answer);
        let end = Instant::now() + Duration::from_secs(60);
        let mut rows = page(&mut stuck).0;
        // the late value may show once, if it comes back just as the page is read
        while !rows.contains(&"Temperature 1: 55.0 °C".into()) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
            rows = page(&mut stuck).0;
        }
        assert!(rows.contains(&"Temperature 1: 55.0 °C".into()), "{rows:?}");
        let _ = fs::remove_dir_all(&root);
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
        let c = read_chip(&root.join("hwmon7"), "it8689", &chip_label("it8689"));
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
                    "Fan output 1",
                    "50 %, automatic (chip or BIOS curve)"
                ),
                ("hwmon7/pwm2", "Fan output 2", "100 %, manual"),
            ]
        );
        assert!(
            c.iter()
                .all(|c| c.group.as_deref() == Some("Motherboard (it8689)"))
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
        let c = sensors(&root, &mut Stuck::new());
        let get = |id: &str| readout(c.iter().find(|c| c.id == id).unwrap()).to_string();
        assert_eq!(get("no_fans"), "no fan sensors found");
        fs::remove_dir_all(root).unwrap();
    }

    /// A sleeping graphics card's files wake it when read; here the read would block.
    #[test]
    fn a_sleeping_graphics_card_isnt_read() {
        let chips: [(&str, &[(&str, &str)]); 2] = [
            ("hwmon1", &[("name", "amdgpu")]),
            ("hwmon1/device/power", &[("runtime_status", "suspended")]),
        ];
        let root = fake("asleep", &chips);
        let pipe = root.join("hwmon1/temp1_input");
        let path = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let shown = |class: &str| {
            fs::write(root.join("hwmon1/device/class"), class).unwrap();
            let c = sensors(&root, &mut Stuck::new());
            let rows: Vec<String> = c
                .iter()
                .map(|c| format!("{}: {}", c.label, readout(c)))
                .collect();
            rows
        };
        assert_eq!(
            shown("0x030000\n"),
            ["Graphics card: GPU asleep"], // and not "no fan sensors": the card may have one
        );
        // another kind of device is read as before
        assert_eq!(shown("0x010802\n"), ["Sensors: not answering"]);
        fs::remove_dir_all(&root).unwrap();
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
        let groups: Vec<String> = sensors(&root, &mut Stuck::new())
            .iter()
            .filter_map(|c| c.group.clone())
            .collect();
        assert_eq!(
            groups,
            [
                "NVMe SSD (nvme0)",
                "NVMe SSD (nvme1)",
                "System (from the BIOS)",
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
        let groups: Vec<String> = sensors(&root, &mut Stuck::new())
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
        let c = read_chip(&root.join("hwmon9"), "x", "x");
        assert_eq!(readout(&c[0]), "0.0 °C");
        assert!(readout(&c[1]).starts_with("1684300900 %"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn super_io_chips_are_known_by_their_model_prefix() {
        for n in ["it8689", "it87952", "it87", "nct6798", "nct5585"] {
            assert_eq!(chip_label(n), format!("Motherboard ({n})"));
        }
        assert_eq!(chip_label("nouveau"), "nouveau");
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
                (g.into(), "Fan 1".into(), "0 RPM, 0 %".into()),
                (g.into(), "Fan 2".into(), "30 %".into()),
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
                "couldn't read from NVIDIA's driver: NVML too old: nvmlDeviceGetName missing; update the NVIDIA driver"
                    .into()
            )]
        );
        assert_eq!(
            shown(&from_load(Err::<FakeNvml, _>(missing))),
            [("GPU".into(), "NVIDIA GPU".into(), NO_NVML.into())]
        );
        assert!(shown(&Nvidia::Absent).is_empty());
    }

    #[test]
    fn only_fan_curves_can_be_set() {
        let mut f = fans_at("/nonexistent".into());
        for (control, value) in [
            ("x", Value::Index(1)),
            ("fand:nvml@0000:01:00.0/fan0.curve", Value::Trigger),
        ] {
            let e = f.set(control, &value).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::Unsupported, "{control}");
        }
    }

    #[test]
    fn without_an_nvidia_card_no_command_is_offered() {
        let missing = Sock::new("no-nvidia");
        let mut f = fans_at(missing.path());
        let shown = f.controls().unwrap();
        let fand = shown.iter().find(|c| c.id == "fand").unwrap();
        assert_eq!(readout(fand), NVIDIA_ONLY);
        f.nvidia = Nvidia::Failed(NO_NVML.into());
        let shown = f.controls().unwrap();
        let fand = shown.iter().find(|c| c.id == "fand").unwrap();
        assert!(readout(fand).contains("systemctl"), "{fand:?}");
    }

    /// The page, and a change, of an app that has just started.
    fn fan_control(socket: &Path) -> Vec<Control> {
        super::fan_control(socket, &mut Heard::default())
    }
    fn set_curve(socket: &Path, fan: &str, change: Change) -> io::Result<()> {
        super::set_curve(socket, fan, change, &mut Heard::default())
    }

    /// A temp dir for one test's socket, removed when the test ends.
    struct Sock {
        dir: PathBuf,
    }

    impl Sock {
        fn new(test: &str) -> Sock {
            let dir =
                std::env::temp_dir().join(format!("rgbgui-fand-c-{}-{test}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Sock { dir }
        }
        fn path(&self) -> PathBuf {
            self.dir.join("sock")
        }
    }

    impl Drop for Sock {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    /// Serves each connection with `serve` on its own thread, like rgbgui-fand's socket.
    fn listen(test: &str, serve: impl Fn(std::os::unix::net::UnixStream) + Send + 'static) -> Sock {
        let sock = Sock::new(test);
        let listener = std::os::unix::net::UnixListener::bind(sock.path()).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                serve(stream.unwrap());
            }
        });
        sock
    }

    /// Answers `reply(request)`, one line per connection, and records the requests.
    fn canned(
        test: &str,
        reply: impl Fn(&Json) -> Json + Send + 'static,
    ) -> (Sock, std::sync::Arc<std::sync::Mutex<Vec<Json>>>) {
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = asked.clone();
        let sock = listen(test, move |mut stream| {
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let req: Json = serde_json::from_str(&line).unwrap();
            let answer = reply(&req);
            log.lock().unwrap().push(req);
            let _ = writeln!(stream, "{answer}");
        });
        (sock, asked)
    }

    /// A status with the given fans and a CPU and a GPU sensor.
    fn status(fans: Json, failsafe: bool) -> impl Fn(&Json) -> Json + Send + 'static {
        move |req| match req["cmd"].as_str() {
            Some("status") => json!({"ok": true, "result": {
                "failsafe": failsafe,
                "fans": fans.clone(),
                "sensors": [
                    {"id": "nvml@0000:01:00.0/temp", "class": "Gpu", "celsius": 50.0},
                    {"id": "k10temp@pci0000:00/temp1", "class": "Cpu", "celsius": 45.0},
                ],
            }}),
            _ => json!({"ok": true, "result": null}),
        }
    }

    /// The real helper on a fake card, `step` seconds of its clock per request. It starts anew on
    /// the line "restart".
    fn real_helper(test: &str, stuck: bool, step: f64) -> Sock {
        use crate::fand::Helper;
        use crate::fand::gpu::Nvidia as NvidiaFans;
        use crate::fand::gpu::tests::FakeGpu;
        let sock = Sock::new(test);
        let dir = sock.dir.clone();
        let listener = std::os::unix::net::UnixListener::bind(sock.path()).unwrap();
        std::thread::spawn(move || {
            let g = FakeGpu::new(50);
            g.s.borrow_mut().stuck = stuck;
            let start = || {
                Helper::start(
                    vec![Box::new(NvidiaFans::new(g.clone()))],
                    &dir.join("state"),
                    &dir.join("fans.conf"),
                )
            };
            let mut h = start();
            for (t, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { return };
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).unwrap();
                let answer = if line == "\"restart\"\n" {
                    drop(h);
                    h = start();
                    json!({"ok": true}).to_string()
                } else {
                    h.handle(line.trim())
                };
                h.tick(t as f64 * step);
                let _ = writeln!(stream, "{answer}");
            }
        });
        sock
    }

    fn shown_fans(controls: &[Control]) -> Vec<(String, String, String)> {
        controls
            .iter()
            .map(|c| {
                let value = match &c.kind {
                    Kind::Choice { options, index } => {
                        index.map_or("none".into(), |i| options[i].clone())
                    }
                    Kind::Readout(s) => s.clone(),
                    Kind::Slider { value, unit, .. } => format!("{value} {unit}"),
                    k => format!("{k:?}"),
                };
                (c.group.clone().unwrap(), c.label.clone(), value)
            })
            .collect()
    }

    fn row(group: &str, label: &str, value: &str) -> (String, String, String) {
        (group.into(), label.into(), value.into())
    }

    const NOT_RUNNING: &str = "the fan helper isn't running; once it's installed:\nsudo systemctl enable --now rgbgui-fand.socket rgbgui-fand.service";
    const NO_GROUP: &str =
        "join the rgbgui group, then log in again:\nsudo usermod -aG rgbgui $USER";

    #[test]
    fn no_helper_says_why() {
        let missing = Sock::new("missing");
        assert_eq!(
            shown_fans(&fan_control(&missing.path())),
            [row("Fan control", "Fan control", NOT_RUNNING)]
        );
        // a socket we may not open: not in the rgbgui group (root may open any)
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let (sock, _) = canned("denied", status(json!([]), false));
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(sock.path(), fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(
                shown_fans(&fan_control(&sock.path())),
                [row("Fan control", "Fan control", NO_GROUP)]
            );
        }
        let (sock, _) = canned("none", status(json!([]), false));
        assert_eq!(
            shown_fans(&fan_control(&sock.path())),
            [row("Fan control", "Fan control", NO_FANS)]
        );
    }

    /// The helper refuses to start beside another fan program: the page names it (#366).
    #[test]
    fn another_fan_program_is_named_as_the_reason() {
        let why = |kind: io::ErrorKind, others: &[&str]| {
            let others: Vec<String> = others.iter().map(|o| o.to_string()).collect();
            why_beside(&io::Error::new(kind, "its own words"), &others)
        };
        let cooler = "only one program can control the fans. Running now: CoolerControl. To use the fan helper instead, once it's installed:\nsudo systemctl disable --now coolercontrold; sudo systemctl enable --now rgbgui-fand.socket rgbgui-fand.service";
        use io::ErrorKind::*;
        // no socket, a dead one, one that closes on us, and one nobody answers
        for kind in [
            NotFound,
            ConnectionRefused,
            ConnectionReset,
            UnexpectedEof,
            TimedOut,
        ] {
            assert_eq!(why(kind, &["coolercontrold"]), cooler, "{kind:?}");
        }
        let both = why(NotFound, &["coolercontrold", "fancontrol"]);
        assert!(
            both.contains("now: CoolerControl and fancontrol. To"),
            "{both}"
        );
        assert!(
            both.contains("disable --now coolercontrold fancontrol;"),
            "{both}"
        );
        // it runs, or it answered: they aren't the reason
        assert_eq!(
            why(NotFound, &["coolercontrold", "rgbgui-fand"]),
            NOT_RUNNING
        );
        assert_eq!(why(Other, &["coolercontrold"]), "its own words");
        assert_eq!(why(PermissionDenied, &["coolercontrold"]), NO_GROUP);
        assert_eq!(why(NotFound, &[]), NOT_RUNNING);
    }

    #[test]
    fn a_curve_without_a_helper_fails_with_the_sections_words_not_as_a_lost_device() {
        let missing = Sock::new("set-missing");
        let mut f = fans_at(missing.path());
        let e = f
            .set("fand:nvml@0000:01:00.0/fan0.curve", &Value::Index(1))
            .unwrap_err();
        assert_eq!(
            (e.kind(), e.to_string()),
            (io::ErrorKind::Other, NOT_RUNNING.into())
        );
    }

    #[test]
    fn gpu_fans_come_first_and_every_fan_shows_automatic_until_a_curve_is_picked() {
        let (sock, _) = canned(
            "order",
            status(
                json!([
                    {"id": "it8689@it87.2624/pwm2", "kind": "header", "controlled": false},
                    {"id": "nvml@0000:01:00.0/fan0", "kind": "gpu", "controlled": false},
                    {"id": "nvml@0000:01:00.0/fan1", "kind": "gpu", "controlled": true,
                     "phase": "running", "duty": 45, "curve": [[40.0, 35], [60.0, 55], [75.0, 80], [85.0, 100]]},
                ]),
                false,
            ),
        );
        assert_eq!(
            shown_fans(&fan_control(&sock.path())),
            [
                row("GPU fan 1", "Curve", "Automatic"),
                row("GPU fan 1", "State", "automatic"),
                row("GPU fan 2", "Curve", "Balanced"),
                row("GPU fan 2", "State", "running"),
                row("Fan header 2 (it8689)", "Curve", "Automatic"),
                row("Fan header 2 (it8689)", "Speed", "—"),
                row("Fan header 2 (it8689)", "State", "automatic"),
            ]
        );
    }

    #[test]
    fn a_custom_curve_a_handed_back_fan_and_the_failsafe_show_as_they_are() {
        let (sock, _) = canned(
            "custom",
            status(
                json!([
                    {"id": "nvml@0000:01:00.0/fan0", "kind": "gpu", "controlled": true,
                     "phase": "running", "duty": 100, "curve": [[37.29999923706055, 60]]},
                    {"id": "nvml@0000:01:00.0/fan1", "kind": "gpu", "controlled": false,
                     "note": "stalled: 0 RPM at 30 %",
                     "curve": [[40.0, 30], [60.0, 40], [75.0, 70], [85.0, 100]]},
                ]),
                true,
            ),
        );
        assert_eq!(
            shown_fans(&fan_control(&sock.path())),
            [
                row("GPU fan 1", "Curve", "Custom"),
                row("GPU fan 1", "At 40 °C", "60 %"),
                row("GPU fan 1", "At 50 °C", "60 %"),
                row("GPU fan 1", "At 60 °C", "60 %"),
                row("GPU fan 1", "At 70 °C", "60 %"),
                row("GPU fan 1", "At 80 °C", "60 %"),
                row("GPU fan 1", "Custom curve", "37.3 °C → 60 %"),
                row("GPU fan 1", "State", "too hot: full speed"),
                row("GPU fan 2", "Curve", "Quiet"),
                row(
                    "GPU fan 2",
                    "State",
                    "not following its curve: stalled: 0 RPM at 30 %"
                ),
                row(
                    "Fan control",
                    "Failsafe",
                    "too hot: the hot card's fans run at full speed"
                ),
            ]
        );
    }

    /// The helper doesn't say which card is hot.
    #[test]
    fn with_two_cards_no_fan_is_called_too_hot() {
        let fan = |card, phase, duty| {
            json!({"id": format!("nvml@0000:0{card}:00.0/fan0"), "kind": "gpu", "duty": duty,
            "controlled": true, "phase": phase, "curve": [[0.0, 100]]})
        };
        let follows = "proving: following the curve";
        let fans = json!([
            fan(1, "running", 100),
            fan(2, follows, 100),
            fan(3, follows, 95)
        ]);
        let (sock, _) = canned("two-cards", status(fans, true));
        let controls = fan_control(&sock.path());
        let curves = controls.iter().filter(|c| c.label == "Curve");
        let helped: Vec<_> = curves.map(|c| c.help.is_some()).collect();
        assert_eq!(helped, [true, false, false]); // once, not beside every fan (#1060)
        let shown = shown_fans(&controls);
        let states: Vec<_> = shown
            .iter()
            .filter(|r| r.1 != "Curve")
            .map(|r| &*r.2)
            .collect();
        let hot = "too hot: the hot card's fans run at full speed";
        let (loud, slowing) = ("testing: full speed, 5 s", "testing: slowing, 5 s");
        assert_eq!(states, ["running", loud, slowing, hot]);
    }

    #[test]
    fn a_fan_that_another_program_holds_says_so() {
        let shown = |automatic: Json, note: Json, curve: Json| {
            let id = "nvml@0000:01:00.0/fan0";
            let fans = json!([{"id": id, "kind": "gpu", "automatic": automatic, "note": note,
                "curve": curve}]);
            let (sock, _) = canned("held", status(fans, true));
            shown_fans(&fan_control(&sock.path())).pop().unwrap().2
        };
        let state = |automatic, note| shown(automatic, note, Json::Null);
        assert_eq!(state(json!(false), Json::Null), "set by another program");
        assert_eq!(state(json!(false), json!("released")), "automatic");
        for automatic in [json!(true), Json::Null] {
            assert_eq!(state(automatic, Json::Null), "automatic"); // null: an older helper
        }
        // the helper's notes that say "automatic" without asking the card (#892)
        let curve = json!([[0.0, 50]]);
        for (note, curve) in [
            (BAD_NOTE.to_string(), Json::Null),
            (format!("stalled{AGAIN}"), curve.clone()),
        ] {
            let held = shown(json!(false), json!(note), curve.clone());
            assert!(!held.contains("on automatic"), "{held}");
            assert!(held.contains("another program has set it now"), "{held}");
            for automatic in [json!(true), Json::Null] {
                let shown = shown(automatic, json!(note), curve.clone());
                assert!(shown.ends_with(&note), "{shown}");
            }
        }
        let stuck = "restore failed (x); left at 100 %";
        assert_eq!(state(json!(false), json!(stuck)), stuck);
    }

    #[test]
    fn the_failsafe_shows_only_while_a_fan_is_on_a_curve() {
        let (sock, _) = canned(
            "failsafe-auto",
            status(
                json!([{"id": "nvml@0000:01:00.0/fan0", "kind": "gpu", "controlled": false}]),
                true,
            ),
        );
        assert_eq!(
            shown_fans(&fan_control(&sock.path())),
            [
                row("GPU fan 1", "Curve", "Automatic"),
                row("GPU fan 1", "State", "automatic"),
            ]
        );
    }

    #[test]
    fn two_cards_name_their_fans_by_bus_id() {
        let (sock, _) = canned(
            "cards",
            status(
                json!([
                    {"id": "nvml@0000:01:00.0/fan0", "kind": "gpu", "controlled": false},
                    {"id": "nvml@0000:02:00.0/fan0", "kind": "gpu", "controlled": false},
                ]),
                false,
            ),
        );
        let mut groups: Vec<String> = shown_fans(&fan_control(&sock.path()))
            .into_iter()
            .map(|r| r.0)
            .collect();
        groups.dedup();
        assert_eq!(
            groups,
            ["GPU fan 1 (0000:01:00.0)", "GPU fan 1 (0000:02:00.0)"]
        );
    }

    #[test]
    fn a_preset_sends_its_curve_with_the_fans_own_sensor_and_automatic_releases() {
        let (sock, asked) = canned("send", status(json!([]), false));
        let mut f = fans_at(sock.path());
        let gpu = "nvml@0000:01:00.0/fan1";
        let header = "it8689@it87.2624/pwm2";
        f.set(&format!("fand:{gpu}.curve"), &Value::Index(1))
            .unwrap();
        f.set(&format!("fand:{header}.curve"), &Value::Index(4))
            .unwrap();
        f.set(&format!("fand:{gpu}.curve"), &Value::Index(0))
            .unwrap();
        let sent: Vec<Json> = asked
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["cmd"] != "status")
            .cloned()
            .collect();
        assert_eq!(
            sent,
            [
                json!({"cmd": "set-curve", "channel": gpu, "sensor": "nvml@0000:01:00.0/temp",
                       "points": [[40.0, 30], [60.0, 40], [75.0, 70], [85.0, 100]]}),
                json!({"cmd": "set-curve", "channel": header, "sensor": "k10temp@pci0000:00/temp1",
                       "points": [[0.0, 100]]}),
                json!({"cmd": "release", "channel": gpu}),
            ]
        );
        assert!(
            sent.iter().all(|r| r.get("floor").is_none()),
            "the helper's floors are the only ones"
        );
        assert!(
            f.set(&format!("fand:{gpu}.curve"), &Value::Index(6))
                .is_err()
        );
    }

    #[test]
    fn every_preset_stays_within_the_helpers_floor_and_full_speed() {
        use crate::fand::control::{Curve, FLOOR};
        for (name, points) in PRESETS.iter().skip(1) {
            assert!(
                points.iter().all(|&(_, d)| (FLOOR..=100).contains(&d)),
                "{name}: {points:?}"
            );
            assert!(Curve::new(points.to_vec()).is_ok(), "{name}");
        }
    }

    #[test]
    fn the_helpers_refusal_reaches_the_user() {
        let (sock, _) = canned("refused", |req: &Json| match req["cmd"].as_str() {
            Some("status") => status(json!([]), false)(req),
            _ => json!({"ok": false, "error": "not a fan this helper can control"}),
        });
        let e = set_curve(&sock.path(), "nvml@0000:01:00.0/fan0", Change::Pick(2)).unwrap_err();
        assert_eq!(e.to_string(), "not a fan this helper can control");
    }

    /// #390: it ends before the request is read, after it, or halfway through its reply.
    #[test]
    fn a_helper_that_closes_without_an_answer_is_told_in_plain_words() {
        let closed =
            "the fan helper closed the connection before it answered (a change may still apply)";
        let read = |stream: &mut std::os::unix::net::UnixStream| {
            let _ = io::Read::read(stream, &mut [0; 512]);
        };
        let unread = listen("closes-unread", drop);
        let silent = listen("closes", move |mut stream| read(&mut stream));
        let half = listen("closes-half", move |mut stream| {
            read(&mut stream);
            let _ = stream.write_all(br#"{"ok":tr"#);
        });
        for sock in [&unread, &silent, &half] {
            assert_eq!(
                shown_fans(&fan_control(&sock.path())),
                [row("Fan control", "Fan control", closed)]
            );
            let e = set_curve(&sock.path(), "nvml@0000:01:00.0/fan0", Change::Pick(0)).unwrap_err();
            assert_eq!(e.to_string(), closed);
        }
    }

    #[test]
    fn a_silent_slow_or_endless_helper_runs_into_one_deadline() {
        use crate::fand::client::exchange;
        let req = json!({"cmd": "status"});
        let limit = Duration::from_millis(300);
        // Both hang up after a minute: that's another error than the deadline's. No limit on
        // how long `exchange` takes, because a busy machine is late.
        let silent = listen("silent", |stream| {
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(60));
                drop(stream);
            });
        });
        // one byte every 50 ms: each read is quick, the whole reply never comes in time
        let slow = listen("slow", |mut stream| {
            std::thread::spawn(move || {
                for _ in 0..1200 {
                    if stream.write_all(b" ").is_err() {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
        });
        for sock in [&silent, &slow] {
            let e = exchange(&sock.path(), &req, limit).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::TimedOut);
            assert_eq!(
                e.to_string(),
                "the fan helper didn't answer within 0.3 s (a change may still apply)"
            );
        }
        let endless = listen("endless", |mut stream| {
            // hanging up on an unread request would fail the client's write instead
            let _ = BufReader::new(&stream).read_line(&mut String::new());
            let _ = stream.write_all(&vec![b' '; 70 * 1024]);
        });
        let e = exchange(&endless.path(), &req, Duration::from_secs(60)).unwrap_err();
        assert_eq!(e.to_string(), "the fan helper's reply is too long");
    }

    /// #1108: it takes every request, and answers none while `still`.
    #[test]
    fn a_helper_that_stands_still_holds_the_app_up_once_and_keeps_its_page() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        use std::sync::{Arc, Mutex};
        const PICK: &str = "fand:nvml@0000:01:00.0/fan0.curve";
        let still = Arc::new(AtomicBool::new(true));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (quiet, log) = (still.clone(), asked.clone());
        let answer = status(
            json!([
                {"id": "nvml@0000:01:00.0/fan0", "kind": "gpu", "controlled": true, "floor": 30,
                 "duty": 40, "phase": "following the curve", "curve": PRESETS[1].1},
                {"id": "it8689@isa/pwm2", "kind": "header", "controlled": false, "duty": 60},
            ]),
            true,
        );
        let held = Mutex::new(Vec::new());
        let sock = listen("still", move |mut stream| {
            let mut line = String::new();
            let _ = BufReader::new(&stream).read_line(&mut line);
            let req: Json = serde_json::from_str(&line).unwrap();
            log.lock()
                .unwrap()
                .push(req["cmd"].as_str().unwrap().to_string());
            match quiet.load(SeqCst) {
                true => held.lock().unwrap().push(stream), // open, or it would be another error
                false => drop(writeln!(stream, "{}", answer(&req))),
            }
        });
        let mut f = fans_at(sock.path());
        let page = |f: &mut Fans| {
            let start = Instant::now();
            let page = super::fan_control(&f.fand, &mut f.heard);
            (page, start.elapsed())
        };
        let ids = |page: &[Control]| page.iter().map(|c| c.id.clone()).collect::<Vec<_>>();
        let whole = Duration::from_secs(3);
        // a busy PC can be late: one of a few tries has to do
        let brief = |f: &mut Fans| {
            let mut tries = std::iter::repeat_with(|| page(f)).take(5);
            tries
                .find(|(_, took)| *took < whole)
                .expect("a brief wait")
                .0
        };
        let back = |f: &mut Fans| {
            let mut tries = std::iter::repeat_with(|| (page(f).0, f.heard.silent)).take(20);
            tries.find(|(_, silent)| !silent).expect("an answer").0
        };

        // never answered yet: one line, the same at every try, and only the first one waits long
        let (first, took) = page(&mut f);
        assert_eq!(
            shown_fans(&first),
            [row("Fan control", "Fan control", SILENT)]
        );
        assert!(took >= whole, "{took:?}");
        assert_eq!(shown_fans(&brief(&mut f)), shown_fans(&first));

        // back as soon as it answers
        still.store(false, SeqCst);
        let good = back(&mut f);
        assert_eq!(good.last().unwrap().id, "fand:failsafe");

        // silent again: a change isn't reported as done, and gets the whole time every time
        still.store(true, SeqCst);
        for (i, cmd, says) in [
            (
                3,
                "status",
                "the fan helper isn't answering. Nothing was changed",
            ),
            (
                0,
                "release",
                "the fan helper didn't answer within 3 s (a change may still apply)",
            ),
        ] {
            let start = Instant::now();
            let e = f.set(PICK, &Value::Index(i)).unwrap_err();
            assert!(start.elapsed() >= whole, "{:?}", start.elapsed());
            assert!(!is_refusal(&e)); // or the page wouldn't be read again soon
            assert_eq!(e.to_string(), says);
            assert_eq!(asked.lock().unwrap().last().unwrap(), cmd);
        }
        // the page after it waits only briefly, and keeps its rows without the old values
        assert!(f.heard.silent);
        let kept = brief(&mut f);
        let rows = good.len() - 1;
        assert_eq!(ids(&kept)[..rows], ids(&good)[..rows]);
        assert_eq!(
            shown_fans(&kept),
            [
                row("GPU fan 1", "Curve", "Quiet"),
                row("GPU fan 1", "State", "helper not answering"),
                row("Fan header 2 (it8689)", "Curve", "Automatic"),
                row("Fan header 2 (it8689)", "Speed", "—"),
                row("Fan header 2 (it8689)", "State", "helper not answering"),
                row(
                    "Fan control",
                    "Fan control",
                    "the fan helper isn't answering. The curves are from its last answer"
                ),
            ]
        );

        still.store(false, SeqCst);
        assert_eq!(shown_fans(&back(&mut f)), shown_fans(&good));
        // its last answer had no fan: then there's no curve to speak of
        f.heard.status = Some(json!({"fans": []}));
        still.store(true, SeqCst);
        assert_eq!(
            shown_fans(&page(&mut f).0),
            [row("Fan control", "Fan control", SILENT)]
        );
        // one that isn't there any more is no silent one: its old page goes
        drop(sock);
        let gone = page(&mut f).0;
        assert_eq!(
            shown_fans(&gone),
            [row("Fan control", "Fan control", NOT_RUNNING)]
        );
    }

    #[test]
    fn a_preset_round_trips_through_the_real_helper() {
        let sock = real_helper("helper", false, 1.0);
        let path = sock.path();
        let fan0 = "fand:nvml@0000:01:00.0/fan0.curve";
        let curve = |controls: &[Control]| {
            shown_fans(controls)
                .into_iter()
                .find(|r| r.0 == "GPU fan 1" && r.1 == "Curve")
                .unwrap()
                .2
        };
        assert_eq!(curve(&fan_control(&path)), "Automatic");
        let mut f = fans_at(path.clone());
        // Automatic on a fan that was never controlled: the helper says "not controlled"
        f.set("fand:nvml@0000:01:00.0/fan1.curve", &Value::Index(0))
            .unwrap();
        f.set(fan0, &Value::Index(1)).unwrap();
        let shown = shown_fans(&fan_control(&path));
        assert_eq!(
            shown
                .iter()
                .filter(|r| r.0 == "GPU fan 1")
                .cloned()
                .collect::<Vec<_>>(),
            [
                row("GPU fan 1", "Curve", "Quiet"),
                row("GPU fan 1", "State", "testing: full speed, 5 s"),
            ]
        );
        // every preset is a curve the helper takes, and reads back as itself
        for (i, (name, _)) in PRESETS.iter().enumerate().skip(1) {
            f.set(fan0, &Value::Index(i)).unwrap();
            assert_eq!(curve(&fan_control(&path)), *name);
        }
        f.set(fan0, &Value::Index(0)).unwrap();
        // both fans read the same again: one was never touched
        let shown = shown_fans(&fan_control(&path));
        let of = |fan: &str| -> Vec<_> {
            let rows = shown.iter().filter(|r| r.0 == fan);
            rows.map(|r| (r.1.clone(), r.2.clone())).collect()
        };
        assert_eq!(of("GPU fan 1"), of("GPU fan 2"));
        assert_eq!(of("GPU fan 1")[1].1, "automatic");
    }

    fn fans_at(fand: PathBuf) -> Fans {
        Fans {
            stuck: Stuck::new(),
            nvidia: Nvidia::Absent,
            fand,
            heard: Heard::default(),
            picked: None,
        }
    }

    #[test]
    fn a_picked_curve_has_the_page_read_a_few_times() {
        let sock = real_helper("watched", false, 1.0);
        let mut f = fans_at(sock.path());
        let mut watch = f.watcher().unwrap();
        let (tx, reads) = channel();
        std::thread::spawn(move || while watch().is_ok() && tx.send(()).is_ok() {});
        let count = || {
            let first = reads.recv_timeout(Duration::from_secs(10));
            let more = std::iter::from_fn(|| reads.recv_timeout(Duration::from_secs(1)).ok());
            first.map_or(0, |()| 1 + more.count() as u32)
        };
        f.set("fand:nvml@0000:01:00.0/fan0.curve", &Value::Index(1))
            .unwrap();
        assert_eq!(count(), READS);
        f.set("fand:nvml@0000:01:00.0/fan0.curve", &Value::Index(9))
            .unwrap_err();
        assert!(reads.recv_timeout(Duration::from_millis(300)).is_err());
        fs::create_dir(sock.dir.join("fans.tmp")).unwrap(); // it can't be saved, but runs
        f.set("fand:nvml@0000:01:00.0/fan0.curve", &Value::Index(2))
            .unwrap_err();
        assert_eq!(count(), READS);
    }

    /// The first fan's choice, and its sliders' speeds.
    fn own_curve(path: &Path) -> (String, Vec<String>) {
        let rows = shown_fans(&fan_control(path)).into_iter();
        let mut rows = rows.filter(|r| r.0 == "GPU fan 1");
        let choice = rows.next().unwrap().2;
        let sliders = rows.take_while(|r| r.1.starts_with("At "));
        (choice, sliders.map(|r| r.2.replace(" %", "")).collect())
    }

    #[test]
    fn a_custom_curve_starts_from_the_one_before_and_never_falls_with_the_heat() {
        const FAN0: &str = "fand:nvml@0000:01:00.0/fan0.curve";
        let sock = real_helper("own", false, 1.0);
        let path = sock.path();
        let fans = || fans_at(path.clone());
        let mut f = fans();
        let shows = |choice: &str, duties: &[&str], at: &str| {
            let (now, sliders) = own_curve(&path);
            assert_eq!(
                (&*now, sliders),
                (choice, duties.iter().map(|d| d.to_string()).collect()),
                "{at}"
            );
        };
        for (before, duties) in [
            (0, ["35", "45", "55", "70", "90"]), // Automatic: Balanced's
            (1, ["30", "35", "40", "60", "85"]),
            (2, ["35", "45", "55", "70", "90"]),
            (3, ["55", "65", "80", "100", "100"]),
            (4, ["100"; 5]),
        ] {
            f.set(FAN0, &Value::Index(before)).unwrap();
            shows(PRESETS[before].0, &[], "a preset");
            f.set(FAN0, &Value::Index(CUSTOM)).unwrap();
            shows("Custom", &duties, PRESETS[before].0);
        }
        f.set(FAN0, &Value::Index(2)).unwrap();
        f.set(FAN0, &Value::Index(CUSTOM)).unwrap();
        let mut slide = |at: u8, duty: f32| f.set(&format!("{FAN0}.{at}"), &Value::Number(duty));
        slide(50, 80.0).unwrap();
        shows("Custom", &["35", "80", "80", "80", "90"], "one up");
        slide(80, 40.0).unwrap();
        shows(
            "Custom",
            &["35", "40", "40", "40", "40"],
            "the last one down",
        );
        slide(40, 7.0).unwrap();
        shows(
            "Custom",
            &["30", "40", "40", "40", "40"],
            "no lower than the floor",
        );
        slide(70, 1e9).unwrap();
        shows(
            "Custom",
            &["30", "40", "40", "100", "100"],
            "no higher than 100 %",
        );
        assert!(slide(45, 50.0).is_err(), "no such slider");

        // a restart of the helper and of the app
        fand(&path, &json!("restart")).unwrap(); // refused by a helper that didn't
        shows(
            "Custom",
            &["30", "40", "40", "100", "100"],
            "after a restart",
        );

        // a slider let go after the fan went back to Automatic doesn't take it again
        let mut f = fans();
        f.set(FAN0, &Value::Index(0)).unwrap();
        let e = f
            .set(&format!("{FAN0}.40"), &Value::Number(60.0))
            .unwrap_err();
        assert!(is_refusal(&e), "{e}");
        shows("Automatic", &[], "after the late slider");
    }

    /// #836: "Custom" picked again saves a curve that couldn't be saved, or says so again.
    #[test]
    fn custom_picked_again_saves_a_curve_that_couldnt_be_saved() {
        let sock = real_helper("unsaved", false, 1.0);
        let mut f = fans_at(sock.path());
        let mut set = |end, v| f.set(&format!("fand:nvml@0000:01:00.0/fan0.curve{end}"), &v);
        let told = || {
            let page = shown_fans(&fan_control(&sock.path()));
            page.contains(&row("Fan control", "Saved curves", UNSAVED))
        };
        set("", Value::Index(CUSTOM)).unwrap();
        assert!(!told());
        let (conf, tmp) = (sock.dir.join("fans.conf"), sock.dir.join("fans.tmp"));
        fs::create_dir(&tmp).unwrap(); // in the way of every save, also for root
        for (end, v) in [(".80", Value::Number(95.0)), ("", Value::Index(CUSTOM))] {
            let e = set(end, v).unwrap_err().to_string();
            assert!(e.contains("isn't kept"), "{end}: {e}");
            assert!(told(), "{end}");
        }
        fs::remove_dir(&tmp).unwrap();
        assert!(!fs::read_to_string(&conf).unwrap().contains("80:95"));
        set("", Value::Index(CUSTOM)).unwrap();
        assert!(fs::read_to_string(&conf).unwrap().contains("80:95"));
        assert!(!told());
    }

    /// #840: Custom picked for it tries the same curve again, not Balanced's.
    #[test]
    fn a_stored_curve_that_cant_start_is_shown_and_stays() {
        const FAN: &str = "nvml@0000:01:00.0/fan0";
        let sock = real_helper("waiting", false, 1.0);
        let (path, conf) = (sock.path(), sock.dir.join("fans.conf"));
        let line = format!("{FAN}\tk10temp@gone/temp1\t0\t40:35 50:45 60:60 70:70 80:90 85:100\n");
        fs::write(&conf, &line).unwrap();
        fand(&path, &json!("restart")).unwrap();
        let (choice, sliders) = own_curve(&path);
        assert_eq!(choice, "Custom");
        assert_eq!(sliders, ["35", "45", "60", "70", "90"]);
        let state = row(
            "GPU fan 1",
            "State",
            "not following its curve: no sensor \"k10temp@gone/temp1\"",
        );
        assert!(shown_fans(&fan_control(&path)).contains(&state));
        let e = fans_at(path)
            .set(&format!("fand:{FAN}.curve"), &Value::Index(CUSTOM))
            .unwrap_err();
        assert!(e.to_string().contains("no sensor"), "{e}");
        assert_eq!(fs::read_to_string(&conf).unwrap(), line);
    }

    #[test]
    fn a_curve_written_by_hand_stays_until_a_slider_moves() {
        const FAN: &str = "nvml@0000:01:00.0/fan0";
        let by_hand = |controlled: bool| {
            status(
                json!([{"id": FAN, "kind": "gpu", "floor": 43, "controlled": controlled,
                    "sensor": "k10temp@pci0000:00/temp1",
                    "curve": [[30.0, 20], [50.0, 52], [90.0, 100]]}]),
                false,
            )
        };
        let sent = |controlled, slider: &str, value| {
            let (sock, asked) = canned("by-hand", by_hand(controlled));
            let shown = shown_fans(&fan_control(&sock.path()));
            assert_eq!(shown[0], row("GPU fan 1", "Curve", "Custom"));
            assert_eq!(
                shown[1],
                row("GPU fan 1", "At 40 °C", "45 %"),
                "the floor, in the sliders' steps"
            );
            assert_eq!(shown[5], row("GPU fan 1", "At 80 °C", "90 %"));
            assert_eq!(
                shown[6],
                row(
                    "GPU fan 1",
                    "Custom curve",
                    "30 °C → 20 %, 50 °C → 52 %, 90 °C → 100 %"
                )
            );
            let mut f = fans_at(sock.path());
            f.set(&format!("fand:{FAN}.curve{slider}"), &value).unwrap();
            let asked = asked.lock().unwrap();
            let mut sent = asked.iter().filter(|r| r["cmd"] != "status").cloned();
            sent.next()
        };
        let curve = |points: Json| {
            Some(
                json!({"cmd": "set-curve", "channel": FAN, "sensor": "k10temp@pci0000:00/temp1",
                "points": points}),
            )
        };
        assert_eq!(sent(true, "", Value::Index(CUSTOM)), None, "picked again");
        // the helper handed it back: picking it again takes the fan with the same curve
        assert_eq!(
            sent(false, "", Value::Index(CUSTOM)),
            curve(json!([[30.0, 20], [50.0, 52], [90.0, 100]]))
        );
        assert_eq!(
            sent(true, ".60", Value::Number(70.0)),
            curve(json!([
                [40.0, 45],
                [50.0, 50],
                [60.0, 70],
                [70.0, 75],
                [80.0, 90],
                [85.0, 100]
            ]))
        );
    }

    #[test]
    fn a_fan_the_real_helper_stops_running_says_so_and_keeps_its_curve() {
        // writes that change nothing: the helper hands the fan back, with its reason
        let sock = real_helper("handed-back", true, 3.0);
        let path = sock.path();
        let mut f = fans_at(path.clone());
        f.set("fand:nvml@0000:01:00.0/fan0.curve", &Value::Index(1))
            .unwrap();
        let mut shown = Vec::new();
        for _ in 0..10 {
            shown = shown_fans(&fan_control(&path))
                .into_iter()
                .filter(|r| r.0 == "GPU fan 1")
                .collect();
            if shown.iter().any(|r| r.2.starts_with("not following")) {
                break;
            }
        }
        assert_eq!(shown[0], row("GPU fan 1", "Curve", "Quiet"), "{shown:?}");
        assert!(
            shown[1..].iter().any(|r| r.1 == "State"
                && r.2.starts_with("not following its curve: ")
                && r.2.len() > 25),
            "{shown:?}"
        );
    }

    #[test]
    fn fans_get_plain_names() {
        assert_eq!(fan_label("nvml@0000:01:00.0/fan0", 1), "GPU fan 1");
        assert_eq!(
            fan_label("nvml@0000:01:00.0/fan1", 2),
            "GPU fan 2 (0000:01:00.0)"
        );
        assert_eq!(
            fan_label("it8689@it87.2624/pwm3", 1),
            "Fan header 3 (it8689)"
        );
        assert_eq!(fan_label("odd", 1), "odd");
    }

    /// Reads the real machine; prints what the app would show. Read-only.
    #[test]
    #[ignore]
    fn prints_this_machine() {
        // not through the helper's socket: connecting would start it (socket activation)
        let mut f = Fans {
            stuck: Stuck::new(),
            nvidia: if Path::new(NVIDIA_GPUS).exists() {
                Nvidia::Pending
            } else {
                Nvidia::Absent
            },
            fand: PathBuf::new(),
            heard: Heard::default(),
            picked: None,
        };
        for c in f.controls().unwrap() {
            println!("{:?} | {} | {}", c.group, c.label, readout(&c));
        }
    }
}
