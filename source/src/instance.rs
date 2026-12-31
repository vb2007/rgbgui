//! One app instance per user, so two workers of one user never drive the same devices at once
//! (#105). Another user's instance isn't noticed.
//!
//! The first instance holds an exclusive lock on `<name>.lock` in the runtime directory and
//! listens on `<name>.sock` beside it. A later launch finds the lock taken and connects: the
//! connection itself is the request to bring the window forward. The running instance answers
//! one byte: `k` once its window was actually brought forward, or `c` once it is closing.
//! On `c`, no answer, or no socket, the launch waits for the lock instead: it takes over when
//! the old instance has gone, and gives up with an error if it never goes. It never starts a
//! second worker while the lock is held.
//!
//! A connection may also carry one request line (#143), `<word>[ <arg>]\n` in ASCII, at most
//! [`MAX_LINE`] bytes, after which the client half-closes; a line without the half-close
//! within [`READ_WAIT`] is refused. Empty (EOF, or nothing within the wait, as from launches
//! before #143) is the show request above. `scene <arg>` asks for a lighting scene: a scene
//! written out, or the name of a saved one (#172). It is answered `s` once queued, `n` for a
//! name with no saved scene behind it, and `r` when the saved scenes can't be read. `apply`
//! asks to restore the saved settings (#82), answered `s` once queued. Anything else is
//! answered `r`.

use crate::scene::SceneArg;
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::net::Shutdown;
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
const QUEUED: u8 = b's';
const REFUSED: u8 = b'r';
/// A scene name with no saved scene behind it.
const UNKNOWN: u8 = b'n';
/// The longest request line, newline included.
pub const MAX_LINE: usize = 64;
/// How long a connection has to send its request line.
pub const READ_WAIT: Duration = Duration::from_millis(500);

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

/// The answer to one request. Dropping it unsent tells the client nothing: a launch then
/// falls back to waiting for the lock, and `send` reports no answer.
pub struct Ack(UnixStream);

impl Ack {
    /// The instance is quitting after all: a launch waits for the lock instead, and `send`
    /// reports that rgbgui is closing.
    pub fn closing(mut self) {
        let _ = self.0.write_all(&[CLOSING]);
    }

    /// The window was brought forward.
    pub fn shown(mut self) {
        let _ = self.0.write_all(&[SHOWN]);
    }

    /// The request was queued (for a scene: sent to the worker, not yet shown).
    pub fn queued(mut self) {
        let _ = self.0.write_all(&[QUEUED]);
    }

    /// The scene name isn't one of the saved scenes.
    pub fn unknown(mut self) {
        let _ = self.0.write_all(&[UNKNOWN]);
    }

    /// The request can't be served (the saved scenes can't be read): `send` says it was refused.
    pub fn refused(mut self) {
        let _ = self.0.write_all(&[REFUSED]);
    }
}

/// What a connection asks for.
pub enum Request {
    /// A later launch: bring the window forward, then [`Ack::shown`].
    Show(Ack),
    /// `rgbgui --scene`: queue the scene, or the saved scene of that name, then
    /// [`Ack::queued`]; [`Ack::unknown`] for a name nothing is saved under, and
    /// [`Ack::refused`] when the saved scenes can't be read.
    Scene(SceneArg, Ack),
    /// `rgbgui --apply`: queue a restore of the saved settings, then [`Ack::queued`].
    Apply(Ack),
}

/// What a request line asks for, before it has its [`Ack`].
#[derive(Debug, PartialEq)]
enum Asked {
    Show,
    Scene(SceneArg),
    Apply,
}

/// One request line, without its newline. The word dispatch for every request.
fn asked(line: &str) -> Option<Asked> {
    let (word, arg) = match line.split_once(' ') {
        Some((word, arg)) => (word, Some(arg)),
        None => (line, None),
    };
    match (word, arg) {
        ("scene", Some(arg)) => crate::scene::parse_arg(arg).ok().map(Asked::Scene),
        ("apply", None) => Some(Asked::Apply),
        _ => None,
    }
}

