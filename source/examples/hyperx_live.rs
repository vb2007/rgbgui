//! Live test for the HyperX DDR4 RGB DIMMs (#8). Run only with the orchestrator's approval and
//! the user watching both DIMMs.
//!
//!   cargo run --example hyperx_live -- <test|cyan|rainbow>          dry run: gate + plan, no bus access
//!   cargo run --example hyperx_live -- <test|cyan|rainbow> --live   gate, echo check, then write
//!
//! Steps: see `plan`; each is one write list from the driver's own encoder.

use rgbgui::devices::hyperx_dram::{self as ram, ADDR, Write};
use rgbgui::transport::i2c::I2c;
use std::{fs, process::Command};

const PART: &str = "KF3600C18D4/16GX";

const RED: [u8; 3] = [0xFF, 0x00, 0x00];

/// Evening checks for #28's checklist: solid colours, on/off and yes/no questions only.
fn plan(which: &str) -> Vec<Write> {
    use ram::Effect::*;
    match which {
        "off" => ram::encode(Off),
        "static-red" => ram::encode(Static {
            color: RED,
            brightness: 100,
        }),
        "static-dark" => ram::encode(Static {
            color: RED,
            brightness: 0,
        }),
        "reset" => ram::encode_factory(),
        "rainbow-dark" => ram::encode(Rainbow {
            brightness: 0,
            timer: 0x07D0,
        }),
        "blink" => ram::encode(Blink {
            color: RED,
            brightness: 100,
            on: 0x07D0,
            off: 0x07D0,
        }),
        "breathing" => ram::encode(Breathing {
            color: RED,
            brightness: 100,
            fade_in: 0x07D0,
            fade_out: 0x07D0,
            off: 0,
        }),
        "heartbeat" => ram::encode(Heartbeat {
            color: RED,
            brightness: 100,
            on: 0x01F4,
            off: 0x07D0,
            delay: 0x03E8,
        }),
        "comet" => ram::encode(Comet {
            color: RED,
            brightness: 100,
            timer: 0x01F4,
        }),
        "bounce" => ram::encode(Bounce {
            color: RED,
            brightness: 100,
            timer: 0x01F4,
        }),
        "cycle" => ram::encode(Cycle {
            brightness: 100,
            on: 0x05DC,
            change: 0x05DC,
        }),
        _ => fail(
            "usage: hyperx_live <off|static-red|static-dark|reset|rainbow-dark|blink|breathing|heartbeat|comet|bounce|cycle> [--live]",
        ),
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
