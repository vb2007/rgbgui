//! Live smoke test for the real hardware: the user confirms each step by eye (#63).
//!
//! Every device steps through solid red, green, blue, white, then off, one y/n question per
//! step, and is restored at the end (also on Ctrl-C). The RAM's white step asks only whether
//! both sticks are lit: full white looks cream on them. The GPU logo shows only red (the
//! frames of the #26 sitting), then off. Only solid colours and on/off, written
//! through each driver's own `set()`. Nothing persistent: no G502 save, no keymap, macro or
//! picture writes. It refuses to start while OpenRGB, Piper, ratbagd, Solaar, the rgbgui app
//! or another rgbgui test run. Devices whose earlier lighting can't be read back (headset,
//! motherboard, RAM, GPU) end turned off.
//!
//! Known: the first Static step can flash white for a moment on the G733 and the G502 (their
//! drivers start Static from white). The AK820 keeps the last colour written as its stored
//! custom colour, even when the restore puts back a preset colour mode.
//!
//! Dry run, which opens no device and prints every planned write and its frames:
//! `cargo test devices::smoke::tests::smoke_dry_run -- --exact --ignored --nocapture`
//!
//! Ctrl-C at a prompt stops and restores. Under `cargo test`, cargo itself exits at once and
//! the shell prompt comes back; the test restores the devices and prints its report after that.
//!
//! Before: Steam closed, the headset and the Steam Controller switched on, the mouse on its
//! cable. After: the headset, RAM, board and GPU are dark, the Steam Controller's light is on,
//! the mouse is back on its profile lighting and the keyboard is restored.
//!
//! Live, run by the user (one test, stdin for the answers):
//! `RGBGUI_LIVE_WRITE=devices::smoke::tests::smoke_live cargo test devices::smoke::tests::smoke_live -- --exact --ignored --nocapture`

use crate::model::{Control, Device, Kind, Value};
// every driver call goes through it, as in the app's worker: a driver panic becomes an error,
// and the run still restores what it touched
use crate::worker::guarded;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

type Rgb = [u8; 3];

/// What one step shows.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Look {
    Solid(&'static str, Rgb),
    Off,
}

const LOOKS: [Look; 5] = [
    Look::Solid("red", [255, 0, 0]),
    Look::Solid("green", [0, 255, 0]),
    Look::Solid("blue", [0, 0, 255]),
    Look::Solid("white", [255, 255, 255]),
    Look::Off,
];

/// How the smoke test drives one driver's devices.
struct Plan {
    /// Device id prefix, e.g. "g733:".
    prefix: &'static str,
    /// What the user should look at.
    what: &'static str,
    /// The control writes that show `look` (applied in order, with a refresh after each).
    writes: fn(Look) -> Vec<(String, Value)>,
    /// The frames those writes produce, from the driver's own encoders, for the dry run.
    frames: fn(Look) -> Vec<String>,
    /// Writes that put the device back after the test, from what `controls()` reported
    /// before it. Empty when there is nothing safe to restore.
    restore: fn(&[Control]) -> Vec<(String, Value)>,
    /// Writes before the first step (from what `controls()` reported), e.g. the Steam hold.
    prepare: fn(&[Control]) -> Vec<(String, Value)>,
    /// Reported when the restore writes went through ("restored", "turned off (...)").
    restored: &'static str,
    /// Whether the device can show the test now (enabled, writable). Else it's skipped.
    ready: fn(&[Control]) -> Result<(), String>,
}

fn hex(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .rposition(|b| *b != 0)
        .map_or(1, |i| i + 1)
        .min(bytes.len());
    let shown: Vec<_> = bytes[..end].iter().map(|b| format!("{b:02x}")).collect();
    let rest = if end < bytes.len() {
        format!(" (+{} zero bytes)", bytes.len() - end)
    } else {
        String::new()
    };
    format!("{}{rest}", shown.join(" "))
}

fn find<'a>(controls: &'a [Control], id: &str) -> Option<&'a Control> {
    controls.iter().find(|c| c.id == id)
}

fn writable(controls: &[Control], id: &str) -> Result<(), String> {
    match find(controls, id) {
        Some(c) if c.enabled => Ok(()),
        Some(_) => Err(format!("{id} is disabled (read-only or blocked)")),
        None => Err(format!("no {id} control")),
    }
}

// --- G733 headset: two zones, RAM-only writes, colour can't be read back -------------------

const G733_ZONES: [&str; 2] = ["logo", "primary"];

fn g733_writes(look: Look) -> Vec<(String, Value)> {
    let mut w = Vec::new();
    for z in G733_ZONES {
        match look {
            Look::Solid(_, rgb) => {
                w.push((format!("{z}.effect"), Value::Index(1))); // Static
                w.push((format!("{z}.color"), Value::Color(rgb)));
            }
            Look::Off => w.push((format!("{z}.effect"), Value::Index(0))),
        }
    }
    w
}

fn g733_frames(look: Look) -> Vec<String> {
    use super::g733::{Effect, ZONE_LOGO, ZONE_PRIMARY, set_zone_effect};
    let effect = match look {
        Look::Solid(_, rgb) => Effect::Static { rgb },
        Look::Off => Effect::Off,
    };
    [ZONE_LOGO, ZONE_PRIMARY]
        .iter()
        .map(|z| {
            format!(
                "zone {z}: HID++ setZoneEffect params {} (persist off; the core adds the header)",
                hex(&set_zone_effect(*z, &effect, false))
            )
        })
        .collect()
}

/// Colour can't be read back, so the test ends with the lights off. The writes are RAM-only
/// (persist off), so the headset returns to its own saved lighting at its next power cycle.
fn g733_restore(_: &[Control]) -> Vec<(String, Value)> {
    g733_writes(Look::Off)
}

fn g733_ready(c: &[Control]) -> Result<(), String> {
    writable(c, "logo.effect").map_err(|_| "headset is off or not answering".into())
}

// --- HyperX RAM: write-only; off is static black, though "Off" works too (#8) --------------

fn hyperx_writes(look: Look) -> Vec<(String, Value)> {
    let rgb = match look {
        Look::Solid(_, rgb) => rgb,
        Look::Off => [0, 0, 0],
    };
    vec![
        ("brightness".into(), Value::Number(100.0)),
        ("color".into(), Value::Color(rgb)),
        ("mode".into(), Value::Index(0)), // Static
    ]
}

