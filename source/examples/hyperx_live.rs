//! Live experiments for the HyperX DDR4 RGB DIMMs (#44; #43's pre-boot step). Run only with the
//! orchestrator's byte check and the user's explicit go, the user watching both DIMMs.
//!
//!   cargo run --example hyperx_live -- <step>          dry run: gate + plan, no bus access
//!   cargo run --example hyperx_live -- <step> --live   gate, echo check, then write
//!   cargo test --example hyperx_live                   golden bytes and allowlist per step
//!
//! Every step writes all the state it depends on (timers, DD, colour), so leftovers from an
//! earlier step can't decide the result. Steps: see `STEPS`.

use rgbgui::devices::hyperx_dram::{self as ram, ADDR, Write};
use rgbgui::transport::i2c::I2c;
use std::{fs, process::Command, thread, time::Duration};

const PART: &str = "KF3600C18D4/16GX";

const RED: [u8; 3] = [0xFF, 0x00, 0x00];
const BLUE: [u8; 3] = [0x00, 0x00, 0xFF];
/// A white candidate with red and green cut, for the weak blue (#44).
const WHITE_A: [u8; 3] = [0x80, 0x60, 0xFF];
const GREEN: [u8; 3] = [0x00, 0xFF, 0x00];
/// The blocks of the two DIMMs on this PC: SPD 0x51 (slot 2) and 0x53 (slot 4).
const DIMM_BLOCKS: [u8; 2] = [1, 3];

const STEPS: &[&str] = &[
    "static-red",
    "blink",
    "blink-pinned",
    "comet-fast",
    "comet-random",
    "e5-blink",
    "breathing-timed",
    "blue",
    "white-a",
    "rainbow-500",
    "rainbow-100",
    "led-red",
    "led-blue",
    "led-green",
];

/// `E1←01`, `payload`, `E1←02`, `E1←03`.
fn framed(payload: &[Write]) -> Vec<Write> {
    [&[(0xE1, 0x01)], payload, &[(0xE1, 0x02), (0xE1, 0x03)]].concat()
}

/// Every timer pair, D1–DC and EA/EB, in register order.
fn timers(
    timer: u16,
    on: u16,
    change: u16,
    fade_in: u16,
    fade_out: u16,
    off: u16,
    delay: u16,
) -> Vec<Write> {
    [
        (0xD1, timer),
        (0xD3, on),
        (0xD5, change),
        (0xD7, fade_in),
        (0xD9, fade_out),
        (0xDB, off),
        (0xEA, delay),
    ]
    .into_iter()
    .flat_map(|(r, t)| {
        let [m, l] = t.to_be_bytes();
        [(r, m), (r + 1, l)]
    })
    .collect()
}

/// Effect colour and DD, the driver's second frame.
fn colour_frame(c: [u8; 3]) -> Vec<Write> {
    framed(&[(0xEC, c[0]), (0xED, c[1]), (0xEE, c[2]), (0xDD, 0x64)])
}

/// The colour and brightness registers of all five LEDs of both DIMMs.
fn all_leds(c: [u8; 3], brightness: u8) -> Vec<Write> {
    DIMM_BLOCKS
        .into_iter()
        .flat_map(|b| (0..ram::LEDS_PER_BLOCK).map(move |n| ram::led_regs(b, n).unwrap()))
        .flat_map(|[r, g, b, bri]| [(r, c[0]), (g, c[1]), (b, c[2]), (bri, brightness)])
        .collect()
}

fn led_static(c: [u8; 3]) -> Vec<Write> {
    [framed(&[(0xE5, 0x21)]), framed(&all_leds(c, 100))].concat()
}

/// Each write with the sleep after it: `pause` ms after `E1←03`, `gap` ms after any other.
fn schedule(writes: &[Write], pause: u64, gap: u64) -> Vec<(Write, u64)> {
    writes
        .iter()
        .map(|&w| (w, if w == (0xE1, 0x03) { pause } else { gap }))
        .collect()
}

fn ms_arg(args: &[String], flag: &str) -> u64 {
    match args.iter().position(|a| a == flag) {
        None => 0,
        Some(i) => match args.get(i + 1).and_then(|v| v.parse().ok()) {
            Some(ms) if ms <= 1000 => ms,
            _ => fail(&format!("{flag} takes 0..=1000 ms")),
        },
    }
}

