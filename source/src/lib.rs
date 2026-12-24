//! RGB GUI: device model, transports, drivers and the I/O worker. The UI lives in `main.rs`.

/// std's `eprintln!`, but a line that can't be written is dropped: std's panics once stderr is
/// gone (a closed terminal, a full disk), which ended the app or only its worker (#408).
/// Shadows it in this crate and in both programs, so that no line can be forgotten. Tests keep
/// std's, whose lines the test runner hides.
#[cfg(not(test))]
#[macro_export]
macro_rules! eprintln {
    ($($line:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($line)*);
    }};
}

pub mod config;
pub mod devices;
pub mod fand;
pub mod filter;
pub mod hidpp;
pub mod instance;
pub mod model;
pub mod notify;
pub mod nvml;
pub mod restore;
pub mod resume;
pub mod scene;
pub mod signals;
pub mod transport;
pub mod worker;
