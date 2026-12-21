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

use crate::model::Device;
use std::io;

pub mod mock;

type Probe = fn() -> io::Result<Vec<Box<dyn Device>>>;

macro_rules! drivers {
    ($($name:ident),* $(,)?) => {
        const PROBES: &[(&str, Probe)] = &[$((stringify!($name), $name::probe)),*];
    };
}

drivers! {
    mock,
}

/// Creates one driver per connected device. With `RGBGUI_MOCK` set, returns only the mock devices.
pub fn detect() -> Vec<Box<dyn Device>> {
    let mock = std::env::var_os("RGBGUI_MOCK").is_some();
    PROBES
        .iter()
        .filter(|(name, _)| (*name == "mock") == mock)
        .flat_map(|(name, probe)| {
            probe().unwrap_or_else(|e| {
                eprintln!("{name}: detection failed: {e}");
                Vec::new()
            })
        })
        .collect()
}
