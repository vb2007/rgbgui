//! One app instance per user, so two workers never drive the same devices at once (#105).
//!
//! The first instance holds an exclusive lock on `<name>.lock` in the runtime directory and
//! listens on `<name>.sock` beside it. A later launch finds the lock taken and connects: the
//! connection itself is the request to bring the window forward. The running instance answers
//! one byte: `k` once its window was actually brought forward, or `c` once it is closing.
//! On `c`, no answer, or no socket, the launch waits for the lock instead: it takes over when
//! the old instance has gone, and gives up with an error if it never goes. It never starts a
//! second worker while the lock is held.

use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The longest a later launch waits for a running instance that neither brings its window
/// forward nor exits. Closing takes up to `Connection::finish`'s 15 s plus the command in flight,
/// so this is generous; past it the instance counts as frozen and the launch reports an error.
const WAIT: Duration = Duration::from_secs(60);
/// How long a running instance has to bring its window forward and say so.
const ACK_TIMEOUT: Duration = Duration::from_secs(2);
const SHOWN: u8 = b'k';
const CLOSING: u8 = b'c';

/// Held by the first instance: the lock is released when it drops (or the process dies).
pub struct Guard {
    _lock: File,
    listener: UnixListener,
    closing: Arc<AtomicBool>,
}

pub enum Start {
    /// No other instance: run, and keep the guard until the worker has finished.
    First(Guard),
    /// Another instance runs and brought its window forward: exit.
    Shown,
}

/// One launch's request. Call [`Ack::shown`] once the window was brought forward; dropping it
/// unsent tells the launch nothing, so it falls back to waiting for the lock.
pub struct Ack(UnixStream);

impl Ack {
    /// The instance is quitting after all: the launch waits for the lock instead.
    pub fn closing(mut self) {
        let _ = self.0.write_all(&[CLOSING]);
    }

    pub fn shown(mut self) {
        let _ = self.0.write_all(&[SHOWN]);
    }
}

/// `$XDG_RUNTIME_DIR`, or else a private `/tmp/rgbgui-<uid>` directory.
/// shortcut: a launch with XDG_RUNTIME_DIR set and one without get different locks; desktop
/// sessions always set it, so both launches see the same one.
pub fn runtime_dir() -> io::Result<PathBuf> {
    // SAFETY: getuid has no preconditions and can't fail.
    let uid = unsafe { libc::getuid() };
    runtime_dir_from(std::env::var_os("XDG_RUNTIME_DIR"), Path::new("/tmp"), uid)
}

fn runtime_dir_from(xdg: Option<OsString>, base: &Path, uid: u32) -> io::Result<PathBuf> {
    if let Some(dir) = xdg.map(PathBuf::from).filter(|p| p.is_absolute()) {
        return Ok(dir);
    }
    let dir = base.join(format!("rgbgui-{uid}"));
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(at(&dir, e)),
        _ => {}
    }
    // /tmp is shared: refuse a directory (or link) someone else planted there
    let meta = fs::symlink_metadata(&dir).map_err(|e| at(&dir, e))?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "{} is not a private directory of this user; set XDG_RUNTIME_DIR",
            dir.display()
        )));
    }
    Ok(dir)
}

/// Takes `<name>.lock` in `dir`, or asks the instance that holds it to come forward.
pub fn start(dir: &Path, name: &str) -> io::Result<Start> {
    start_within(dir, name, WAIT)
}

fn start_within(dir: &Path, name: &str, wait: Duration) -> io::Result<Start> {
    let path = dir.join(format!("{name}.lock"));
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        // flock needs no write access: a lock file someone made read-only still works
        .or_else(|rw| {
            File::open(&path)
                .map_err(|ro| io::Error::new(ro.kind(), format!("{rw}; read-only: {ro}")))
        })
        .map_err(|e| at(&path, e))?;
    let socket = dir.join(format!("{name}.sock"));
    let deadline = Instant::now() + wait;
    let mut told = false;
    loop {
        let why = match lock.try_lock() {
            Ok(()) => {
                // the lock is ours, so a socket file still here is left from a crashed run
                match fs::remove_file(&socket) {
                    Err(e) if e.kind() != ErrorKind::NotFound => return Err(at(&socket, e)),
                    _ => {}
                }
                let listener = UnixListener::bind(&socket).map_err(|e| at(&socket, e))?;
                return Ok(Start::First(Guard {
                    _lock: lock,
                    listener,
                    closing: Arc::default(),
                }));
            }
            Err(TryLockError::WouldBlock) => match ask(&socket) {
                Ok(SHOWN) => return Ok(Start::Shown),
                Ok(CLOSING) => Err("it is closing".to_string()),
                Ok(other) => Ok(format!("it answered {other:#04x}")),
                Err(e) => Ok(e.to_string()),
            },
            Err(TryLockError::Error(e)) => return Err(at(&path, e)),
        };
        if !told {
            // plain words here; the technical reason goes into the error if it never exits
            if why.is_err() {
                eprintln!("rgbgui is closing; waiting for it to finish");
            } else {
                eprintln!(
                    "rgbgui is already running but didn't answer; waiting up to {} s for it to close",
                    wait.as_secs()
                );
            }
            told = true;
        }
        let why = why.unwrap_or_else(|closing| closing);
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "rgbgui is already running, but it neither came forward nor exited within {} s \
                 ({}: {why})",
                wait.as_secs(),
                socket.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Connects (the connection is the request) and returns the running instance's one-byte answer.
fn ask(socket: &Path) -> io::Result<u8> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(ACK_TIMEOUT))?;
    let mut answer = [0u8; 1];
    stream.read_exact(&mut answer)?;
    Ok(answer[0])
}