/// Every `set` of the step, as the driver sends it: its own `update` from the state the run
/// has reached (each step replays the ones before it, from a fresh probe), then
/// `hyperx_dram::schedule`, which sends it `PASSES` times with its pauses. The DIMM slots
/// (1 and 3) don't change the Static frames.
fn hyperx_frames(look: Look) -> Vec<String> {
    use super::hyperx_dram::{Planner, schedule};
    let mut planner = Planner::new(&[1, 3]);
    let upto = LOOKS.iter().position(|l| *l == look).expect("a step");
    let mut out = Vec::new();
    for (i, step) in LOOKS[..=upto].iter().enumerate() {
        for (id, value) in hyperx_writes(*step) {
            let writes = planner.set(&id, &value);
            if i < upto {
                continue;
            }
            out.push(match writes {
                Ok(Some(w)) => {
                    let sent: Vec<String> = schedule(&w)
                        .iter()
                        .map(|&((r, v), pause)| match pause.as_millis() {
                            0 => format!("{r:02x}<-{v:02x}"),
                            ms => format!("{r:02x}<-{v:02x} (+{ms} ms)"),
                        })
                        .collect();
                    format!(
                        "set {id}: SMBus 0x27 byte writes, as sent: {}",
                        sent.join(" ")
                    )
                }
                Ok(None) => format!("set {id}: nothing sent"),
                Err(e) => format!("set {id}: refused: {e}"),
            });
        }
    }
    out
}

/// Nothing can be read back, so the test ends at static black (the factory reset would be a
/// moving rainbow).
fn hyperx_restore(_: &[Control]) -> Vec<(String, Value)> {
    hyperx_writes(Look::Off)
}

fn hyperx_ready(c: &[Control]) -> Result<(), String> {
    writable(c, "mode")
}

// --- Z790 RGB Fusion 2: five zones, effects can't be read back ------------------------------

const FUSION2_ZONES: [&str; 5] = ["led_c1", "accent", "led_c2", "d_led1", "d_led2"];

fn fusion2_writes(look: Look) -> Vec<(String, Value)> {
    let mut w = Vec::new();
    for z in FUSION2_ZONES {
        match look {
            Look::Solid(_, rgb) => {
                w.push((format!("{z}.mode"), Value::Index(1))); // Static
                w.push((format!("{z}.color"), Value::Color(rgb)));
            }
            Look::Off => w.push((format!("{z}.mode"), Value::Index(0))),
        }
    }
    w
}

fn fusion2_frames(look: Look) -> Vec<String> {
    use super::gigabyte_fusion2::{
        Effect, EffectKind, Zone, apply, direct_mode, encode_effect, lighting_reset,
    };
    let effect = match look {
        Look::Solid(_, color) => Effect {
            kind: EffectKind::Static,
            color,
            ..Effect::default()
        },
        Look::Off => Effect {
            kind: EffectKind::Off,
            ..Effect::default()
        },
    };
    let reset: Vec<_> = lighting_reset().iter().map(|p| hex(p)).collect();
    let mut frames = vec![
        format!(
            "first D_LED write: direct mode {} (both headers out of per-LED mode); a cc 34 length \
             class only if a calibrated LED count needs another class (read at run time)",
            hex(&direct_mode(false, false))
        ),
        format!(
            "first accent write after a power loss: the whole reset: {}, then the accent's effect, \
             then the other zones the app knows",
            reset.join(", ")
        ),
    ];
    frames.extend(Zone::ALL.iter().flat_map(|z| {
        [
            format!("{z:?}: effect {}", hex(&encode_effect(*z, &effect))),
            format!("{z:?}: apply  {}", hex(&apply(z.mask()))),
        ]
    }));
    frames
}

/// The board can't report what it showed before, so the test ends with the lights off.
fn fusion2_restore(_: &[Control]) -> Vec<(String, Value)> {
    fusion2_writes(Look::Off)
}

fn fusion2_ready(c: &[Control]) -> Result<(), String> {
    writable(c, "accent.mode")
}

// --- Steam Controller: the Steam button LED's brightness only -------------------------------

fn steam_level(look: Look) -> f32 {
    match look {
        Look::Solid(..) => 100.0,
        Look::Off => 0.0,
    }
}

fn steam_writes(look: Look) -> Vec<(String, Value)> {
    // one bright step is enough; the colour steps would all look the same
    match look {
        Look::Solid("red", _) | Look::Off => {
            vec![("led_brightness".into(), Value::Number(steam_level(look)))]
        }
        _ => Vec::new(),
    }
}

fn steam_frames(look: Look) -> Vec<String> {
    steam_writes(look)
        .iter()
        .map(|_| {
            let frame = super::steam_controller::encode_led_brightness(steam_level(look) as u16);
            format!("feature report {}", hex(&frame))
        })
        .collect()
}

/// Whether this run takes the hold: without it each write closes the node, hid-steam
/// re-registers the controller and (with lizard_mode=Y) resets the LED to 50. The control is
/// disabled when lizard_mode=N, where no reset happens and no hold is needed.
fn steam_takes_hold(c: &[Control]) -> bool {
    matches!(
        find(c, "hold"),
        Some(Control {
            enabled: true,
            kind: Kind::Toggle(Some(false)),
            ..
        })
    )
}

fn steam_prepare(c: &[Control]) -> Vec<(String, Value)> {
    match steam_takes_hold(c) {
        true => vec![("hold".into(), Value::Bool(true))],
        false => Vec::new(),
    }
}

/// The old level can't be read back, so the light ends on, at 100; then the hold (if this
/// run took it) is released, which hands the controller back. With lizard_mode=Y hid-steam
/// may then reset the LED to its default 50: still on.
fn steam_restore(c: &[Control]) -> Vec<(String, Value)> {
    let mut w = vec![("led_brightness".into(), Value::Number(100.0))];
    if steam_takes_hold(c) {
        w.push(("hold".into(), Value::Bool(false)));
    }
    w
}

fn steam_ready(c: &[Control]) -> Result<(), String> {
    writable(c, "led_brightness")
        .map_err(|e| format!("{e}: Steam running, controller off, or hold refused"))
}

// --- GPU logo: only red_live's frames (the #26 sitting), then Off; no save ------------------

/// Red only: the frames the user has seen. Off is the driver's "Off" (static black).
fn gpu_writes(look: Look) -> Vec<(String, Value)> {
    match look {
        Look::Solid("red", rgb) => vec![("color".into(), Value::Color(rgb))],
        Look::Solid(..) => Vec::new(),
        Look::Off => vec![("mode".into(), Value::Index(5))], // Off
    }
}

