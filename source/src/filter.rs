//! Owns one PipeWire filter process (`pipewire -c <config>`) for a sound feature (#311).
//!
//! The rule: sound must never end up silent or stuck. WirePlumber links apps straight to the
//! real output when the filter is gone, so a filter that misbehaves is killed (about 30 ms of
//! silence) and started again. After [`TRIES`] failures within [`WINDOW`] it stays off, with the
//! reason.
//! A filter holds no state worth saving, so ending it is always SIGKILL, which also ends a
//! frozen one. It ends with the app too, however the app ends (`PR_SET_PDEATHSIG`).

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Failures within `WINDOW` before it gives up: ones at the start, and hangs of a filter that
/// worked in between.
pub const TRIES: usize = 3;
const WINDOW: Duration = Duration::from_secs(600);
/// The wait before the next start, times the failures so far.
const RETRY: Duration = Duration::from_secs(2);

#[derive(Default)]
struct State {
    want: bool,
    /// The supervising thread runs.
    running: bool,
    pid: Option<u32>,
    /// When the failures of the last `WINDOW` happened.
    failures: Vec<Instant>,
    /// Why `replace` killed it.
    reason: Option<String>,
    /// `renew` killed it.
    renew: bool,
    /// The last start had to wait: its `command` was `NotConnected`.
    away: bool,
    error: Option<String>,
    /// Something changed that the page shows.
    news: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

/// A handle; clones share the one process.
#[derive(Clone, Default)]
pub struct Filter(Arc<Shared>);

impl Filter {
    /// Starts the process `command` makes and keeps it running. Does nothing while it runs.
    /// `why` reads the reason after a failure, such as the process's log.
    /// A `command` that ends with `NotConnected`, as what the process needs isn't there yet, is
    /// no failure: it's asked again until it is.
    pub fn start(
        &self,
        command: impl Fn() -> io::Result<Command> + Send + 'static,
        why: impl Fn() -> Option<String> + Send + 'static,
    ) -> io::Result<()> {
        self.start_with(command, why, RETRY, WINDOW)
    }

    fn start_with(
        &self,
        command: impl Fn() -> io::Result<Command> + Send + 'static,
        why: impl Fn() -> Option<String> + Send + 'static,
        retry: Duration,
        window: Duration,
    ) -> io::Result<()> {
        let mut state = self.0.lock();
        if state.running {
            state.want = true;
            return Ok(());
        }
        let shared = self.0.clone();
        // this thread outlives every child it starts: the kernel sends the death signal when
        // the thread that started the child ends, not the process
        std::thread::Builder::new()
            .name("filter".into())
            .spawn(move || supervise(&shared, command, why, retry, window))?;
        *state = State {
            want: true,
            running: true,
            ..State::default()
        };
        Ok(())
    }

    /// Ends the process and waits until it's gone.
    pub fn stop(&self) {
        let mut state = self.0.lock();
        state.want = false;
        state.error = None;
        kill(state.pid);
        self.0.changed.notify_all();
        let gone = self
            .0
            .changed
            .wait_timeout_while(state, Duration::from_secs(2), |s| s.running)
            .unwrap()
            .1;
        if gone.timed_out() {
            eprintln!("rgbgui: a sound filter didn't end within 2 s");
        }
    }

    /// The running process.
    pub fn pid(&self) -> Option<u32> {
        self.0.lock().pid
    }

    /// It runs, or waits for its next try.
    pub fn running(&self) -> bool {
        self.0.lock().running
    }

    /// Why it gave up.
    pub fn error(&self) -> Option<String> {
        self.0.lock().error.clone()
    }

    /// Kills process `pid`, if it's still the one running, so that a new one takes its place.
    pub fn replace(&self, pid: u32, why: &str) {
        let mut state = self.0.lock();
        if state.pid == Some(pid) {
            state.reason = Some(why.into());
            kill(state.pid);
        }
    }

    /// `replace`, when the process isn't at fault: it doesn't count as a failure.
    pub fn renew(&self, pid: u32) {
        let mut state = self.0.lock();
        if state.pid == Some(pid) {
            state.renew = true;
            kill(state.pid);
        }
    }

    /// It waits for what the process needs (see `start`).
    pub fn away(&self) -> bool {
        let state = self.0.lock();
        state.running && state.away
    }

    /// Wakes `wait_news`.
    pub fn tell(&self) {
        self.0.lock().news = true;
        self.0.changed.notify_all();
    }