/// Hands each accepted connection to `handle`. A failed accept (say EMFILE, out of file
/// descriptors) calls `pause` first, so a lasting failure can't spin a core.
fn serve<S>(
    incoming: impl Iterator<Item = io::Result<S>>,
    mut handle: impl FnMut(S),
    mut pause: impl FnMut(),
) {
    for stream in incoming {
        match stream {
            Ok(stream) => handle(stream),
            Err(_) => pause(),
        }
    }
}

fn at(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

impl Guard {
    /// Calls `show` (on a thread of its own) for each later launch, with the [`Ack`] to send
    /// once the window was brought forward. Once [`Guard::closing`] was called, launches get the
    /// closing answer instead and `show` isn't called.
    pub fn on_show(&self, show: impl Fn(Ack) + Send + 'static) -> io::Result<()> {
        let listener = self.listener.try_clone()?;
        let closing = self.closing.clone();
        std::thread::spawn(move || {
            serve(
                listener.incoming(),
                |mut stream| {
                    if closing.load(Ordering::Acquire) {
                        let _ = stream.write_all(&[CLOSING]);
                    } else {
                        show(Ack(stream));
                    }
                },
                || std::thread::sleep(Duration::from_millis(100)),
            )
        });
        Ok(())
    }

    /// The window is gone and the app is shutting down: later launches wait for the lock.
    pub fn closing(&self) {
        self.closing.store(true, Ordering::Release);
    }

    /// A handle to [`Guard::closing`] for code inside the event loop (the quit paths), and
    /// to check it before acking a show that was already on its way.
    pub fn closer(&self) -> Closer {
        Closer(self.closing.clone())
    }
}

/// See [`Guard::closer`].
#[derive(Clone)]
pub struct Closer(Arc<AtomicBool>);

impl Closer {
    pub fn close(&self) {
        self.0.store(true, Ordering::Release);
    }
    pub fn is_closing(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    #[test]
    fn an_ack_answers_shown_or_closing() {
        for (send, want) in [(Ack::shown as fn(Ack), SHOWN), (Ack::closing, CLOSING)] {
            let (ours, theirs) = UnixStream::pair().unwrap();
            send(Ack(ours));
            let mut byte = [0];
            (&theirs).read_exact(&mut byte).unwrap();
            assert_eq!(byte[0], want);
        }
    }

    #[test]
    fn a_closer_marks_the_guard_closing() {
        let Ok(Start::First(guard)) = start(&temp_dir(), "closer") else {
            panic!("no first instance")
        };
        let closer = guard.closer();
        assert!(!closer.is_closing());
        closer.close();
        assert!(closer.is_closing() && guard.closing.load(Ordering::Acquire));
    }

    fn temp_dir() -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rgbgui-instance-test-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn first(dir: &Path) -> Guard {
        match start(dir, "t").unwrap() {
            Start::First(guard) => guard,
            Start::Shown => panic!("expected to be the first instance"),
        }
    }

    #[test]
    fn a_second_launch_is_shown_only_once_the_window_came_forward() {
        let dir = temp_dir();
        let guard = first(&dir);
        let (tx, rx) = mpsc::channel();
        guard.on_show(move |ack| tx.send(ack).unwrap()).unwrap();
        let launch = {
            let dir = dir.clone();
            std::thread::spawn(move || start(&dir, "t").map(|s| matches!(s, Start::Shown)))
        };
        // the request is pending until the window has come forward
        let ack = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            !launch.is_finished(),
            "answered before the window came forward"
        );
        ack.shown();
        assert!(launch.join().unwrap().unwrap());
        drop(guard);
        assert!(matches!(start(&dir, "t").unwrap(), Start::First(_)));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_show_that_never_runs_is_not_reported_as_shown() {
        let dir = temp_dir();
        let guard = first(&dir);
        // like an event loop that has stopped: the request is dropped unanswered
        guard.on_show(drop).unwrap();
        let wait = Duration::from_millis(300);
        let e = start_within(&dir, "t", wait)
            .err()
            .expect("must not report Shown");
        assert!(e.to_string().contains("already running"), "{e}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_closing_instance_is_waited_for_and_then_taken_over() {
        let dir = temp_dir();
        let guard = first(&dir);
        let shows = Arc::new(AtomicUsize::new(0));
        let counted = shows.clone();
        guard
            .on_show(move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
            })
            .unwrap();
        guard.closing();
        // still inside finish(): answers "closing", then exits
        let closing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(guard);
        });
        let started = start_within(&dir, "t", Duration::from_secs(5)).unwrap();
        assert!(matches!(started, Start::First(_)), "took over");
        assert_eq!(shows.load(Ordering::SeqCst), 0, "no show while closing");
        closing.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_frozen_instance_is_an_error_not_a_second_instance() {
        let dir = temp_dir();
        // the lock is held by an instance whose socket is bound but never served
        let lock = File::create(dir.join("t.lock")).unwrap();
        lock.lock().unwrap();
        let _deaf = UnixListener::bind(dir.join("t.sock")).unwrap();
        let wait = Duration::from_millis(300);
        let e = start_within(&dir, "t", wait).err().expect("must not start");
        assert!(e.to_string().contains("already running"), "{e}");
        // and with no socket at all
        fs::remove_file(dir.join("t.sock")).unwrap();
        assert!(start_within(&dir, "t", wait).is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stale_socket_from_a_crashed_run_does_not_block_startup() {
        let dir = temp_dir();
        // a bound-then-dropped listener leaves its socket file behind, like a crash
        drop(UnixListener::bind(dir.join("t.sock")).unwrap());
        assert!(dir.join("t.sock").exists());
        let guard = first(&dir);
        guard.on_show(Ack::shown).unwrap();
        assert!(matches!(start(&dir, "t").unwrap(), Start::Shown));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_read_only_lock_file_still_locks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir();
        let path = dir.join("t.lock");
        File::create(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).unwrap();
        let guard = first(&dir);
        guard.on_show(Ack::shown).unwrap();
        assert!(matches!(start(&dir, "t").unwrap(), Start::Shown));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_accept_pauses_before_the_next() {
        let incoming = [
            Err(io::Error::from_raw_os_error(libc::EMFILE)),
            Err(io::Error::from_raw_os_error(libc::EMFILE)),
            Ok(7),
        ];
        let log = std::cell::RefCell::new(Vec::<String>::new());
        serve(
            incoming.into_iter(),
            |s| log.borrow_mut().push(format!("handle {s}")),
            || log.borrow_mut().push("pause".into()),
        );
        assert_eq!(log.into_inner(), ["pause", "pause", "handle 7"]);
    }

    #[test]
    fn an_unopenable_lock_file_reports_both_attempts_and_the_path() {
        let dir = temp_dir();
        let e = match start(&dir.join("missing"), "t") {
            Err(e) => e,
            Ok(_) => panic!("must fail"),
        };
        let text = e.to_string();
        assert!(text.contains("missing/t.lock"), "{text}");
        assert!(text.contains("read-only:"), "{text}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_fallback_runtime_dir_must_be_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = temp_dir();
        let uid = unsafe { libc::getuid() };
        let xdg = Some(OsString::from("/run/user/x"));
        assert_eq!(
            runtime_dir_from(xdg, &base, uid).unwrap(),
            PathBuf::from("/run/user/x")
        );
        // relative XDG_RUNTIME_DIR is ignored; the fallback is created 0700
        let dir = runtime_dir_from(Some("rel".into()), &base, uid).unwrap();
        assert_eq!(dir, base.join(format!("rgbgui-{uid}")));
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        // planted with group/other access: refused
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(runtime_dir_from(None, &base, uid).is_err());
        fs::remove_dir(&dir).unwrap();
        // a link to a private directory: refused too
        let real = base.join("real");
        fs::DirBuilder::new().mode(0o700).create(&real).unwrap();
        std::os::unix::fs::symlink(&real, &dir).unwrap();
        assert!(runtime_dir_from(None, &base, uid).is_err());
        // another user's uid: refused
        fs::remove_file(&dir).unwrap();
        runtime_dir_from(None, &base, uid).unwrap();
        assert!(runtime_dir_from(None, &base, uid + 1).is_err());
        fs::remove_dir_all(base).unwrap();
    }
}