fn gpu_frames(look: Look) -> Vec<String> {
    use super::gigabyte_rtx4060ti::{BRIGHTNESS_MAX, Mode, apply, gcc_scale, off};
    let frames = match look {
        // a fresh probe knows nothing: the colour write fills Static, speed 6, brightness 0x63
        Look::Solid("red", rgb) => apply(Mode::Static, 6, BRIGHTNESS_MAX, gcc_scale(rgb)).unwrap(),
        Look::Solid(..) => return Vec::new(),
        Look::Off => off(),
    };
    let mut out: Vec<String> = frames
        .iter()
        // every byte spelled out, for the byte check
        .map(|f| {
            format!(
                "I2C 0x71 write {:02x} {:02x} {:02x} {:02x}",
                f[0], f[1], f[2], f[3]
            )
        })
        .collect();
    if look != Look::Off {
        out.insert(
            0,
            "I2C 0x71 identify first (write ab 00 00 00 00 00 00 00, read 4), once per open".into(),
        );
    }
    out
}

fn gpu_restore(_: &[Control]) -> Vec<(String, Value)> {
    gpu_writes(Look::Off)
}

fn gpu_ready(c: &[Control]) -> Result<(), String> {
    writable(c, "mode")
}

fn no_prepare(_: &[Control]) -> Vec<(String, Value)> {
    Vec::new()
}

// --- G502: preview only (RAM), never saved; "discard" re-shows the stored profile -----------

fn g502_writes(look: Look) -> Vec<(String, Value)> {
    let mut w = Vec::new();
    for z in 0..super::g502::ZONES {
        match look {
            Look::Solid(_, rgb) => {
                w.push((format!("led{z}_effect"), Value::Index(1))); // Fixed colour
                w.push((format!("led{z}_color"), Value::Color(rgb)));
            }
            Look::Off => w.push((format!("led{z}_effect"), Value::Index(0))),
        }
    }
    w
}

fn g502_frames(look: Look) -> Vec<String> {
    use super::g502::{Led, ZONES, zone_effect_params};
    let led = match look {
        Look::Solid(_, rgb) => Led::Fixed(rgb),
        Look::Off => Led::Off,
    };
    // shortcut: the effect ids are read from the mouse at open; these are the live test's
    (0..ZONES as u8)
        .map(
            |z| match zone_effect_params(&led.encode(), z, &[0, 1, 3, 0x0A]) {
                Some(p) => format!(
                    "zone {z}: 0x8070 fn 3 params {} (persistence 0 = RAM)",
                    hex(&p)
                ),
                None => format!("zone {z}: no frame (effect not offered)"),
            },
        )
        .collect()
}

/// Reload the stored profile from flash (reads only) and show it again.
fn g502_restore(_: &[Control]) -> Vec<(String, Value)> {
    vec![("discard".into(), Value::Trigger)]
}

fn g502_ready(c: &[Control]) -> Result<(), String> {
    // in host mode or read-only, lighting sets return Ok but nothing lights up; the lighting
    // controls stay enabled then, while dpi_active is disabled exactly when the session is
    // read-only
    // (its id ends in the shown profile: "dpi_active@1")
    let level = c.iter().find(|c| c.id.starts_with("dpi_active"));
    writable(c, level.map_or("dpi_active", |c| &c.id))
        .map_err(|e| format!("{e}: host mode or read-only profile"))
}

// --- AJAZZ AK820 MAX: lighting reads back; each write takes ~2.5 s --------------------------

fn ak820_writes(look: Look) -> Vec<(String, Value)> {
    match look {
        Look::Solid(_, rgb) => vec![
            ("backlight".into(), Value::Bool(true)),
            ("effect".into(), Value::Index(0)), // Static
            ("colour".into(), Value::Color(rgb)),
        ],
        Look::Off => vec![("backlight".into(), Value::Bool(false))],
    }
}

fn ak820_frames(look: Look) -> Vec<String> {
    use super::ajazz_ak820_max::{LedParam, encode_ledparam};
    match look {
        Look::Solid(_, rgb) => {
            let rgb = if rgb == [0xFF; 3] {
                [0xFA, 0xFF, 0xFA]
            } else {
                rgb
            };
            let p = LedParam {
                mode: 1,
                speed: 2,
                brightness: 4,
                flags: 7,
                rgb,
            };
            let frame = encode_ledparam(&p).map_or("refused".into(), |r| hex(&r));
            vec![
                "options 0x06: backlight bit cleared, if it was set (built from the live options byte)".into(),
                format!("lighting 0x07 {frame} (speed and brightness as read at run time; baseline 2/4 shown)"),
            ]
        }
        Look::Off => {
            vec!["options 0x06: backlight-off bit set (built from the live options byte)".into()]
        }
    }
}

/// The lighting read before the test, written back.
fn ak820_restore(c: &[Control]) -> Vec<(String, Value)> {
    let mut w = Vec::new();
    if let Some(Kind::Choice { index: Some(i), .. }) = find(c, "effect").map(|c| &c.kind) {
        w.push(("effect".into(), Value::Index(*i)));
    }
    match find(c, "colour_mode").map(|c| &c.kind) {
        Some(Kind::Choice {
            options,
            index: Some(i),
        }) if options.get(*i).is_some_and(|o| o == "Custom") => {
            if let Some(Kind::Color(Some(rgb))) = find(c, "colour").map(|c| &c.kind) {
                w.push(("colour".into(), Value::Color(*rgb)));
            }
        }
        Some(Kind::Choice { index: Some(i), .. }) => {
            w.push(("colour_mode".into(), Value::Index(*i)))
        }
        _ => {}
    }
    if let Some(Kind::Slider { value, .. }) = find(c, "brightness").map(|c| &c.kind)
        && value.is_finite()
    {
        w.push(("brightness".into(), Value::Number(*value)));
    }
    if let Some(Kind::Toggle(Some(on))) = find(c, "backlight").map(|c| &c.kind) {
        w.push(("backlight".into(), Value::Bool(*on)));
    }
    w
}

fn ak820_ready(c: &[Control]) -> Result<(), String> {
    writable(c, "effect")?;
    writable(c, "backlight")
}