/// Reads a connection's request: nothing at all is a show, else one line that must parse,
/// followed by the client's half-close. `None` means refused: too long, cut off, not UTF-8,
/// anything after the newline, no half-close within the wait, or not a known request.
fn read_request(stream: &UnixStream) -> Option<Asked> {
    let buf = read_bytes(stream)?;
    if buf.is_empty() {
        // EOF from a newer launch, or the wait out for one from before #143
        return Some(Asked::Show);
    }
    let line = buf.strip_suffix(b"\n")?;
    asked(
        std::str::from_utf8(line)
            .ok()
            .filter(|l| !l.contains('\n'))?,
    )
}

/// What a client sent before its half-close: empty if nothing came within the wait, `None`
/// if more than [`MAX_LINE`] bytes came, or bytes without the half-close.
fn read_bytes(stream: &UnixStream) -> Option<Vec<u8>> {
    let deadline = Instant::now() + READ_WAIT;
    let mut buf = Vec::with_capacity(MAX_LINE + 1);
    // one byte past the cap, so a line that is too long shows as too long
    let mut chunk = [0u8; MAX_LINE + 1];
    let eof = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break false;
        }
        stream.set_read_timeout(Some(left)).ok()?;
        match (&*stream).read(&mut chunk[..MAX_LINE + 1 - buf.len()]) {
            Ok(0) => break true,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                break false;
            }
            Err(_) => return None,
        }
        if buf.len() > MAX_LINE {
            return None;
        }
    };
    (eof || buf.is_empty()).then_some(buf)
}

/// `$XDG_RUNTIME_DIR`, or else `/run/user/<uid>`, or else a private `/tmp/rgbgui-<uid>` directory.
/// A cron job can lack the variable, and has to find the app a desktop session started (#707).
/// shortcut: a launch with XDG_RUNTIME_DIR set to another place and one without get different
/// locks; a login session sets it to `/run/user/<uid>`, so both launches see the same one.
pub fn runtime_dir() -> io::Result<PathBuf> {
    runtime_dir_from(
        std::env::var_os("XDG_RUNTIME_DIR"),
        Path::new("/run/user"),
        Path::new("/tmp"),
        uid(),
    )
}

pub(crate) fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and can't fail.
    unsafe { libc::getuid() }
}

fn runtime_dir_from(
    xdg: Option<OsString>,
    run_user: &Path,
    base: &Path,
    uid: u32,
) -> io::Result<PathBuf> {
    if let Some(dir) = xdg.map(PathBuf::from).filter(|p| p.is_absolute()) {
        return Ok(dir);
    }
    let dir = run_user.join(uid.to_string());
    if is_own(&dir, uid, 0o077).unwrap_or(false) {
        return Ok(dir);
    }
    let dir = base.join(format!("rgbgui-{uid}"));
    match own_dir(&dir, uid, 0o077)? {
        true => Ok(dir),
        false => Err(io::Error::other(format!(
            "{} is not a private directory of this user; set XDG_RUNTIME_DIR",
            dir.display()
        ))),
    }
}

/// Makes `dir`, open to nobody else, unless it is there. /tmp is shared, so `false` for one (or
/// a link) that someone else planted there: not `uid`'s, or with any of the rights in `refused`.
pub(crate) fn own_dir(dir: &Path, uid: u32, refused: u32) -> io::Result<bool> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(at(dir, e)),
        _ => {}
    }
    is_own(dir, uid, refused)
}

fn is_own(dir: &Path, uid: u32, refused: u32) -> io::Result<bool> {
    let meta = fs::symlink_metadata(dir).map_err(|e| at(dir, e))?;
    Ok(meta.is_dir() && meta.uid() == uid && meta.mode() & refused == 0)
}

/// Takes `<name>.lock` in `dir`, or asks the instance that holds it to come forward.
pub fn start(dir: &Path, name: &str) -> io::Result<Start> {
    start_within(dir, name, WAIT)
}

/// Takes the lock if no instance holds it, without asking or waiting: `None` when one does.
/// For `rgbgui --apply` (#82), which asks a running instance by a request line instead.
pub fn try_start(dir: &Path, name: &str) -> io::Result<Option<Guard>> {
    let (lock, path) = open_lock(dir, name)?;
    match lock.try_lock() {
        Ok(()) => listen(lock, dir, name).map(Some),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(at(&path, e)),
    }
}

fn open_lock(dir: &Path, name: &str) -> io::Result<(File, PathBuf)> {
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
    Ok((lock, path))
}

