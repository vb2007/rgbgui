//! Device drivers, one file per device.
//!
//! A driver file exports `pub fn probe() -> std::io::Result<Vec<Box<dyn Device>>>`.
//! `probe` finds its devices through sysfs only (`transport::hidraw::find` for VID:PID,
//! `transport::i2c::adapters` for adapter name and PCI id, plus its fixed address) and opens
//! no device node, so detection never talks to hardware. Open the node in `controls` or `set`.
//!
//! To add a driver, add its module name to the `drivers!` list below.

use crate::model::Device;
use std::io;

pub mod mock;

type Probe = fn() -> io::Result<Vec<Box<dyn Device>>>;

macro_rules! drivers {
    ($($name:ident,)*) => {
        $(pub mod $name;)*
        const PROBES: &[(&str, Probe)] = &[$((stringify!($name), $name::probe)),*];
    };
}

drivers! {
    // one line per device module, e.g. `z790,`
}

/// Creates one driver per connected device. With `RGBGUI_MOCK` set, returns only the mock devices.
pub fn detect() -> Vec<Box<dyn Device>> {
    let probes: &[(&str, Probe)] = if std::env::var_os("RGBGUI_MOCK").is_some() {
        &[("mock", mock::probe)]
    } else {
        PROBES
    };
    probes
        .iter()
        .flat_map(|(name, probe)| {
            probe().unwrap_or_else(|e| {
                eprintln!("{name}: detection failed: {e}");
                Vec::new()
            })
        })
        .collect()
}