const PLANS: [Plan; 7] = [
    Plan {
        prefix: "g733:",
        what: "the headset's lights (top and bottom)",
        writes: g733_writes,
        frames: g733_frames,
        restore: g733_restore,
        ready: g733_ready,
        prepare: no_prepare,
        restored: "turned off (its earlier lighting can't be read back)",
    },
    Plan {
        prefix: "hyperx_dram:",
        what: "the RAM sticks",
        writes: hyperx_writes,
        frames: hyperx_frames,
        restore: hyperx_restore,
        ready: hyperx_ready,
        prepare: no_prepare,
        restored: "turned off (its earlier lighting can't be read back)",
    },
    Plan {
        prefix: "gigabyte_fusion2:",
        what: "the motherboard lights (chipset and every header)",
        writes: fusion2_writes,
        frames: fusion2_frames,
        restore: fusion2_restore,
        ready: fusion2_ready,
        prepare: no_prepare,
        restored: "turned off (its earlier lighting can't be read back): pick an effect in the app",
    },
    Plan {
        prefix: "steam_controller:",
        what: "the Steam button on the controller",
        writes: steam_writes,
        frames: steam_frames,
        restore: steam_restore,
        ready: steam_ready,
        prepare: steam_prepare,
        restored: "light on at 100 (its old level can't be read back); hold released if taken",
    },
    Plan {
        prefix: "g502:",
        what: "the mouse's DPI lights and logo",
        writes: g502_writes,
        frames: g502_frames,
        restore: g502_restore,
        ready: g502_ready,
        prepare: no_prepare,
        restored: "restored (stored profile shown again)",
    },
    Plan {
        prefix: "ajazz_ak820_max:",
        what: "the keyboard keys",
        writes: ak820_writes,
        frames: ak820_frames,
        restore: ak820_restore,
        ready: ak820_ready,
        prepare: no_prepare,
        restored: "restored",
    },
    Plan {
        prefix: "gigabyte_rtx4060ti:",
        what: "the GPU logo",
        writes: gpu_writes,
        frames: gpu_frames,
        restore: gpu_restore,
        ready: gpu_ready,
        prepare: no_prepare,
        restored: "turned off (its earlier lighting can't be read back; nothing saved to the card)",
    },
];

fn question(plan: &Plan, look: Look) -> String {
    match (plan.prefix, look) {
        // on/off only: 100 looks on and 0 looks off; levels in between aren't asked about
        ("steam_controller:", Look::Solid(..)) => "Is the Steam Controller's light on?".into(),
        ("steam_controller:", Look::Off) => "Is the Steam Controller's light off?".into(),
        // full white (FF FF FF) looks cream on these sticks, so white only asks "lit?"
        ("hyperx_dram:", Look::Solid("white", _)) => {
            "Are both RAM sticks lit? (any colour: white looks cream on these sticks)".into()
        }
        ("hyperx_dram:", Look::Solid(name, _)) => {
            format!(
                "Are {} all solid {name}? (one stick lagging a moment is the known #64)",
                plan.what
            )
        }
        ("gigabyte_rtx4060ti:", Look::Solid(name, _)) => format!("Is the GPU logo {name}?"),
        ("gigabyte_rtx4060ti:", Look::Off) => "Is the GPU logo dark?".into(),
        (_, Look::Solid(name, _)) => format!("Are {} all solid {name}?", plan.what),
        (_, Look::Off) => format!("Are {} all dark?", plan.what),
    }
}

fn restore_note(plan: &Plan) -> String {
    match plan.prefix {
        "ajazz_ak820_max:" => {
            "writes back effect, colour_mode or colour, brightness and backlight as read before step 1".into()
        }
        _ => "none".into(),
    }
}

/// The dry run's output: every planned write and its frames. The RAM's frames are every write
/// of every `set`, as sent. Elsewhere they are the final ones each zone gets; a step's earlier
/// writes (the mode before the colour) send their own frames too.
fn dry_run_text() -> String {
    let mut out = String::new();
    for plan in &PLANS {
        out += &format!("== {} ({})\n", plan.prefix, plan.what);
        if plan.prefix == "steam_controller:" {
            out += "  first: set hold = Bool(true) when the hold is offered (lizard_mode=Y)\n";
        }
        if plan.prefix == "gigabyte_fusion2:" {
            out += "  note: colours go out as shown: the test's private config dir stores no white \
                    balance (the app scales each zone by its stored preset)\n";
        }
        for look in LOOKS {
            let writes = (plan.writes)(look);
            if writes.is_empty() {
                continue;
            }
            out += &format!("  step {look:?}: ask \"{}\"\n", question(plan, look));
            for (id, value) in writes {
                out += &format!("    set {id} = {value:?}\n");
            }
            for frame in (plan.frames)(look) {
                out += &format!("      frame: {frame}\n");
            }
        }
        let fixed = (plan.restore)(&[]);
        if fixed.is_empty() {
            out += &format!("  restore: {}\n", restore_note(plan));
        } else {
            for (id, value) in fixed {
                out += &format!("  restore: set {id} = {value:?}\n");
            }
            if plan.prefix == "steam_controller:" {
                out += "  restore: then set hold = Bool(false) if this run took the hold\n";
            }
        }
    }
    out
}

/// Processes that drive these devices themselves. The rgbgui app and other rgbgui test
/// binaries (`rgbgui-<hex hash>`) count too: the AK820's write pacing only holds within one
/// process. The fan helper `rgbgui-fand` doesn't: it touches no lighting device.
// shortcut: matched by process name, so an app binary under another name gets past it; add a
// lock-only probe to instance.rs if that happens
const OTHER_TOOLS: [&str; 4] = ["openrgb", "piper", "ratbagd", "solaar"];

fn conflicts(comm: &str) -> bool {
    let test_binary = comm
        .strip_prefix("rgbgui-")
        .is_some_and(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit()));
    OTHER_TOOLS.iter().any(|t| comm.starts_with(t)) || comm == "rgbgui" || test_binary
}

fn running_tools() -> Vec<String> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let entries = dir.flatten().filter_map(|e| {
        let name = e.file_name().to_str()?.to_string();
        let comm = std::fs::read_to_string(e.path().join("comm")).ok()?;
        Some((name, comm))
    });
    conflicting(entries, std::process::id())
}

