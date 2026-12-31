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
pub mod text_size;
pub mod transport;
pub mod tray_host;
pub mod worker;

/// Tries a check with a time limit up to 20 times. A busy machine makes some tries late, a fault
/// in the app makes all of them late.
#[cfg(test)]
pub(crate) fn one_of_20_tries(mut check: impl FnMut() -> Result<(), String>) {
    let mut late = Vec::new();
    for _ in 0..20 {
        match check() {
            Ok(()) => return,
            Err(e) => late.push(e),
        }
    }
    panic!("20 of 20 tries failed: {late:#?}");
}

/// Waits until a file or socket this test closed is really closed: a program that another test
/// starts just then has a copy of it until it runs.
#[cfg(test)]
pub(crate) fn until_closed(mut closed: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !closed() {
        assert!(start.elapsed().as_secs() < 60, "still open");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}
