//! A shutdown, a logout, Ctrl+C or a closing terminal ends the app through its own quit path,
//! so that the device write in progress is finished (#427).

use std::io::{self, Read};
use std::os::fd::FromRawFd;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread::sleep;
use std::time::Duration;

/// The eventfd the handler counts up. Never closed: a later signal still writes to it.
static ASKED: AtomicI32 = AtomicI32::new(-1);

/// The first signal that came, 0 before.
static FIRST: AtomicI32 = AtomicI32::new(0);

/// Only an atomic and a write, both allowed in a signal handler. A flag alone would need
/// polling, and that wakes an idle app.
extern "C" fn on_signal(signal: libc::c_int) {
    let _ = FIRST.compare_exchange(0, signal, Ordering::SeqCst, Ordering::SeqCst);
    let one = 1u64.to_ne_bytes();
    // SAFETY: eight bytes that live through the call; the fd stays open.
    unsafe { libc::write(ASKED.load(Ordering::SeqCst), one.as_ptr().cast(), one.len()) };
}

/// `timeout` sends its SIGTERM twice within milliseconds: only one after this ends the process
/// at once.
const AGAIN: Duration = Duration::from_millis(500);
/// How long the queued writes may take. systemd kills an autostarted program 5 s after the
/// SIGTERM (other parts of a login session after 90 s).
const DRAIN: Duration = Duration::from_secs(3);
/// When the process ends even if a write never comes back.
const LAST: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 60 });

