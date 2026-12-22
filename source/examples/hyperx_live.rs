//! Live verification of PR #69 (#44): the driver's own encoders, sent by its two-pass
//! `send_repeated`. Run only with the orchestrator's byte check and the user's go.
//!
//!   cargo run --example hyperx_live -- <step>          dry run: gate + the two-pass schedule
//!   cargo run --example hyperx_live -- <step> --live   gate, echo check, send, time it
//!   cargo test --example hyperx_live

use rgbgui::devices::hyperx_dram::{self as ram, ADDR, Effect, Led, Write};
use rgbgui::transport::i2c::I2c;
use std::{fs, process::Command, time::Instant};

const PART: &str = "KF3600C18D4/16GX";

const RED: [u8; 3] = [0xFF, 0x00, 0x00];
const GREEN: [u8; 3] = [0x00, 0xFF, 0x00];
const BLUE: [u8; 3] = [0x00, 0x00, 0xFF];
/// The blocks of the two DIMMs on this PC: SPD 0x51 (slot 2) and 0x53 (slot 4).
const DIMM_BLOCKS: [u8; 2] = [1, 3];

const STEPS: &[&str] = &[
    "comet",
    "static-blue",
    "static-red",
    "per-led-green",
    "per-led-blink",
    "per-led-blink-fast",
    "heartbeat",
    "bounce",
    "static-dark",
    "blink-red",
    "blink-blue",
    "heartbeat-blue",
    "bounce-blue",
    "comet-blue",
];
// The far stick (#64): in #8 it ignored DD←64 sent after an animated mode frame. Each pair asks
// for a new value inside an animated mode. Before each pair: static-dark, then "are both sticks
// dark?" (a far stick that missed it would answer yes to everything after). Then blink-red ("is
// the far stick blinking?") and blink-blue ("blinking blue?"); the same for heartbeat and bounce.
// Not asked again: rainbow and random-comet speed were answered in #44 for these same
// bytes.

fn all(c: [u8; 3]) -> Vec<(u8, [Led; 5])> {
    let led = Led {
        color: c,
        brightness: 100,
    };
    DIMM_BLOCKS.iter().map(|&b| (b, [led; 5])).collect()
}

/// One step: what the GUI would send for it (its single pass; `send_repeated` doubles it).
fn plan(which: &str) -> Vec<Write> {
    use Effect::*;
    match which {
        // The animation before each colour check: a fast red comet.
        "comet" => ram::encode(Comet {
            color: RED,
            brightness: 100,
            timer: 0x0064,
        }),
        // The far stick's pair for Comet (#64): static-dark, comet, then this.
        "comet-blue" => ram::encode(Comet {
            color: BLUE,
            brightness: 100,
            timer: 0x0064,
        }),
        "static-blue" => ram::encode(Static {
            color: BLUE,
            brightness: 100,
        }),
        "static-red" => ram::encode(Static {
            color: RED,
            brightness: 100,
        }),
        "per-led-green" => ram::encode_independent(ram::Independent::Static, &all(GREEN)),
        // Per-LED blink at the GUI's defaults (Blink's on/off, 2 s each).
        "per-led-blink" => {
            ram::encode_per_led_blink(Effect::BLINK_ON, Effect::BLINK_OFF.0, 100, &all(RED))
        }
        // Per-LED blink with on/off at 0.5 s: count the blinks on one stick for 10 s against
        // per-led-blink's (about 10 against 2-3 means the On/Off timers drive E5=25).
        "per-led-blink-fast" => ram::encode_per_led_blink(0x01F4, 0x01F4, 100, &all(RED)),
        // Heartbeat and Bounce at the values #28's evening check used on the near stick.
        "heartbeat" => ram::encode(heartbeat(RED)),
        "heartbeat-blue" => ram::encode(heartbeat(BLUE)),
        "bounce" => ram::encode(bounce(RED)),
        "bounce-blue" => ram::encode(bounce(BLUE)),
        // Both sticks dark (DD=00), before an animated mode at 100.
        "static-dark" => ram::encode(Static {
            color: RED,
            brightness: 0,
        }),
        // Blink at the GUI's defaults (2 s on, 2 s off).
        "blink-red" => ram::encode(blink(RED)),
        "blink-blue" => ram::encode(blink(BLUE)),
        _ => fail(&format!(
            "usage: hyperx_live <{}> [--live]",
            STEPS.join("|")
        )),
    }
}

fn heartbeat(color: [u8; 3]) -> Effect {
    Effect::Heartbeat {
        color,
        brightness: 100,
        on: 0x01F4,
        off: 0x07D0,
        delay: 0x03E8,
    }
}

fn bounce(color: [u8; 3]) -> Effect {
    Effect::Bounce {
        color,
        brightness: 100,
        timer: 0x01F4,
    }
}