    /// Blocks until something changed that the page shows.
    pub fn wait_news(&self) {
        let state = self.0.lock();
        self.0.changed.wait_while(state, |s| !s.news).unwrap().news = false;
    }
}

/// Only with the state locked: a pid in it isn't reaped yet, so it can't be another process.
fn kill(pid: Option<u32>) {
    if let Some(pid) = pid {
        // SAFETY: a plain syscall on our own child.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
}

fn supervise(
    shared: &Shared,
    command: impl Fn() -> io::Result<Command>,
    why: impl Fn() -> Option<String>,
    retry: Duration,
    window: Duration,
) {
    loop {
        if !shared.lock().want {
            break;
        }
        // not locked: it may take a while, and the page asks for the state meanwhile
        let command = command();
        let mut state = shared.lock();
        if !state.want {
            break;
        }
        state.away = matches!(&command, Err(e) if e.kind() == io::ErrorKind::NotConnected);
        let failure = match command.and_then(spawn) {
            Ok(mut child) => {
                state.pid = Some(child.id());
                drop(state);
                let froze = await_end(child.id());
                state = shared.lock();
                state.pid = None;
                let status = child.wait();
                let reason = state.reason.take().or_else(|| match froze {
                    true => Some("it froze".into()),
                    false => why(),
                });
                reason.unwrap_or_else(|| match status {
                    Ok(status) => format!("it ended with {status}"),
                    Err(e) => e.to_string(),
                })
            }
            Err(e) => format!("it didn't start: {e}"),
        };
        if !state.want {
            break;
        }
        let mut wait = retry;
        if !std::mem::take(&mut state.renew) && !state.away {
            state.failures.retain(|t| t.elapsed() < window);
            state.failures.push(Instant::now());
            let failures = state.failures.len();
            eprintln!("rgbgui: a sound filter ended ({failures} of {TRIES}): {failure}");
            if failures >= TRIES {
                state.error = Some(failure);
                break;
            }
            wait = retry * failures as u32;
        }
        drop(
            shared
                .changed
                .wait_timeout_while(state, wait, |s| s.want)
                .unwrap(),
        );
    }
    let mut state = shared.lock();
    state.running = false;
    state.news = true;
    shared.changed.notify_all();
}

fn spawn(mut command: Command) -> io::Result<Child> {
    let parent = std::process::id();
    // SAFETY: prctl, getppid and raw_os_error only: all fine between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            // the app may have ended before the line above
            if libc::getppid() as u32 != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    command.stdin(Stdio::null()).spawn()
}

/// Blocks until the child ends, without reaping it. One that is stopped (frozen) would hold
/// the sound: it's killed, and the result is true.
fn await_end(pid: u32) -> bool {
    let mut events = libc::WEXITED | libc::WSTOPPED;
    loop {
        // SAFETY: siginfo_t is plain data, and waitid only writes into it.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let r = unsafe { libc::waitid(libc::P_PID, pid, &mut info, events | libc::WNOWAIT) };
        if r != 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        if info.si_code != libc::CLD_STOPPED {
            return events == libc::WEXITED;
        }
        kill(Some(pid));
        events = libc::WEXITED;
    }
}

/// Runs a helper program and returns what it prints. PipeWire's tools wait forever for a peer
/// that hangs, so one that takes longer than `limit` is killed: `TimedOut`.
pub fn run(program: &str, args: &[&str], limit: Duration) -> io::Result<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut out = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = io::Read::read_to_end(&mut out, &mut bytes);
        // another program's name in PipeWire's list needn't be UTF-8
        let _ = tx.send(read.map(|_| String::from_utf8_lossy(&bytes).into_owned()));
    });
    let Ok(text) = rx.recv_timeout(limit) else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{program} didn't answer"),
        ));
    };
    let status = child.wait()?;
    if !status.success() {
        return Err(io::Error::other(format!("{program} ended with {status}")));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    fn sh(script: &'static str) -> impl Fn() -> io::Result<Command> + Send {
        move || {
            let mut c = Command::new("sh");
            c.args(["-c", script]);
            Ok(c)
        }
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(10), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn alive(pid: u32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    #[test]
    fn starts_and_stops() {
        let f = Filter::default();
        f.stop(); // nothing runs: no wait
        f.start(sh("exec sleep 60"), || None).unwrap();
        until("started", || f.pid().is_some());
        let pid = f.pid().unwrap();
        f.start(sh("exec sleep 61"), || None).unwrap();
        assert_eq!(f.pid(), Some(pid), "already running");
        f.stop();
        assert!(!alive(pid) && f.pid().is_none() && f.error().is_none());
        f.start(sh("exec sleep 60"), || None).unwrap();
        until("started again", || f.pid().is_some());
        f.stop();
    }

    #[test]
    fn gives_up_after_three_failures_with_the_reason() {
        let f = Filter::default();
        let starts = Arc::new(AtomicU32::new(0));
        let count = starts.clone();
        let command = move || {
            count.fetch_add(1, Ordering::Relaxed);
            sh("exit 3")()
        };
        f.start_with(
            command,
            || Some("no such plugin".into()),
            Duration::ZERO,
            WINDOW,
        )
        .unwrap();
        f.wait_news();
        assert_eq!(f.error().as_deref(), Some("no such plugin"));
        assert_eq!(starts.load(Ordering::Relaxed), TRIES as u32);
        // the user's off and on tries again
        f.stop();
        assert_eq!(f.error(), None);
        f.start(sh("exec sleep 60"), || None).unwrap();
        until("started", || f.pid().is_some());
        f.stop();
    }

    #[test]
    fn a_missing_program_is_a_failure() {
        let f = Filter::default();
        f.start_with(
            || Ok(Command::new("/nonexistent")),
            || None,
            Duration::ZERO,
            WINDOW,
        )
        .unwrap();
        f.wait_news();
        assert!(f.error().unwrap().contains("didn't start"));
    }

    #[test]
    fn what_isnt_its_fault_doesnt_count() {
        let f = Filter::default();
        let asked = Arc::new(AtomicU32::new(0));
        let there = Arc::new(AtomicBool::new(false));
        let (count, ready) = (asked.clone(), there.clone());
        let command = move || {
            count.fetch_add(1, Ordering::Relaxed);
            match ready.load(Ordering::Relaxed) {
                false => Err(io::ErrorKind::NotConnected.into()),
                true => sh("exec sleep 60")(),
            }
        };
        f.start_with(command, || None, Duration::from_millis(20), WINDOW)
            .unwrap();
        // more often than a fault may happen
        until("waiting", || {
            f.away() && asked.load(Ordering::Relaxed) > TRIES as u32
        });
        there.store(true, Ordering::Relaxed);
        until("started", || f.pid().is_some());
        assert!(!f.away());
        for _ in 0..2 * TRIES {
            until("running", || f.pid().is_some());
            let pid = f.pid().unwrap();
            f.renew(pid);
            until("renewed", || f.pid() != Some(pid));
        }
        until("running", || f.pid().is_some());
        assert!(f.error().is_none() && f.0.lock().failures.is_empty());
        f.stop();
    }

    #[test]
    fn a_frozen_process_is_replaced() {
        let f = Filter::default();
        f.start_with(sh("exec sleep 60"), || None, Duration::ZERO, WINDOW)
            .unwrap();
        until("started", || f.pid().is_some());
        let first = f.pid().unwrap();
        unsafe { libc::kill(first as i32, libc::SIGSTOP) };
        until("replaced", || f.pid().is_some_and(|p| p != first));
        assert!(!alive(first));
        f.stop();
    }

    /// Kills the running process as the health check does, and waits until it's gone.
    fn hang(f: &Filter) {
        until("running", || f.pid().is_some());
        let pid = f.pid().unwrap();
        f.replace(pid + 1, "another process"); // not ours: nothing happens
        assert_eq!(f.pid(), Some(pid));
        f.replace(pid, "it hung");
        until("replaced", || f.pid() != Some(pid));
    }

    #[test]
    fn repeated_hangs_count_only_within_the_window() {
        let f = Filter::default();
        f.start_with(sh("exec sleep 60"), || None, Duration::ZERO, WINDOW)
            .unwrap();
        (0..TRIES).for_each(|_| hang(&f));
        f.wait_news();
        assert_eq!(f.error().as_deref(), Some("it hung"));
        assert!(!f.running());
        // each one long after the last
        f.start_with(sh("exec sleep 60"), || None, Duration::ZERO, Duration::ZERO)
            .unwrap();
        (0..2 * TRIES).for_each(|_| hang(&f));
        until("running", || f.pid().is_some());
        assert_eq!(f.error(), None);
        f.stop();
    }

    #[test]
    fn a_stop_cuts_the_wait_before_a_retry() {
        let f = Filter::default();
        f.start_with(sh("exit 1"), || None, Duration::from_secs(60), WINDOW)
            .unwrap();
        until("failed once", || f.0.lock().failures.len() == 1);
        let start = Instant::now();
        f.stop();
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// The app's side of `the_filter_ends_with_a_killed_app`: does nothing in a normal run.
    #[test]
    fn killed_app() {
        if std::env::var_os("RGBGUI_TEST_KILLED_APP").is_none() {
            return;
        }
        let f = Filter::default();
        f.start(sh("exec sleep 60"), || None).unwrap();
        until("started", || f.pid().is_some());
        println!("filter={}", f.pid().unwrap());
        std::thread::sleep(Duration::from_secs(60));
    }

    #[test]
    fn the_filter_ends_with_a_killed_app() {
        use std::io::BufRead;
        let mut app = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "filter::tests::killed_app", "--nocapture"])
            .env("RGBGUI_TEST_KILLED_APP", "1")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = io::BufReader::new(app.stdout.take().unwrap());
        let pid: u32 = out
            .lines()
            .find_map(|l| l.unwrap().split("filter=").nth(1)?.trim().parse().ok())
            .expect("the filter's pid");
        assert!(alive(pid));
        app.kill().unwrap(); // SIGKILL
        app.wait().unwrap();
        // gone, or a zombie that this machine's init hasn't collected yet
        until("the filter ended too", || {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .map_or(true, |s| s.contains(") Z "))
        });
    }

    #[test]
    fn a_tool_has_a_deadline() {
        let limit = Duration::from_millis(200);
        assert_eq!(run("echo", &["a b"], limit * 20).unwrap(), "a b\n");
        let odd = run("printf", &[r"a\377b"], limit * 20).unwrap();
        assert_eq!(odd, "a\u{fffd}b", "not UTF-8");
        assert!(run("false", &[], limit * 20).is_err());
        let hung = run("sleep", &["60"], limit).unwrap_err();
        assert_eq!(hung.kind(), io::ErrorKind::TimedOut);
        assert_eq!(
            run("/nonexistent", &[], limit).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }
}
