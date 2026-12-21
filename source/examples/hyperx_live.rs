//! Live test for the HyperX DDR4 RGB DIMMs (#8). Run only with the orchestrator's approval and
//! the user watching both DIMMs.
//!
//!   cargo run --example hyperx_live -- <test|cyan|rainbow>          dry run: gate + plan, no bus access
//!   cargo run --example hyperx_live -- <test|cyan|rainbow> --live   gate, echo check, then write
//!
//! test    four blocks red/green/blue/magenta, brightness ramp 20..100 %
//! cyan    OpenRGB's saved Direct cyan (00 FB FF, brightness 100) on all four blocks
//! rainbow factory default
//! order   LED 0 white, LEDs 1-4 black (LED order)
//! off     E3<-01 (wiki-only)
//! black   Static black (fallback for off)
//! rainbow-fast  Rainbow at timer 0x01F4

use rgbgui::devices::hyperx_dram::{self as ram, ADDR, Independent, Led, Write};
use rgbgui::transport::i2c::I2c;
use std::{fs, process::Command};

const PART: &str = "KF3600C18D4/16GX";

fn plan(which: &str) -> Vec<Write> {
    let blocks = |led: &dyn Fn(u8, usize) -> Led| -> Vec<(u8, [Led; 5])> {
        (0..4u8)
            .map(|b| (b, std::array::from_fn(|n| led(b, n))))
            .collect()
    };
    match which {
        "test" => {
            let cols = [[0xFF, 0, 0], [0, 0xFF, 0], [0, 0, 0xFF], [0xFF, 0, 0xFF]];
            let b = blocks(&|b, n| Led {
                color: cols[b as usize],
                brightness: 20 * (n as u8 + 1),
            });
            ram::encode_independent(Independent::Static, &b)
        }
        "cyan" => {
            let b = blocks(&|_, _| Led {
                color: [0x00, 0xFB, 0xFF],
                brightness: 100,
            });
            ram::encode_independent(Independent::Static, &b)
        }
        "rainbow" => ram::encode_factory(),
        // LED 0 white, LEDs 1-4 black, on the two detected DIMMs (blocks 0x41, 0xA1) only
        "order" => {
            let white = Led {
                color: [0xFF; 3],
                brightness: 100,
            };
            let black = Led {
                color: [0; 3],
                brightness: 100,
            };
            let leds = [white, black, black, black, black];
            ram::encode_independent(Independent::Static, &[(1, leds), (3, leds)])
        }
        "off" => ram::encode(ram::Effect::Off),
        "black" => ram::encode(ram::Effect::Static {
            color: [0; 3],
            brightness: 100,
        }),
        // the mode frame only, like encode_factory: no DD write on E3 modes (untested)
        "rainbow-fast" => {
            let mut w = ram::encode(ram::Effect::Rainbow {
                brightness: 100,
                timer: 0x01F4,
            });
            w.truncate(6);
            assert_eq!(w[5], (0xE1, 0x03));
            w
        }
        _ => fail("usage: hyperx_live <test|cyan|rainbow|order|off|black|rainbow-fast> [--live]"),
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
    let pgrep = Command::new("pgrep").args(["-afi", "openrgb"]).output();
    match pgrep {
        Ok(o) if o.stdout.is_empty() => {}
        Ok(o) => fail(&format!(
            "openrgb running: {}",
            String::from_utf8_lossy(&o.stdout)
        )),
        Err(e) => fail(&format!("pgrep: {e}")),
    }
    eprintln!(
        "gate ok: {} ({}), SPD 0x51/0x53 {PART} fury, no openrgb",
        adapter.dev.display(),
        adapter.name
    );

    for &(r, v) in &writes {
        println!(
            "{} {ADDR:#04x} write-byte-data {r:#04x} {v:#04x}",
            adapter.dev.display()
        );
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
    match ram::send(&i2c, &writes) {
        Ok(()) => eprintln!("sent {} writes", writes.len()),
        Err(e) => fail(&format!("write failed, stopped: {e}")),
    }
}