fn blink(color: [u8; 3]) -> Effect {
    Effect::Blink {
        color,
        brightness: 100,
        on: Effect::BLINK_ON,
        off: Effect::BLINK_OFF.0,
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("ABORT: {msg}");
    std::process::exit(1)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let live = args.iter().any(|a| a == "--live");
    let writes = plan(args.first().map_or("", String::as_str));
    ram::check(&writes).unwrap_or_else(|e| fail(&e.to_string()));
    let paced = ram::schedule(&writes);

    // Gate, sysfs only.
    let adapters = ram::adapters();
    let [adapter] = adapters.as_slice() else {
        fail(&format!(
            "expected exactly one i801 8086:7a23 adapter, found {}",
            adapters.len()
        ))
    };
    let bus = ram::bus_number(adapter).unwrap_or_else(|| fail("no bus number"));
    let mut clients: Vec<String> = fs::read_dir("/sys/bus/i2c/devices")
        .unwrap_or_else(|e| fail(&e.to_string()))
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with(&format!("{bus}-")))
        .collect();
    clients.sort();
    let expected: Vec<String> = ["0036", "0037", "0051", "0053"]
        .map(|a| format!("{bus}-{a}"))
        .into();
    if clients != expected {
        fail(&format!(
            "clients on bus {bus}: {clients:?}, expected {expected:?}"
        ));
    }
    for spd_addr in [0x51, 0x53] {
        let spd = ram::read_spd(bus, spd_addr).unwrap_or_else(|e| fail(&e.to_string()));
        match ram::identify(&spd) {
            Some(d) if d.part == PART && d.fury => {}
            other => fail(&format!("SPD {spd_addr:#04x}: {other:?}")),
        }
    }
    // pgrep and fuser exit 1 for "none"; 0 means a hit, anything else an error. Both abort.
    let pgrep = Command::new("pgrep").args(["-afi", "openrgb"]).output();
    match pgrep {
        Ok(o) if o.status.code() == Some(1) => {}
        Ok(o) => fail(&format!(
            "pgrep openrgb: {:?} {}",
            o.status.code(),
            String::from_utf8_lossy(&o.stdout)
        )),
        Err(e) => fail(&format!("pgrep: {e}")),
    }
    let fuser = Command::new("fuser").arg(&adapter.dev).output();
    match fuser {
        Ok(o) if o.status.code() == Some(1) => {}
        Ok(o) => fail(&format!(
            "fuser {}: {:?} {}{}",
            adapter.dev.display(),
            o.status.code(),
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        )),
        Err(e) => fail(&format!("fuser: {e}")),
    }
    eprintln!(
        "gate ok: {} ({}), SPD 0x51/0x53 {PART} fury, no openrgb, no holder",
        adapter.dev.display(),
        adapter.name
    );

    for &((r, v), sleep) in &paced {
        println!(
            "{} {ADDR:#04x} write-byte-data {r:#04x} {v:#04x}",
            adapter.dev.display()
        );
        if !sleep.is_zero() {
            println!("sleep {} ms", sleep.as_millis());
        }
    }
    eprintln!(
        "{} writes ({} passes of {})",
        paced.len(),
        ram::PASSES,
        writes.len()
    );
    if !live {
        eprintln!("dry run: nothing sent");
        return;
    }

    let i2c = I2c::open(adapter, ADDR).unwrap_or_else(|e| fail(&format!("open: {e}")));
    match ram::echoes(&i2c) {
        Ok(true) => {}
        other => fail(&format!("echo check at 0xEC failed: {other:?}")),
    }
    let t = Instant::now();
    match ram::send_repeated(&i2c, &writes) {
        Ok(()) => eprintln!("sent {} writes in {:?}", paced.len(), t.elapsed()),
        Err(e) => fail(&format!(
            "write failed after {:?}, stopped: {e}",
            t.elapsed()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_step_passes_the_check_and_reaches_only_the_two_dimms() {
        for step in STEPS {
            let w = plan(step);
            ram::check(&w).unwrap_or_else(|e| panic!("{step}: {e}"));
            assert!(!w.iter().any(|&(r, _)| r == 0xE2), "{step}");
            for &(r, _) in &w {
                if r < 0xD1 {
                    assert!(
                        DIMM_BLOCKS.contains(&((r - 0x11) / 0x30)),
                        "{step}: {r:#04x}"
                    );
                }
            }
            assert_eq!(ram::schedule(&w).len(), 2 * w.len(), "{step}");
        }
    }

    #[test]
    fn new_mode_steps_golden() {
        let f = |p: &[Write]| [&[(0xE1, 0x01)], p, &[(0xE1, 0x02), (0xE1, 0x03)]].concat();
        let mut leds = Vec::new();
        for base in [0x41u8, 0xA1] {
            for n in 0..5u8 {
                let r = base + 3 * n;
                leds.extend([(r, 0xFF), (r + 1, 0x00), (r + 2, 0x00), (r + 0x10, 0x64)]);
            }
        }
        let mode = |t: [u8; 2]| {
            vec![
                (0xE5, 0x25),
                (0xD1, 0x01),
                (0xD2, 0xF4),
                (0xD3, t[0]),
                (0xD4, t[1]),
                (0xD5, 0x03),
                (0xD6, 0xE8),
                (0xD7, 0x00),
                (0xD8, 0x00),
                (0xD9, 0x00),
                (0xDA, 0x00),
                (0xDB, t[0]),
                (0xDC, t[1]),
                (0xEA, 0x00),
                (0xEB, 0x00),
            ]
        };
        let dd = f(&[(0xDD, 0x64)]);
        assert_eq!(
            plan("per-led-blink"),
            [f(&mode([0x07, 0xD0])), f(&leds), dd.clone()].concat()
        );
        assert_eq!(
            plan("per-led-blink-fast"),
            [f(&mode([0x01, 0xF4])), f(&leds), dd].concat()
        );
    }
}
