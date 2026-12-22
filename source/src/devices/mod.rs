//! Device drivers, one file per device.
//!
//! A driver file exports `pub fn probe() -> std::io::Result<Vec<Box<dyn Device>>>`.
//! `probe` finds its devices through sysfs only (`transport::hidraw::find` for VID:PID,
//! `transport::i2c::adapters` for adapter name and PCI id, plus its fixed address) and opens
//! no device node, so detection never talks to hardware. Open the node in `controls` or `set`.
//!
//! To add a driver, add two lines: `pub mod <name>;` and `<name>,` in the `drivers!` list.
//! The modules stay outside the macro so that rustfmt formats their files.
//! On a merge conflict in either list, keep both lines.
//!
//! Tests that touch hardware: a test that only reads may be `#[ignore]`. A test that writes
//! to a device must be `#[ignore]` **and** return early unless `live_write_opt_in` says yes,
//! before it opens anything. `cargo test -- --ignored` runs every ignored test at once, so
//! `#[ignore]` alone doesn't stop a write. Run one write test like this:
//! `RGBGUI_LIVE_WRITE=devices::x::tests::y cargo test devices::x::tests::y -- --exact --ignored`

use crate::model::Device;
use std::io;

pub mod ajazz_ak820_max;
pub mod fans;
pub mod g502;
pub mod g733;
pub mod gigabyte_fusion2;
pub mod gigabyte_rtx4060ti;
pub mod hyperx_dram;
pub mod mock;
pub mod steam_controller;

// the live smoke test for the real hardware (#63); not a driver
#[cfg(test)]
mod smoke;

type Probe = fn() -> io::Result<Vec<Box<dyn Device>>>;

macro_rules! drivers {
    ($($name:ident),* $(,)?) => {
        const PROBES: &[(&str, Probe)] = &[$((stringify!($name), $name::probe)),*];
    };
}

drivers! {
    ajazz_ak820_max,
    fans,
    g502,
    g733,
    hyperx_dram,
    mock,
    gigabyte_fusion2,
    steam_controller,
    gigabyte_rtx4060ti,
}

/// True only when `RGBGUI_LIVE_WRITE` names exactly this test (its full path, as
/// `cargo test` prints it). Write tests call it first and return when it says no.
#[cfg(test)]
pub fn live_write_opt_in(test: &str) -> bool {
    let allowed = opted_in(std::env::var_os("RGBGUI_LIVE_WRITE").as_deref(), test);
    if !allowed {
        eprintln!("{test}: skipped, it writes to hardware; set RGBGUI_LIVE_WRITE={test} to run it");
    }
    allowed
}

#[cfg(test)]
fn opted_in(env: Option<&std::ffi::OsStr>, test: &str) -> bool {
    !test.is_empty() && env.is_some_and(|v| v == test)
}

/// Creates one driver per connected device. With `RGBGUI_MOCK` set, returns only the mock devices.
pub fn detect() -> Vec<Box<dyn Device>> {
    detect_from(PROBES, std::env::var_os("RGBGUI_MOCK").is_some())
}

/// Runs the probes (only "mock" when `mock`, all others otherwise). A probe that fails or
/// panics is logged and skipped.
fn detect_from(probes: &[(&str, Probe)], mock: bool) -> Vec<Box<dyn Device>> {
    probes
        .iter()
        .filter(|(name, _)| (*name == "mock") == mock)
        .flat_map(|(name, probe)| {
            crate::worker::guarded(probe).unwrap_or_else(|e| {
                eprintln!("{name}: detection failed: {e}");
                Vec::new()
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn live_write_needs_the_exact_test_name() {
        let me = "devices::x::tests::write_colour";
        assert!(opted_in(Some(OsStr::new(me)), me));
        for env in [
            None,
            Some(""),
            Some("1"),
            Some("devices::x::tests"),
            Some("devices::x::tests::write_colour2"),
        ] {
            assert!(!opted_in(env.map(OsStr::new), me), "{env:?}");
        }
        assert!(!opted_in(Some(OsStr::new("")), ""));
    }

    fn panics() -> io::Result<Vec<Box<dyn Device>>> {
        panic!("probe exploded")
    }

    #[test]
    fn a_panicking_probe_is_skipped() {
        let probes: &[(&str, Probe)] = &[("broken", panics), ("other", mock::probe)];
        let found = detect_from(probes, false);
        assert_eq!(found.len(), mock::probe().unwrap().len());
    }
}