fn plan(which: &str) -> Vec<Write> {
    use ram::Effect::*;
    match which {
        // #43 pre-boot, and the lit baseline: both sticks red.
        "static-red" => ram::encode(Static {
            color: RED,
            brightness: 100,
        }),
        // Reproduce: the evening check's Blink, now from a lit state instead of after DD=0.
        "blink" => ram::encode(Blink {
            color: RED,
            brightness: 100,
            on: 0x07D0,
            off: 0x07D0,
        }),
        // Step 1's Blink (2 s on, 2 s off) with every other timer written too.
        "blink-pinned" => [
            framed(
                &[
                    &[(0xE4, 0x06)][..],
                    &timers(0x01F4, 0x07D0, 0x03E8, 0, 0, 0x07D0, 0),
                ]
                .concat(),
            ),
            colour_frame(RED),
        ]
        .concat(),
        // Comet at 0.1 s per LED: if the comet runs through the slots in turn, the far stick
        // lights within seconds.
        "comet-fast" => ram::encode(Comet {
            color: RED,
            brightness: 100,
            timer: 0x0064,
        }),
        // NEW VALUE: Comet's E4 value written to E3, OpenRGB's "random colour" path (never sent here).
        // No effect colour, so an ignored E3 leaves the previous step's steady blue on screen.
        "comet-random" => [
            framed(&[(0xE3, 0x08), (0xD1, 0x01), (0xD2, 0xF4)]),
            framed(&[(0xDD, 0x64)]),
        ]
        .concat(),
        // NEW VALUE: per-LED Blink, E5←25 (wiki only), every timer as blink-pinned, LEDs red.
        "e5-blink" => [
            framed(
                &[
                    &[(0xE5, 0x25)][..],
                    &timers(0x01F4, 0x07D0, 0x03E8, 0, 0, 0x07D0, 0),
                ]
                .concat(),
            ),
            framed(&all_leds(RED, 100)),
            colour_frame(RED),
        ]
        .concat(),
        // Breathing with every timer non-zero: 1 s fades, 1 s on, 1 s off.
        "breathing-timed" => [
            framed(
                &[
                    &[(0xE4, 0x03)][..],
                    &timers(0x03E8, 0x03E8, 0x03E8, 0x03E8, 0x03E8, 0x03E8, 0),
                ]
                .concat(),
            ),
            colour_frame(RED),
        ]
        .concat(),
        "blue" => ram::encode(Static {
            color: BLUE,
            brightness: 100,
        }),
        "white-a" => ram::encode(Static {
            color: WHITE_A,
            brightness: 100,
        }),
        "rainbow-500" => ram::encode(Rainbow {
            brightness: 100,
            timer: 0x01F4,
        }),
        "rainbow-100" => ram::encode(Rainbow {
            brightness: 100,
            timer: 0x0064,
        }),
        // Pause test (#44): per-LED static, all ten LEDs one colour, so a missed write shows
        // as an LED in the previous colour.
        "led-red" => led_static(RED),
        "led-blue" => led_static(BLUE),
        "led-green" => led_static(GREEN),
        _ => fail(&format!(
            "usage: hyperx_live <{}> [--pause-ms N] [--gap-ms N] [--live]",
            STEPS.join("|")
        )),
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
    let (pause, gap) = (ms_arg(&args, "--pause-ms"), ms_arg(&args, "--gap-ms"));
    let paced = schedule(&writes, pause, gap);
    ram::check(&writes).unwrap_or_else(|e| fail(&e.to_string()));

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

    for &((r, v), ms) in &paced {
        println!(
            "{} {ADDR:#04x} write-byte-data {r:#04x} {v:#04x}",
            adapter.dev.display()
        );
        if ms > 0 {
            println!("sleep {ms} ms");
        }
    }
    eprintln!("{} writes", writes.len());
    if !live {
        eprintln!("dry run: nothing sent");
        return;
    }

    let i2c = I2c::open(adapter, ADDR).unwrap_or_else(|e| fail(&format!("open: {e}")));
    match ram::echoes(&i2c) {
        Ok(true) => {}
        other => fail(&format!("echo check at 0xEC failed: {other:?}")),
    }
    for (n, &(w, ms)) in paced.iter().enumerate() {
        if let Err(e) = ram::send(&i2c, &[w]) {
            fail(&format!(
                "write {} of {} failed, stopped: {e}",
                n + 1,
                paced.len()
            ));
        }
        thread::sleep(Duration::from_millis(ms));
    }
    eprintln!("sent {} writes", paced.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: [Write; 1] = [(0xE1, 0x01)];
    const E: [Write; 2] = [(0xE1, 0x02), (0xE1, 0x03)];
    const RED_DD: [Write; 4] = [(0xEC, 0xFF), (0xED, 0x00), (0xEE, 0x00), (0xDD, 0x64)];

    fn f(p: &[Write]) -> Vec<Write> {
        [&S[..], p, &E[..]].concat()
    }

    #[test]
    fn every_step_passes_the_driver_check_and_is_framed() {
        for step in STEPS {
            let w = plan(step);
            ram::check(&w).unwrap_or_else(|e| panic!("{step}: {e}"));
            // Whole frames only: each starts with E1←01 and ends with E1←02, E1←03.
            let frames: Vec<&[Write]> = w.split_inclusive(|&x| x == (0xE1, 0x03)).collect();
            assert!(!frames.is_empty(), "{step}");
            for fr in frames {
                assert_eq!(fr[0], (0xE1, 0x01), "{step}");
                assert_eq!(&fr[fr.len() - 2..], &E, "{step}");
                assert!(
                    fr[1..fr.len() - 2].iter().all(|&(r, _)| r != 0xE1),
                    "{step}"
                );
            }
        }
    }

    #[test]
    fn mode_values_are_the_planned_ones() {
        let modes = |step: &str| -> Vec<Write> {
            plan(step)
                .into_iter()
                .filter(|&(r, _)| (0xE2..=0xE5).contains(&r))
                .collect()
        };
        let want: &[(&str, Write)] = &[
            ("static-red", (0xE4, 0x09)),
            ("blink", (0xE4, 0x06)),
            ("blink-pinned", (0xE4, 0x06)),
            ("comet-fast", (0xE4, 0x08)),
            ("comet-random", (0xE3, 0x08)),
            ("e5-blink", (0xE5, 0x25)),
            ("breathing-timed", (0xE4, 0x03)),
            ("blue", (0xE4, 0x09)),
            ("white-a", (0xE4, 0x09)),
            ("rainbow-500", (0xE3, 0x05)),
            ("rainbow-100", (0xE3, 0x05)),
            ("led-red", (0xE5, 0x21)),
            ("led-blue", (0xE5, 0x21)),
            ("led-green", (0xE5, 0x21)),
        ];
        assert_eq!(want.len(), STEPS.len());
        for &(step, m) in want {
            assert_eq!(modes(step), [m], "{step}");
        }
    }

    #[test]
    fn per_led_writes_reach_only_the_two_dimms() {
        for step in STEPS {
            for (r, _) in plan(step) {
                if r < 0xD1 {
                    let block = (r - 0x11) / 0x30;
                    assert!(DIMM_BLOCKS.contains(&block), "{step}: {r:#04x}");
                }
            }
        }
    }

    #[test]
    fn static_red_is_the_43_preboot_sequence() {
        let want = [f(&[(0xE4, 0x09)]), f(&RED_DD)].concat();
        assert_eq!(plan("static-red"), want);
    }

    #[test]
    fn blink_pinned_golden() {
        let mode = [
            (0xE4, 0x06),
            (0xD1, 0x01),
            (0xD2, 0xF4),
            (0xD3, 0x07),
            (0xD4, 0xD0),
            (0xD5, 0x03),
            (0xD6, 0xE8),
            (0xD7, 0x00),
            (0xD8, 0x00),
            (0xD9, 0x00),
            (0xDA, 0x00),
            (0xDB, 0x07),
            (0xDC, 0xD0),
            (0xEA, 0x00),
            (0xEB, 0x00),
        ];
        assert_eq!(plan("blink-pinned"), [f(&mode), f(&RED_DD)].concat());
    }

    #[test]
    fn comet_random_golden() {
        let want = [
            f(&[(0xE3, 0x08), (0xD1, 0x01), (0xD2, 0xF4)]),
            f(&[(0xDD, 0x64)]),
        ]
        .concat();
        assert_eq!(plan("comet-random"), want);
    }

    #[test]
    fn e5_blink_golden() {
        let mode = [
            (0xE5, 0x25),
            (0xD1, 0x01),
            (0xD2, 0xF4),
            (0xD3, 0x07),
            (0xD4, 0xD0),
            (0xD5, 0x03),
            (0xD6, 0xE8),
            (0xD7, 0x00),
            (0xD8, 0x00),
            (0xD9, 0x00),
            (0xDA, 0x00),
            (0xDB, 0x07),
            (0xDC, 0xD0),
            (0xEA, 0x00),
            (0xEB, 0x00),
        ];
        let mut leds = Vec::new();
        for base in [0x41u8, 0xA1] {
            for n in 0..5u8 {
                let r = base + 3 * n;
                leds.extend([(r, 0xFF), (r + 1, 0x00), (r + 2, 0x00), (r + 0x10, 0x64)]);
            }
        }
        assert_eq!(plan("e5-blink"), [f(&mode), f(&leds), f(&RED_DD)].concat());
    }

    #[test]
    fn breathing_timed_golden() {
        let mode = [
            (0xE4, 0x03),
            (0xD1, 0x03),
            (0xD2, 0xE8),
            (0xD3, 0x03),
            (0xD4, 0xE8),
            (0xD5, 0x03),
            (0xD6, 0xE8),
            (0xD7, 0x03),
            (0xD8, 0xE8),
            (0xD9, 0x03),
            (0xDA, 0xE8),
            (0xDB, 0x03),
            (0xDC, 0xE8),
            (0xEA, 0x00),
            (0xEB, 0x00),
        ];
        assert_eq!(plan("breathing-timed"), [f(&mode), f(&RED_DD)].concat());
    }

    #[test]
    fn rainbow_and_colour_golden() {
        let rb =
            |m: u8, l: u8| [f(&[(0xE3, 0x05), (0xD1, m), (0xD2, l)]), f(&[(0xDD, 0x64)])].concat();
        assert_eq!(plan("rainbow-500"), rb(0x01, 0xF4));
        assert_eq!(plan("rainbow-100"), rb(0x00, 0x64));
        let st = |c: [u8; 3]| {
            [
                f(&[(0xE4, 0x09)]),
                f(&[(0xEC, c[0]), (0xED, c[1]), (0xEE, c[2]), (0xDD, 0x64)]),
            ]
            .concat()
        };
        assert_eq!(plan("blue"), st([0, 0, 0xFF]));
        assert_eq!(plan("white-a"), st([0x80, 0x60, 0xFF]));
        assert_eq!(
            plan("comet-fast"),
            [f(&[(0xE4, 0x08), (0xD1, 0x00), (0xD2, 0x64)]), f(&RED_DD)].concat()
        );
        assert_eq!(
            plan("blink"),
            [
                f(&[
                    (0xE4, 0x06),
                    (0xDB, 0x07),
                    (0xDC, 0xD0),
                    (0xD3, 0x07),
                    (0xD4, 0xD0)
                ]),
                f(&RED_DD)
            ]
            .concat()
        );
    }

    #[test]
    fn led_static_golden() {
        let mut leds = Vec::new();
        for base in [0x41u8, 0xA1] {
            for n in 0..5u8 {
                let r = base + 3 * n;
                leds.extend([(r, 0x00), (r + 1, 0xFF), (r + 2, 0x00), (r + 0x10, 0x64)]);
            }
        }
        assert_eq!(plan("led-green"), [f(&[(0xE5, 0x21)]), f(&leds)].concat());
    }

    #[test]
    fn schedule_pauses_after_apply_and_gaps_elsewhere() {
        let w = plan("led-blue");
        let s = schedule(&w, 100, 2);
        assert_eq!(s.len(), w.len());
        for (i, &(x, ms)) in s.iter().enumerate() {
            assert_eq!(x, w[i]);
            assert_eq!(ms, if x == (0xE1, 0x03) { 100 } else { 2 });
        }
        assert!(schedule(&w, 0, 0).iter().all(|&(_, ms)| ms == 0));
    }
}