/// With the lock taken: listens on the socket.
fn listen(lock: File, dir: &Path, name: &str) -> io::Result<Guard> {
    let socket = dir.join(format!("{name}.sock"));
    // the lock is ours, so a socket file still here is left from a crashed run
    match fs::remove_file(&socket) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(at(&socket, e)),
        _ => {}
    }
    let listener = UnixListener::bind(&socket).map_err(|e| at(&socket, e))?;
    Ok(Guard {
        _lock: lock,
        listener,
        closing: Arc::default(),
    })
}

fn start_within(dir: &Path, name: &str, wait: Duration) -> io::Result<Start> {
    let (lock, path) = open_lock(dir, name)?;
    let socket = dir.join(format!("{name}.sock"));
    let deadline = Instant::now() + wait;
    let mut told = false;
    loop {
        let why = match lock.try_lock() {
            Ok(()) => return listen(lock, dir, name).map(Start::First),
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
                "already running, but it neither came forward nor exited within {} s \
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
    let stream = UnixStream::connect(socket)?;
    // an empty request: newer instances read EOF and show at once; older ones never read.
    // Not fatal: a closing instance may have answered already.
    let _ = stream.shutdown(Shutdown::Write);
    answer(stream)
}

/// The running instance's one-byte answer. A reset means that it ended with the connection still
/// unanswered, so it counts as closing (#565).
fn answer(mut stream: UnixStream) -> io::Result<u8> {
    stream.set_read_timeout(Some(ACK_TIMEOUT))?;
    let mut answer = [0u8; 1];
    match stream.read_exact(&mut answer) {
        Err(e) if e.kind() == ErrorKind::ConnectionReset => Ok(CLOSING),
        read => read.map(|()| answer[0]),
    }
}

/// Sends one request line (`line`, ending in its newline) to the running instance and waits for
/// it to be queued. Never takes the lock: with no instance running, it says so. The error is a
/// message for the user.
pub fn send(dir: &Path, name: &str, line: &str) -> Result<(), String> {
    let socket = dir.join(format!("{name}.sock"));
    let mut stream = match UnixStream::connect(&socket) {
        Ok(stream) => stream,
        // a socket left by a crash refuses connections
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
            return Err("rgbgui isn't running; start it first".into());
        }
        Err(e) => return Err(format!("couldn't reach rgbgui: {}", at(&socket, e))),
    };
    // A closing instance answers without reading, so the write can fail with its answer
    // already waiting: only the read decides.
    let _ = stream.write_all(line.as_bytes());
    let _ = stream.shutdown(Shutdown::Write);
    match answer(stream) {
        Ok(QUEUED) => Ok(()),
        // an instance from before #143 took it for a show request
        Ok(SHOWN) => Err("the running rgbgui is too old for this; restart it".into()),
        Ok(CLOSING) => Err("rgbgui is closing".into()),
        Ok(REFUSED) => Err(format!("rgbgui refused {:?}", line.trim_end())),
        Ok(UNKNOWN) => {
            let name = line
                .trim_end()
                .strip_prefix("scene ")
                .unwrap_or(line.trim_end());
            Err(format!("rgbgui has no saved scene {name:?}"))
        }
        Ok(other) => Err(format!("rgbgui answered {other:#04x}")),
        // a read that ran into its time limit
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Err(format!(
            "the running rgbgui didn't answer within {} seconds (it may still do it later); quit \
             it, or end it if it hangs, and start it again",
            ACK_TIMEOUT.as_secs()
        )),
        Err(e) => Err(format!("rgbgui didn't answer: {e}")),
    }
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
    /// Calls `handle` for each request: a later launch, or a request line (see the module
    /// docs). Each connection is read on a thread of its own, so a slow client can't hold up
    /// the next launch. Once [`Guard::closing`] was called, clients get the closing answer
    /// instead and `handle` isn't called; a refused line is answered without it.
    pub fn on_request(&self, handle: impl Fn(Request) + Send + Sync + 'static) -> io::Result<()> {
        let listener = self.listener.try_clone()?;
        let closing = self.closing.clone();
        let handle = Arc::new(handle);
        std::thread::spawn(move || {
            serve(
                listener.incoming(),
                |mut stream| {
                    if closing.load(Ordering::Acquire) {
                        let _ = stream.write_all(&[CLOSING]);
                        return;
                    }
                    let handle = handle.clone();
                    let spawned = std::thread::Builder::new()
                        .name("instance request".into())
                        .spawn(move || match read_request(&stream) {
                            Some(Asked::Show) => handle(Request::Show(Ack(stream))),
                            Some(Asked::Scene(scene)) => handle(Request::Scene(scene, Ack(stream))),
                            Some(Asked::Apply) => handle(Request::Apply(Ack(stream))),
                            None => {
                                let _ = (&stream).write_all(&[REFUSED]);
                            }
                        });
                    if let Err(e) = spawned {
                        // unanswered: a launch waits for the lock, `send` reports no answer
                        eprintln!("rgbgui: couldn't read a request: {e}");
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
    use crate::model::Scene;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    #[test]
    fn an_ack_answers_with_its_byte() {
        for (send, want) in [
            (Ack::shown as fn(Ack), SHOWN),
            (Ack::closing, CLOSING),
            (Ack::queued, QUEUED),
            (Ack::unknown, UNKNOWN),
            (Ack::refused, REFUSED),
        ] {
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

    /// A handler for show requests only.
    fn show(f: impl Fn(Ack) + Send + Sync + 'static) -> impl Fn(Request) + Send + Sync + 'static {
        move |request| match request {
            Request::Show(ack) => f(ack),
            Request::Scene(..) | Request::Apply(_) => panic!("a request where a show was expected"),
        }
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
        guard
            .on_request(show(move |ack| tx.send(ack).unwrap()))
            .unwrap();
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
        guard.on_request(drop).unwrap();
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
            .on_request(move |_| {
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
        guard.on_request(show(Ack::shown)).unwrap();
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
        guard.on_request(show(Ack::shown)).unwrap();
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
        let none = base.join("no-run-user");
        let uid = unsafe { libc::getuid() };
        let xdg = Some(OsString::from("/run/user/x"));
        assert_eq!(
            runtime_dir_from(xdg, &none, &base, uid).unwrap(),
            PathBuf::from("/run/user/x")
        );
        // relative XDG_RUNTIME_DIR is ignored; the fallback is created 0700
        let dir = runtime_dir_from(Some("rel".into()), &none, &base, uid).unwrap();
        assert_eq!(dir, base.join(format!("rgbgui-{uid}")));
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        // planted with group/other access: refused
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(runtime_dir_from(None, &none, &base, uid).is_err());
        fs::remove_dir(&dir).unwrap();
        // a link to a private directory: refused too
        let real = base.join("real");
        fs::DirBuilder::new().mode(0o700).create(&real).unwrap();
        std::os::unix::fs::symlink(&real, &dir).unwrap();
        assert!(runtime_dir_from(None, &none, &base, uid).is_err());
        // another user's uid: refused
        fs::remove_file(&dir).unwrap();
        runtime_dir_from(None, &none, &base, uid).unwrap();
        assert!(runtime_dir_from(None, &none, &base, uid + 1).is_err());
        fs::remove_dir_all(base).unwrap();
    }

    /// Without XDG_RUNTIME_DIR (#707): the login session's own directory, if it's surely that.
    #[test]
    fn without_the_variable_the_sessions_directory_is_used() {
        use std::os::unix::fs::PermissionsExt;
        let base = temp_dir();
        let uid = uid();
        let run_user = base.join("run-user");
        let session = run_user.join(uid.to_string());
        let tmp = base.join(format!("rgbgui-{uid}"));
        let found = || runtime_dir_from(None, &run_user, &base, uid).unwrap();
        assert_eq!(found(), tmp, "missing");
        assert!(!session.exists(), "it isn't ours to make");
        fs::create_dir_all(&session).unwrap();
        fs::set_permissions(&session, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(found(), tmp, "open to others");
        fs::set_permissions(&session, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(found(), session);
        let xdg = runtime_dir_from(Some("/run/user/x".into()), &run_user, &base, uid);
        assert_eq!(xdg.unwrap(), PathBuf::from("/run/user/x"));
        let real = base.join("real");
        fs::rename(&session, &real).unwrap();
        std::os::unix::fs::symlink(&real, &session).unwrap();
        assert_eq!(found(), tmp, "a link");
        fs::remove_dir_all(base).unwrap();
    }

    /// Serves `dir` with a handler that queues scenes and reports them on the channel.
    fn scenes(dir: &Path) -> (Guard, mpsc::Receiver<SceneArg>) {
        let guard = first(dir);
        let (tx, rx) = mpsc::channel();
        guard
            .on_request(move |request| match request {
                Request::Scene(scene, ack) => {
                    tx.send(scene).unwrap();
                    ack.queued();
                }
                Request::Show(ack) => ack.shown(),
                Request::Apply(_) => panic!("an apply where a scene was expected"),
            })
            .unwrap();
        (guard, rx)
    }

    /// The one-byte answer. The long wait only ends a hang: on a busy machine, the thread that
    /// answers can be seconds late.
    fn answer(stream: &mut UnixStream) -> u8 {
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        let mut answer = [0u8; 1];
        stream.read_exact(&mut answer).unwrap();
        answer[0]
    }

    /// Writes raw bytes, half-closes, and returns the one-byte answer.
    fn raw(dir: &Path, bytes: &[u8]) -> u8 {
        let mut stream = UnixStream::connect(dir.join("t.sock")).unwrap();
        // a refusal may close the socket before an oversized request is fully written
        let _ = stream.write_all(bytes);
        let _ = stream.shutdown(Shutdown::Write);
        answer(&mut stream)
    }

    #[test]
    fn a_scene_request_is_answered_only_once_queued() {
        let dir = temp_dir();
        let guard = first(&dir);
        let (tx, rx) = mpsc::channel();
        guard
            .on_request(move |request| match request {
                Request::Scene(scene, ack) => tx.send((scene, ack)).unwrap(),
                Request::Show(_) | Request::Apply(_) => panic!("not the scene expected"),
            })
            .unwrap();
        let client = {
            let dir = dir.clone();
            std::thread::spawn(move || send(&dir, "t", "scene static:ff8000\n"))
        };
        let (scene, ack) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(scene, SceneArg::Scene(Scene::Static([255, 128, 0])));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!client.is_finished(), "answered before it was queued");
        ack.queued();
        assert_eq!(client.join().unwrap(), Ok(()));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn malformed_and_oversized_requests_are_refused_and_never_handled() {
        let dir = temp_dir();
        let (_guard, rx) = scenes(&dir);
        let long = [b"scene off".as_slice(), &[b' '; 64 * 1024]].concat();
        // well past the cap; `the_cap_is_exactly_max_line_bytes` pins the boundary
        let padded = format!("scene static:ff0000{}\n", " ".repeat(MAX_LINE));
        for bad in [
            b"scene\n".as_slice(),
            b"scene \n",
            b"scene Off\n",
            b"scene static:ff00\n",
            b"scene static:ff0000 \n",
            b"scene  off\n",
            b"Scene off\n",
            b"apply x\n",
            b"show\n",
            b"\n",
            b"scene off", // no newline
            b"scene off\nscene off\n",
            b"scene off\n\n",
            b"scene \xff\xfe\n",
            b"scene off\0\n",
            &long,
            padded.as_bytes(),
        ] {
            assert_eq!(
                raw(&dir, bad),
                REFUSED,
                "{:?}",
                String::from_utf8_lossy(bad)
            );
        }
        assert!(
            rx.try_recv().is_err(),
            "a refused request reached the handler"
        );
        // still serving
        assert_eq!(raw(&dir, b"scene off\n"), QUEUED);
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            SceneArg::Scene(Scene::Off)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_request_cut_off_mid_line_is_refused_after_the_wait() {
        let dir = temp_dir();
        let (_guard, rx) = scenes(&dir);
        let mut stream = UnixStream::connect(dir.join("t.sock")).unwrap();
        stream.write_all(b"scene of").unwrap();
        // no newline and no half-close: the server gives up after READ_WAIT
        assert_eq!(answer(&mut stream), REFUSED);
        assert!(rx.try_recv().is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_cap_is_exactly_max_line_bytes() {
        let sent = |n: usize| {
            let (ours, mut theirs) = UnixStream::pair().unwrap();
            let line = [vec![b'x'; n - 1], vec![b'\n']].concat();
            theirs.write_all(&line).unwrap();
            theirs.shutdown(Shutdown::Write).unwrap();
            read_bytes(&ours)
        };
        // a line of exactly MAX_LINE bytes is read whole, so only its content can refuse it
        assert_eq!(sent(MAX_LINE).map(|b| b.len()), Some(MAX_LINE));
        assert_eq!(sent(MAX_LINE + 1), None, "one byte past the cap");
        // over the socket both are refused: the first by `asked`, the second by its length
        let dir = temp_dir();
        let (_guard, rx) = scenes(&dir);
        for n in [MAX_LINE, MAX_LINE + 1] {
            let line = format!("scene {}\n", "x".repeat(n - "scene \n".len()));
            assert_eq!(line.len(), n);
            assert_eq!(raw(&dir, line.as_bytes()), REFUSED, "{n} bytes");
        }
        assert!(rx.try_recv().is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_line_must_be_followed_by_the_half_close() {
        let dir = temp_dir();
        let (_guard, rx) = scenes(&dir);
        // a whole line, but the client never half-closes: refused after the wait
        let mut open = UnixStream::connect(dir.join("t.sock")).unwrap();
        open.write_all(b"scene off\n").unwrap();
        assert_eq!(answer(&mut open), REFUSED);
        // a second segment after a pause, then the half-close: refused, not half-read
        let mut later = UnixStream::connect(dir.join("t.sock")).unwrap();
        later.write_all(b"scene off\n").unwrap();
        std::thread::sleep(READ_WAIT / 5);
        // after a longer pause than planned, it's already refused and closed
        let _ = later.write_all(b"scene rainbow\n");
        let _ = later.shutdown(Shutdown::Write);
        assert_eq!(answer(&mut later), REFUSED);
        assert!(
            rx.try_recv().is_err(),
            "a refused request reached the handler"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn launches_old_and_new_are_shown_and_a_slow_client_holds_up_neither() {
        let dir = temp_dir();
        let (_guard, _rx) = scenes(&dir);
        crate::one_of_20_tries(|| {
            // a slow client that sends half a line and stalls
            let mut slow = UnixStream::connect(dir.join("t.sock")).unwrap();
            slow.write_all(b"sce").unwrap();
            // a launch from before #143: connects, never writes or half-closes
            let started = Instant::now();
            let mut old = UnixStream::connect(dir.join("t.sock")).unwrap();
            assert_eq!(answer(&mut old), SHOWN);
            let old = started.elapsed();
            // a new launch half-closes: shown at once, not after READ_WAIT
            let started = Instant::now();
            let shown = ask(&dir.join("t.sock"));
            let new = started.elapsed();
            let quick = old < READ_WAIT * 2 && new < READ_WAIT;
            match shown {
                Ok(SHOWN) if quick => Ok(()),
                _ => Err(format!("old {old:?}, new {new:?}: {shown:?}")),
            }
        });
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn send_reports_each_kind_of_failure() {
        let dir = temp_dir();
        let line = "scene off\n";
        // nothing running: no socket, or one left by a crash
        assert!(send(&dir, "t", line).unwrap_err().contains("isn't running"));
        drop(UnixListener::bind(dir.join("t.sock")).unwrap());
        crate::until_closed(|| send(&dir, "t", line).unwrap_err().contains("isn't running"));
        fs::remove_file(dir.join("t.sock")).unwrap();
        // an instance from before #143 answers any connection by showing its window
        let guard = first(&dir);
        guard
            .on_request(|request| match request {
                Request::Show(ack) | Request::Scene(_, ack) | Request::Apply(ack) => ack.shown(),
            })
            .unwrap();
        assert!(send(&dir, "t", line).unwrap_err().contains("too old"));
        // refused, closing, and no answer
        drop(guard);
        let (guard, _rx) = scenes(&dir);
        assert!(
            send(&dir, "t", "scene Off\n")
                .unwrap_err()
                .contains("refused")
        );
        guard.closing();
        assert!(send(&dir, "t", line).unwrap_err().contains("closing"));
        drop(guard);
        let guard = first(&dir);
        guard.on_request(drop).unwrap();
        assert!(send(&dir, "t", line).unwrap_err().contains("didn't answer"));
        drop(guard);
        // one that hangs: in words, without the system's own (#885)
        let _ = fs::remove_file(dir.join("t.sock"));
        let hangs = UnixListener::bind(dir.join("t.sock")).unwrap();
        let e = send(&dir, "t", line).unwrap_err();
        assert!(
            e.contains("within 2 seconds") && !e.contains("os error"),
            "{e}"
        );
        drop(hangs);
        // a socket this user may not open
        use std::os::unix::fs::PermissionsExt;
        let socket = dir.join("t.sock");
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o000)).unwrap();
        // root ignores the mode; nothing to check there
        if unsafe { libc::geteuid() } != 0 {
            let e = send(&dir, "t", line).unwrap_err();
            assert!(e.contains("couldn't reach") && e.contains("t.sock"), "{e}");
        }
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        // an answer that means nothing to this client
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"x").unwrap();
        });
        let e = send(&dir, "t", line).unwrap_err();
        assert!(e.contains("answered 0x78"), "{e}");
        server.join().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    /// #565: a connection the ending instance never took is reset by the kernel.
    #[test]
    fn a_request_the_ending_instance_never_took_is_reported_as_closing() {
        let dir = temp_dir();
        let sent = |ask: fn(&Path) -> Result<u8, String>| {
            let guard = first(&dir); // takes no connections
            let client = std::thread::spawn({
                let dir = dir.clone();
                move || ask(&dir)
            });
            let mut waiting = libc::pollfd {
                fd: std::os::fd::AsRawFd::as_raw_fd(&guard.listener),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd, whose listener outlives the call.
            assert_eq!(unsafe { libc::poll(&mut waiting, 1, 10_000) }, 1);
            drop(guard);
            client.join().unwrap()
        };
        assert_eq!(
            sent(|dir| send(dir, "t", "scene off\n").map(|()| QUEUED)),
            Err("rgbgui is closing".into())
        );
        assert_eq!(
            sent(|dir| ask(&dir.join("t.sock")).map_err(|e| e.to_string())),
            Ok(CLOSING)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_unknown_scene_name_is_reported_by_name() {
        let dir = temp_dir();
        let guard = first(&dir);
        guard
            .on_request(|request| match request {
                Request::Scene(SceneArg::Name(_), ack) => ack.unknown(),
                Request::Scene(_, ack) => ack.queued(),
                Request::Show(ack) => ack.shown(),
                Request::Apply(_) => panic!("an apply where a scene was expected"),
            })
            .unwrap();
        assert_eq!(
            send(&dir, "t", "scene evening\n"),
            Err("rgbgui has no saved scene \"evening\"".into())
        );
        assert_eq!(send(&dir, "t", "scene off\n"), Ok(()));
        drop(guard);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn requests_are_dispatched_by_word() {
        let scene = |s| Some(Asked::Scene(SceneArg::Scene(s)));
        assert_eq!(asked("scene off"), scene(Scene::Off));
        assert_eq!(asked("scene rainbow"), scene(Scene::Rainbow));
        assert_eq!(
            asked("scene evening"),
            Some(Asked::Scene(SceneArg::Name("evening".into())))
        );
        for bad in [
            "",
            "scene",
            "scene ",
            "off",
            "scene off extra",
            "apply x",
            "SCENE off",
            "scene Evening",
            "scene a:b",
            "scene -x",
            "apply ",
            "APPLY",
        ] {
            assert_eq!(asked(bad), None, "{bad:?}");
        }
        assert_eq!(asked("apply"), Some(Asked::Apply));
    }

    #[test]
    fn an_apply_request_is_answered_once_queued() {
        let dir = temp_dir();
        let guard = first(&dir);
        let (tx, rx) = mpsc::channel();
        guard
            .on_request(move |request| match request {
                Request::Apply(ack) => {
                    tx.send(()).unwrap();
                    ack.queued();
                }
                _ => panic!("not the apply expected"),
            })
            .unwrap();
        assert_eq!(send(&dir, "t", "apply\n"), Ok(()));
        assert_eq!(rx.try_recv(), Ok(()));
        drop(guard);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn try_start_takes_a_free_lock_and_never_asks_a_running_instance() {
        let dir = temp_dir();
        let guard = try_start(&dir, "t").unwrap().expect("free");
        // a show would come to this handler: none may
        let asked = Arc::new(AtomicBool::new(false));
        let flag = asked.clone();
        guard
            .on_request(move |_| flag.store(true, Ordering::Release))
            .unwrap();
        assert!(try_start(&dir, "t").unwrap().is_none(), "held");
        std::thread::sleep(READ_WAIT);
        assert!(
            !asked.load(Ordering::Acquire),
            "try_start asked the running instance"
        );
        drop(guard);
        crate::until_closed(|| try_start(&dir, "t").unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }
}