/// The conflicting process names among `/proc` entries `(name, comm)`. Only numeric entries
/// are processes: `self` and `thread-self` are this process under another name.
fn conflicting(entries: impl Iterator<Item = (String, String)>, me: u32) -> Vec<String> {
    let mut found: Vec<String> = entries
        .filter(|(name, _)| name.parse::<u32>().is_ok_and(|pid| pid != me))
        .map(|(_, comm)| comm.trim().to_lowercase())
        .filter(|comm| conflicts(comm))
        .collect();
    found.sort();
    found.dedup();
    found
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigint(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Ctrl-C sets a flag instead of killing the test. `ask()` polls for it and the step loop
/// checks it before each step's writes, so the devices are restored first.
fn catch_ctrl_c() {
    // SAFETY: a valid handler that only stores to an atomic; sigaction is zero-initialised.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_sigint as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGINT, &action, std::ptr::null_mut());
    }
}

enum Answer {
    Yes,
    No,
    Stop,
}

/// One y/n question. Stdin is polled every 200 ms and read raw, so a Ctrl-C (which can't
/// interrupt a read on libtest's test thread, and which `read_line` would retry anyway) is
/// seen within 200 ms.
fn ask(text: &str) -> Answer {
    // a write error (stdout gone) mustn't panic: the restores still have to run
    let prompt = || {
        let mut out = io::stdout();
        let _ = write!(out, "{text} [y/n, q to stop] ");
        let _ = out.flush();
    };
    prompt();
    let mut line = Vec::new();
    loop {
        if INTERRUPTED.load(Ordering::SeqCst) {
            return Answer::Stop;
        }
        let mut pfd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd on stdin.
        if unsafe { libc::poll(&mut pfd, 1, 200) } <= 0 {
            continue; // timeout, or EINTR from Ctrl-C: check the flag again
        }
        let mut buf = [0u8; 256];
        // SAFETY: a valid buffer of its own length; poll said stdin is readable.
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if n <= 0 {
            return Answer::Stop; // end of input, or an error
        }
        line.extend_from_slice(&buf[..n as usize]);
        while let Some(end) = line.iter().position(|b| *b == b'\n') {
            let entry: Vec<u8> = line.drain(..=end).collect();
            if INTERRUPTED.load(Ordering::SeqCst) {
                return Answer::Stop;
            }
            match String::from_utf8_lossy(&entry)
                .trim()
                .to_lowercase()
                .as_str()
            {
                "y" | "yes" => return Answer::Yes,
                "n" | "no" => return Answer::No,
                "q" | "quit" => return Answer::Stop,
                _ => prompt(),
            }
        }
    }
}

/// Applies writes in order, re-reading after each (some drivers act on the state they last
/// read, and some controls only exist after the one before).
fn apply(device: &mut dyn Device, writes: &[(String, Value)]) -> io::Result<()> {
    for (id, value) in writes {
        guarded(|| device.set(id, value))
            .map_err(|e| io::Error::new(e.kind(), format!("{id}: {e}")))?;
        guarded(|| device.controls())?;
    }
    Ok(())
}

struct Touched {
    device: Box<dyn Device>,
    restore: Vec<(String, Value)>,
    restored: &'static str,
}

fn run_live() -> Vec<String> {
    let tools = running_tools();
    if !tools.is_empty() {
        return vec![format!("refused: stop {} first", tools.join(", "))];
    }
    catch_ctrl_c();
    run_with(super::detect(), ask, &INTERRUPTED, &mut io::stdout())
}

/// The test proper, with the devices and the question passed in so it can run on fakes.
/// What prepare did, undone: it only takes holds, so each one taken is released.
fn undo(prepare: &[(String, Value)]) -> Vec<(String, Value)> {
    (prepare.iter())
        .filter(|(_, v)| *v == Value::Bool(true))
        .map(|(id, _)| (id.clone(), Value::Bool(false)))
        .collect()
}

/// `interrupted`: Ctrl-C was pressed (the live run's `INTERRUPTED`; tests pass their own).
/// `out` gets the device headers: stdout live, a sink in tests (no output, no panic path).
fn run_with(
    devices: Vec<Box<dyn Device>>,
    mut ask: impl FnMut(&str) -> Answer,
    interrupted: &AtomicBool,
    out: &mut dyn Write,
) -> Vec<String> {
    let mut report = Vec::new();
    let mut touched: Vec<Touched> = Vec::new();
    let mut stopped = false;
    'devices: for mut device in devices {
        // a Ctrl-C after the last device's last answer: the next one isn't even read
        if interrupted.load(Ordering::SeqCst) {
            stopped = true;
            break 'devices;
        }
        let id = device.id();
        let Some(plan) = PLANS.iter().find(|p| id.starts_with(p.prefix)) else {
            report.push(format!("{id}: no smoke-test plan yet, skipped"));
            continue;
        };
        // a device that isn't ready (a controller that switched itself off) can be fixed and
        // tried again, as often as the user likes
        let (restore, prepared) = loop {
            let ready = guarded(|| device.controls())
                .map_err(|e| format!("can't read it: {e}"))
                .and_then(|before| {
                    let restore = (plan.restore)(&before);
                    let prepare = (plan.prepare)(&before);
                    let ready = apply(device.as_mut(), &prepare)
                        .and_then(|()| guarded(|| device.controls()))
                        .map_err(|e| e.to_string())
                        .and_then(|now| (plan.ready)(&now));
                    if ready.is_err() {
                        let _ = apply(device.as_mut(), &undo(&prepare)); // not the whole restore
                    }
                    ready.map(|()| (restore, undo(&prepare)))
                });
            let why = match ready {
                Ok(ready) => break ready,
                Err(why) => why,
            };
            let retry = format!(
                "{} isn't ready ({why}). Switch it on or wake it, then y to try again, n to skip it?",
                device.name()
            );
            match ask(&retry) {
                Answer::Yes => continue,
                Answer::No => report.push(format!("{id}: skipped, {why}")),
                Answer::Stop => {
                    report.push(format!("{id}: skipped, {why}"));
                    stopped = true;
                    break 'devices;
                }
            }
            continue 'devices;
        };
        // `stepped`: a step began. Only then does the device get its restore; interrupted
        // before that, only the prepare is undone (the Steam hold released)
        let mut stepped = false;
        if interrupted.load(Ordering::SeqCst) {
            stopped = true;
            let _ = apply(device.as_mut(), &prepared);
            break 'devices;
        }
        let _ = writeln!(out, "\n== {} — look at {}", device.name(), plan.what);
        for look in LOOKS {
            let writes = (plan.writes)(look);
            if writes.is_empty() {
                continue;
            }
            if interrupted.load(Ordering::SeqCst) {
                stopped = true;
                match stepped {
                    true => touched.push(Touched {
                        device,
                        restore,
                        restored: plan.restored,
                    }),
                    false => _ = apply(device.as_mut(), &prepared),
                }
                break 'devices;
            }
            stepped = true;
            if let Err(e) = apply(device.as_mut(), &writes) {
                report.push(format!("{id}: {look:?} failed: {e}"));
                break;
            }
            match ask(&question(plan, look)) {
                Answer::Yes => report.push(format!("{id}: {look:?} confirmed")),
                Answer::No => report.push(format!("{id}: {look:?} NOT as expected")),
                Answer::Stop => {
                    stopped = true;
                    touched.push(Touched {
                        device,
                        restore,
                        restored: plan.restored,
                    });
                    break 'devices;
                }
            }
        }
        touched.push(Touched {
            device,
            restore,
            restored: plan.restored,
        });
    }
    for t in &mut touched {
        let id = t.device.id();
        if t.restore.is_empty() {
            report.push(format!("{id}: nothing to restore"));
            continue;
        }
        match apply(t.device.as_mut(), &t.restore) {
            Ok(()) => report.push(format!("{id}: {}", t.restored)),
            Err(e) => report.push(format!("{id}: restore failed: {e}")),
        }
    }
    if stopped {
        report.push("stopped early; each touched device's end state is listed above".into());
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the plans may ever write. Anything persistent (save, keymaps, macros, pictures,
    /// calibration, profile switches) and anything animated (the RAM's factory rainbow) is
    /// missing on purpose. The Steam hold is allowed: it's taken for the steps and released.
    fn allowed(prefix: &str, id: &str) -> bool {
        let tail = id.rsplit(['.', '_']).next().unwrap_or(id);
        match prefix {
            "g733:" => matches!(tail, "effect" | "color"),
            "hyperx_dram:" => matches!(id, "brightness" | "color" | "mode"),
            "gigabyte_fusion2:" => matches!(tail, "mode" | "color"),
            "steam_controller:" => matches!(id, "led_brightness" | "hold"),
            "gigabyte_rtx4060ti:" => matches!(id, "mode" | "color"),
            "g502:" => matches!(tail, "effect" | "color") || id == "discard",
            "ajazz_ak820_max:" => matches!(
                id,
                "backlight" | "effect" | "colour" | "colour_mode" | "brightness"
            ),
            _ => false,
        }
    }

    /// A snapshot with everything a prepare or restore step can read: the Steam hold on
    /// offer, the AK820's lighting known (in both colour-mode shapes).
    fn snapshots() -> Vec<Vec<Control>> {
        let choice = |options: &[&str], i| Kind::Choice {
            options: options.iter().map(|o| o.to_string()).collect(),
            index: Some(i),
        };
        let slider = |v| Kind::Slider {
            value: v,
            min: 0.0,
            max: 100.0,
            step: 1.0,
            unit: String::new(),
        };
        let ak820 = |colour_mode| {
            vec![
                Control::new("effect", "Effect", choice(&["Static", "Breathing"], 1)),
                Control::new(
                    "colour_mode",
                    "Colour",
                    choice(&["Red", "Custom"], colour_mode),
                ),
                Control::new("colour", "Colour", Kind::Color(Some([1, 2, 3]))),
                Control::new("brightness", "Brightness", slider(3.0)),
                Control::new("backlight", "Backlight", Kind::Toggle(Some(true))),
            ]
        };
        vec![
            Vec::new(),
            vec![
                Control::new("hold", "Hold", Kind::Toggle(Some(false))),
                Control::new("led_brightness", "LED", slider(40.0)),
            ],
            ak820(0),
            ak820(1),
        ]
    }

    #[test]
    fn the_ram_white_step_asks_only_whether_the_sticks_are_lit() {
        let ram = PLANS.iter().find(|p| p.prefix == "hyperx_dram:").unwrap();
        let q = question(ram, LOOKS[3]);
        assert!(q.contains("lit?") && !q.contains("solid"), "{q}");
        assert!(question(ram, LOOKS[0]).contains("solid red"));
        let steam = PLANS
            .iter()
            .find(|p| p.prefix == "steam_controller:")
            .unwrap();
        assert!(question(steam, LOOKS[0]).ends_with("light on?"));
        assert!(question(steam, Look::Off).ends_with("light off?"));
        // it ends on: 100 first, then the hold (if taken) is released
        let ends = (steam.restore)(&[]);
        assert_eq!(ends, [("led_brightness".to_string(), Value::Number(100.0))]);
        assert!(question(ram, LOOKS[3]).contains("looks cream"));
    }

    /// The GPU step sends exactly red_live's frames (#26 sitting), then the driver's Off.
    #[test]
    fn the_gpu_shows_only_red_lives_frames_then_off() {
        let gpu = PLANS
            .iter()
            .find(|p| p.prefix == "gigabyte_rtx4060ti:")
            .unwrap();
        let shown: Vec<Look> = LOOKS
            .into_iter()
            .filter(|l| !(gpu.writes)(*l).is_empty())
            .collect();
        assert_eq!(shown, [LOOKS[0], Look::Off]);
        let red: Vec<String> = (gpu.frames)(LOOKS[0]).into_iter().skip(1).collect();
        assert_eq!(
            red,
            [
                "I2C 0x71 write ac 01 00 00",
                "I2C 0x71 write 88 01 06 63",
                "I2C 0x71 write 40 99 00 00"
            ]
        );
        assert_eq!((gpu.frames)(Look::Off)[2], "I2C 0x71 write 40 00 00 00");
        assert_eq!(question(gpu, LOOKS[0]), "Is the GPU logo red?");
    }

    /// Each RAM `set` is printed as the driver sends it: twice, with the pauses.
    #[test]
    fn the_ram_frames_are_the_drivers_schedule() {
        use super::super::hyperx_dram::PASSES;
        let ram = PLANS.iter().find(|p| p.prefix == "hyperx_dram:").unwrap();
        for look in LOOKS {
            let frames = (ram.frames)(look);
            assert_eq!(frames.len(), (ram.writes)(look).len(), "{look:?}");
            // the last set of every step sends; before the mode is known the others don't
            assert!(frames.last().unwrap().contains("as sent"), "{look:?}");
            for f in frames.iter().filter(|f| !f.ends_with("nothing sent")) {
                assert_eq!(f.matches("e1<-03").count(), 2 * PASSES, "{f}");
                assert_eq!(f.matches("(+50 ms)").count(), PASSES - 1, "{f}");
            }
        }
    }

    /// Pinned to the byte-checked text: any change to a planned write or frame fails here
    /// until the fixture is updated, and so checked again.
    #[test]
    fn the_dry_run_is_the_byte_checked_one() {
        let checked = include_str!("../../tests/fixtures/smoke-dry-run.txt");
        assert_eq!(dry_run_text(), checked);
    }

    #[test]
    fn plans_write_only_solid_colours_and_off_through_allowed_controls() {
        for plan in &PLANS {
            let mut writes: Vec<_> = LOOKS.iter().flat_map(|l| (plan.writes)(*l)).collect();
            for snapshot in snapshots() {
                writes.extend((plan.prepare)(&snapshot));
                let restore = (plan.restore)(&snapshot);
                // a restored colour is the device's own, so only its control is checked
                writes.extend(restore.into_iter().map(|(id, v)| match v {
                    Value::Color(_) => (id, Value::Color([0, 0, 0])),
                    v => (id, v),
                }));
            }
            for (id, value) in writes {
                assert!(
                    allowed(plan.prefix, &id),
                    "{}: {id} is not allowed",
                    plan.prefix
                );
                if let Value::Color(rgb) = value {
                    let solid = LOOKS
                        .iter()
                        .any(|l| matches!(l, Look::Solid(_, c) if *c == rgb))
                        || rgb == [0, 0, 0];
                    assert!(
                        solid,
                        "{}: {id} = {rgb:?} is not a test colour",
                        plan.prefix
                    );
                }
            }
            assert!(!(plan.frames)(Look::Off).is_empty() || (plan.writes)(Look::Off).is_empty());
        }
    }

    #[test]
    fn dry_run_covers_every_driver_and_names_only_allowed_controls() {
        let text = dry_run_text();
        let mut prefix = "";
        let mut sets = 0;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("== ") {
                prefix = PLANS
                    .iter()
                    .find(|p| rest.starts_with(p.prefix))
                    .expect(rest)
                    .prefix;
            }
            let line = line.trim_start();
            let set = ["set ", "restore: set ", "first: set "]
                .iter()
                .find_map(|p| line.strip_prefix(p));
            if let Some(set) = set {
                let id = set.split(' ').next().unwrap();
                assert!(allowed(prefix, id), "{prefix}: dry run names {id}");
                sets += 1;
            }
        }
        assert!(sets > 0);
        for plan in &PLANS {
            assert!(text.contains(plan.prefix));
        }
    }

    /// Prints every planned write and its frames. Opens no device.
    #[test]
    #[ignore]
    fn smoke_dry_run() {
        print!("{}", dry_run_text());
    }

    /// The user's visual check on the real hardware.
    #[test]
    #[ignore]
    fn smoke_live() {
        if !crate::devices::live_write_opt_in("devices::smoke::tests::smoke_live") {
            return;
        }
        let report = run_live();
        println!("\n== Report");
        for line in &report {
            println!("{line}");
        }
    }

    /// A fake G502: records every write, reports writable lighting.
    struct Fake {
        writes: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        enabled: bool,
    }

    impl Device for Fake {
        fn id(&self) -> String {
            "g502:046d:c08d".into()
        }
        fn name(&self) -> String {
            "Fake G502".into()
        }
        fn kind(&self) -> crate::model::DeviceKind {
            crate::model::DeviceKind::Mouse
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            let effect = Kind::Choice {
                options: vec!["Off".into(), "Fixed colour".into()],
                index: Some(0),
            };
            Ok(vec![
                Control::new("led0_effect", "Effect", effect.clone()),
                Control {
                    enabled: self.enabled,
                    ..Control::new("dpi_active@1", "Current level", effect)
                },
            ])
        }
        fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
            self.writes
                .lock()
                .unwrap()
                .push(format!("{control}={value:?}"));
            Ok(())
        }
    }

    fn fake(
        enabled: bool,
    ) -> (
        Box<dyn Device>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let writes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Box::new(Fake {
                writes: writes.clone(),
                enabled,
            }),
            writes,
        )
    }

    #[test]
    fn a_stop_restores_what_was_touched() {
        let (device, writes) = fake(true);
        let mut answers = [Answer::Yes, Answer::No, Answer::Stop].into_iter();
        let report = run_with(
            vec![device],
            |_| answers.next().unwrap_or(Answer::Stop),
            &AtomicBool::new(false),
            &mut io::sink(),
        );
        let writes = writes.lock().unwrap();
        // red, green, blue: two writes per zone each, then the restore
        assert_eq!(writes.len(), 3 * 4 + 1, "{writes:?}");
        assert_eq!(writes.last().unwrap(), "discard=Trigger");
        assert!(writes.iter().all(|w| !w.starts_with("save")));
        assert!(
            report
                .iter()
                .any(|l| l.contains("Solid(\"green\"") && l.contains("NOT")),
            "{report:?}"
        );
        assert!(report.iter().any(|l| l.contains("restored")), "{report:?}");
        assert!(
            report.iter().any(|l| l.contains("stopped early")),
            "{report:?}"
        );
    }

    #[test]
    fn a_device_that_isnt_ready_is_never_written() {
        let (device, writes) = fake(false);
        // two retries, then skip: none of them writes
        let mut answers = [Answer::Yes, Answer::Yes, Answer::No].into_iter();
        let report = run_with(
            vec![device],
            |_| answers.next().unwrap_or(Answer::Stop),
            &AtomicBool::new(false),
            &mut io::sink(),
        );
        assert!(writes.lock().unwrap().is_empty());
        assert!(report.iter().any(|l| l.contains("skipped")), "{report:?}");
    }

    /// A fake Steam controller: the LED is only writable while held.
    struct FakeSteam {
        writes: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        held: bool,
        /// Switched off: nothing can be read.
        off: std::sync::Arc<AtomicBool>,
        /// The LED stays unwritable even while held.
        refuses: bool,
    }

    impl Device for FakeSteam {
        fn id(&self) -> String {
            "steam_controller:28de:1304".into()
        }
        fn name(&self) -> String {
            "Fake Steam Controller".into()
        }
        fn kind(&self) -> crate::model::DeviceKind {
            crate::model::DeviceKind::Other
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            if self.off.load(Ordering::SeqCst) {
                return Err(io::Error::other("controller off"));
            }
            let led = Kind::Slider {
                value: f32::NAN,
                min: 0.0,
                max: 100.0,
                step: 1.0,
                unit: "%".into(),
            };
            Ok(vec![
                Control::new("hold", "Hold", Kind::Toggle(Some(self.held))),
                Control {
                    enabled: self.held && !self.refuses,
                    ..Control::new("led_brightness", "LED", led)
                },
            ])
        }
        fn set(&mut self, control: &str, value: &Value) -> io::Result<()> {
            if let ("hold", Value::Bool(on)) = (control, value) {
                self.held = *on;
            }
            self.writes
                .lock()
                .unwrap()
                .push(format!("{control}={value:?}"));
            Ok(())
        }
    }

    /// Ctrl-C while a device was made ready, before its first step: only its prepare is undone
    /// (the hold released), never its restore (no LED write).
    #[test]
    fn ctrl_c_before_the_first_step_undoes_only_the_prepare() {
        let writes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let off = std::sync::Arc::new(AtomicBool::new(true));
        let device = Box::new(FakeSteam {
            writes: writes.clone(),
            held: false,
            off: off.clone(),
            refuses: false,
        });
        let interrupted = AtomicBool::new(false);
        let report = run_with(
            vec![device],
            |_| {
                off.store(false, Ordering::SeqCst); // the user wakes it...
                interrupted.store(true, Ordering::SeqCst); // ...and presses Ctrl-C
                Answer::Yes
            },
            &interrupted,
            &mut io::sink(),
        );
        assert_eq!(
            *writes.lock().unwrap(),
            ["hold=Bool(true)", "hold=Bool(false)"],
            "{report:?}"
        );
    }

    /// Not ready after taking the hold: only the hold is undone, the LED isn't written.
    #[test]
    fn a_device_not_ready_after_its_prepare_undoes_only_the_prepare() {
        let writes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let device = Box::new(FakeSteam {
            writes: writes.clone(),
            held: false,
            off: Default::default(),
            refuses: true,
        });
        run_with(
            vec![device],
            |_| Answer::No,
            &AtomicBool::new(false),
            &mut io::sink(),
        );
        assert_eq!(
            *writes.lock().unwrap(),
            ["hold=Bool(true)", "hold=Bool(false)"]
        );
    }

    /// A G502 whose driver panics on its first write.
    struct Panics(Box<dyn Device>);

    impl Device for Panics {
        fn id(&self) -> String {
            self.0.id()
        }
        fn name(&self) -> String {
            self.0.name()
        }
        fn kind(&self) -> crate::model::DeviceKind {
            self.0.kind()
        }
        fn controls(&mut self) -> io::Result<Vec<Control>> {
            self.0.controls()
        }
        fn set(&mut self, _: &str, _: &Value) -> io::Result<()> {
            panic!("driver bug");
        }
    }

    /// A driver panic is a failed step, not the end of the run: what was touched is restored.
    #[test]
    fn a_driver_panic_still_restores_what_was_touched() {
        let (first, writes) = fake(true);
        let (second, _) = fake(true);
        let report = run_with(
            vec![first, Box::new(Panics(second))],
            |_| Answer::Yes,
            &AtomicBool::new(false),
            &mut io::sink(),
        );
        assert!(
            report.iter().any(|l| l.contains("driver panicked")),
            "{report:?}"
        );
        assert_eq!(
            writes.lock().unwrap().last().unwrap(),
            "discard=Trigger",
            "{report:?}"
        );
    }

    /// Ctrl-C right after the first device's last answer: the second device was only read,
    /// so it gets no restore either.
    #[test]
    fn ctrl_c_between_devices_restores_only_what_was_written() {
        let (first, first_writes) = fake(true);
        let (second, second_writes) = fake(true);
        let interrupted = AtomicBool::new(false);
        let mut asked = 0;
        let report = run_with(
            vec![first, second],
            |_| {
                asked += 1;
                if asked == LOOKS.len() {
                    interrupted.store(true, Ordering::SeqCst); // Ctrl-C after the last answer
                }
                Answer::Yes
            },
            &interrupted,
            &mut io::sink(),
        );
        assert!(!first_writes.lock().unwrap().is_empty());
        assert!(second_writes.lock().unwrap().is_empty(), "{report:?}");
        assert_eq!(
            report
                .iter()
                .filter(|l| l.contains("turned off") || l.contains("restored"))
                .count(),
            1,
            "{report:?}"
        );
    }

    /// Off at its step (a controller asleep): the user wakes it and answers y, and the step
    /// runs; a n skips the device.
    #[test]
    fn a_device_not_ready_is_tried_again_after_a_yes() {
        let off = std::sync::Arc::new(AtomicBool::new(true));
        let device = Box::new(FakeSteam {
            writes: Default::default(),
            held: false,
            off: off.clone(),
            refuses: false,
        });
        let mut asked = Vec::new();
        let report = run_with(
            vec![device],
            |q| {
                asked.push(q.to_string());
                off.store(false, Ordering::SeqCst); // the user switches it on
                Answer::Yes
            },
            &AtomicBool::new(false),
            &mut io::sink(),
        );
        assert!(
            asked[0].contains("isn't ready (can't read it: controller off)"),
            "{asked:?}"
        );
        assert!(
            report.iter().any(|l| l.contains("Off confirmed")),
            "{report:?}"
        );

        let device = Box::new(FakeSteam {
            writes: Default::default(),
            held: false,
            off: std::sync::Arc::new(AtomicBool::new(true)),
            refuses: false,
        });
        let report = run_with(
            vec![device],
            |_| Answer::No,
            &AtomicBool::new(false),
            &mut io::sink(),
        );
        assert_eq!(
            report,
            ["steam_controller:28de:1304: skipped, can't read it: controller off"]
        );
    }

    #[test]
    fn the_steam_led_is_written_only_while_held_ends_on_and_the_hold_is_released() {
        let writes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let device = Box::new(FakeSteam {
            writes: writes.clone(),
            held: false,
            off: Default::default(),
            refuses: false,
        });
        let report = run_with(
            vec![device],
            |_| Answer::Yes,
            &AtomicBool::new(false),
            &mut io::sink(),
        );
        assert_eq!(
            *writes.lock().unwrap(),
            [
                "hold=Bool(true)",
                "led_brightness=Number(100.0)",
                "led_brightness=Number(0.0)",
                // ends on, still held, then lets go
                "led_brightness=Number(100.0)",
                "hold=Bool(false)"
            ],
            "{report:?}"
        );
        assert!(
            report.iter().any(|l| l.contains("hold released")),
            "{report:?}"
        );
    }

    #[test]
    fn conflicting_processes_are_recognised() {
        for comm in [
            "openrgb",
            "piper",
            "ratbagd",
            "solaar",
            "rgbgui",
            "rgbgui-6c4735fd0",
        ] {
            assert!(conflicts(comm), "{comm}");
        }
        for comm in [
            "bash",
            "rgbguix",
            "steam",
            "cargo",
            "rgbgui-fand",
            "rgbgui-",
        ] {
            assert!(!conflicts(comm), "{comm}");
        }
    }

    #[test]
    fn a_device_without_a_plan_is_reported() {
        let mut mock = crate::devices::mock::probe().unwrap();
        let report = run_with(
            vec![mock.remove(0)],
            |_| Answer::Yes,
            &AtomicBool::new(false),
            &mut io::sink(),
        );
        assert!(
            report.iter().any(|l| l.contains("no smoke-test plan")),
            "{report:?}"
        );
    }

    #[test]
    fn the_pre_flight_never_counts_this_process() {
        let me = 4242;
        let entries = [
            ("self", "rgbgui-6c4735fd"),
            ("thread-self", "rgbgui-6c4735fd"),
            ("4242", "rgbgui-6c4735fd"),
            ("17", "bash"),
            ("99", "openrgb"),
            ("acpi", "openrgb"),
        ];
        let found = conflicting(
            entries
                .iter()
                .map(|(n, c)| (n.to_string(), format!("{c}\n"))),
            me,
        );
        assert_eq!(found, ["openrgb"]);
    }
}