/// From now on the first SIGTERM, SIGINT or SIGHUP doesn't end the process. Instead, on a
/// thread of its own: `ended` is called at once, `hurry` after `DRAIN` (drop what is still
/// queued), and the process ends after `LAST`. From `AGAIN` on, the same SIGTERM or SIGINT again
/// ends it at once. Another signal doesn't: a logout can close the terminal (SIGHUP) a second
/// before systemd's SIGTERM, which comes with one more SIGHUP.
/// A signal that is ignored already (nohup) stays ignored. Call it once.
pub fn on_end(
    ended: impl FnOnce() + Send + 'static,
    hurry: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    // SAFETY: no pointers.
    let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    ASKED.store(fd, Ordering::SeqCst);
    let mut ours = vec![libc::SIGTERM, libc::SIGINT, libc::SIGHUP];
    ours.retain(|signal| {
        // SAFETY: a valid pointer to a zero-initialised struct; changes nothing.
        let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe { libc::sigaction(*signal, std::ptr::null(), &mut now) };
        now.sa_sigaction != libc::SIG_IGN
    });
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            // SAFETY: ours, and never closed (see ASKED).
            let mut asked = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
            if asked.read_exact(&mut [0; 8]).is_err() {
                return;
            }
            ended();
            sleep(AGAIN);
            let first = FIRST.load(Ordering::SeqCst);
            if first != libc::SIGHUP {
                // SAFETY: back to the default action.
                unsafe { libc::signal(first, libc::SIG_DFL) };
            }
            sleep(DRAIN - AGAIN);
            hurry();
            sleep(LAST - DRAIN);
            // SAFETY: ends the process without its exit handlers, which would wait again.
            unsafe { libc::_exit(1) }
        })?;
    for signal in ours {
        // SAFETY: a handler that only writes to an fd, and a zero-initialised struct.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Lines};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Child, ChildStdout, Command, Stdio};

    /// The app's side of the tests below: does nothing in a normal run.
    #[test]
    fn ending_app() {
        let Ok(write) = std::env::var("RGBGUI_TEST_ENDING") else {
            return;
        };
        let (tx, rx) = std::sync::mpsc::channel();
        on_end(move || tx.send(()).unwrap(), || println!("hurry")).unwrap();
        println!("\nready");
        rx.recv_timeout(Duration::from_secs(20)).unwrap();
        println!("asked");
        // the write in progress
        sleep(Duration::from_millis(write.parse().unwrap()));
        println!("finished");
    }

    /// `write`: how long its write in progress takes, in ms.
    fn app(write: &str, ignoring: Option<i32>) -> (Child, Lines<BufReader<ChildStdout>>) {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "signals::tests::ending_app", "--nocapture"])
            .env("RGBGUI_TEST_ENDING", write)
            .stdout(Stdio::piped());
        // SAFETY: signal() is allowed between fork and exec.
        unsafe {
            command.pre_exec(move || {
                // a shell starts background jobs with SIGINT ignored, which would stay so
                for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                    let ignored = ignoring == Some(signal);
                    let action = if ignored {
                        libc::SIG_IGN
                    } else {
                        libc::SIG_DFL
                    };
                    libc::signal(signal, action);
                }
                Ok(())
            })
        };
        let mut child = command.spawn().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut app = (child, lines);
        wait_for(&mut app, "ready");
        app
    }

    fn wait_for(app: &mut (Child, Lines<BufReader<ChildStdout>>), text: &str) {
        let said = app.1.any(|l| l.is_ok_and(|l| l == text));
        assert!(said, "it ended before {text:?}: {:?}", app.0.wait());
    }

    fn send(app: &(Child, Lines<BufReader<ChildStdout>>), signal: i32) {
        // SAFETY: a plain syscall on our own child, not reaped yet.
        assert_eq!(unsafe { libc::kill(app.0.id() as i32, signal) }, 0);
    }

    #[test]
    fn each_signal_lets_the_write_in_progress_finish() {
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            let mut app = app("500", None);
            // twice, as `timeout` does, and as systemd does at a shutdown
            for signal in [signal, signal, libc::SIGHUP] {
                send(&app, signal);
            }
            wait_for(&mut app, "asked");
            send(&app, libc::SIGHUP);
            wait_for(&mut app, "finished");
            assert!(app.0.wait().unwrap().success(), "signal {signal}");
        }
    }

    #[test]
    fn a_later_ctrl_c_ends_it_at_once() {
        for signal in [libc::SIGTERM, libc::SIGINT] {
            let mut app = app("30000", None);
            send(&app, signal);
            wait_for(&mut app, "asked");
            // counts from AGAIN on
            let ended = loop {
                match app.0.try_wait().unwrap() {
                    Some(status) => break status,
                    None => send(&app, signal),
                }
                sleep(Duration::from_millis(100));
            };
            assert_eq!(ended.signal(), Some(signal));
        }
    }

    #[test]
    fn a_later_signal_of_another_kind_doesnt_cut_the_write() {
        for (first, later) in [
            (libc::SIGHUP, [libc::SIGTERM, libc::SIGINT]),
            (libc::SIGTERM, [libc::SIGINT, libc::SIGHUP]),
            (libc::SIGINT, [libc::SIGTERM, libc::SIGHUP]),
        ] {
            let mut app = app("30000", None);
            send(&app, first);
            // later than AGAIN, and the write goes on until the last limit
            wait_for(&mut app, "hurry");
            for signal in later {
                send(&app, signal);
            }
            assert_eq!(app.0.wait().unwrap().code(), Some(1), "{first}");
        }
    }

    #[test]
    fn a_write_that_never_returns_ends_at_the_last_limit() {
        let mut app = app("30000", None);
        send(&app, libc::SIGHUP);
        wait_for(&mut app, "hurry");
        assert_eq!(app.0.wait().unwrap().code(), Some(1));
    }

    #[test]
    fn a_hangup_ignored_by_nohup_stays_ignored() {
        let mut app = app("500", Some(libc::SIGHUP));
        let status = std::fs::read_to_string(format!("/proc/{}/status", app.0.id())).unwrap();
        let mask = |name: &str| {
            let line = status.lines().find_map(|l| l.strip_prefix(name)).unwrap();
            u64::from_str_radix(line.trim(), 16).unwrap()
        };
        let bit = |signal: i32| 1u64 << (signal - 1);
        assert_ne!(mask("SigIgn:") & bit(libc::SIGHUP), 0);
        assert_ne!(mask("SigCgt:") & bit(libc::SIGTERM), 0);
        app.0.kill().unwrap();
        app.0.wait().unwrap();
    }
}
