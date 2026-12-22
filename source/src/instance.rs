//! One app instance per user, so two workers never drive the same devices at once (#105).
//!
//! The first instance holds an exclusive lock on `<name>.lock` in the runtime directory and
//! listens on `<name>.sock` beside it. A later launch finds the lock taken, asks the first
//! instance to show its window through the socket, and exits without touching any device.

use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a later launch keeps trying while the running instance doesn't answer. Longer than
/// the 15 s a closing instance may spend in `Connection::finish` before it releases the lock.
const WAIT: Duration = Duration::from_secs(17);
/// How long a running instance has to acknowledge a show request.
const ACK_TIMEOUT: Duration = Duration::from_secs(2);

/// Held by the first instance: the lock is released when it drops (or the process dies).
pub struct Guard {
    _lock: File,
    listener: UnixListener,
}

pub enum Start {
    /// No other instance: run, and keep the guard until the worker has finished.
    First(Guard),
    /// Another instance runs and was asked to show its window: exit.
    Shown,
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
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    // /tmp is shared: refuse a directory (or link) someone else planted there
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "{} is not a private directory of this user; set XDG_RUNTIME_DIR",
            dir.display()
        )));
    }
    Ok(dir)
}

/// Takes `<name>.lock` in `dir`, or asks the instance that holds it to show its window.
pub fn start(dir: &Path, name: &str) -> io::Result<Start> {
    start_within(dir, name, WAIT)
}

/// While the lock is held but nobody acknowledges (starting up, closing, or hung), keeps
/// retrying for `wait`, then gives up with an error: never a second instance.
fn start_within(dir: &Path, name: &str, wait: Duration) -> io::Result<Start> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{name}.lock")))?;
    let socket = dir.join(format!("{name}.sock"));
    let deadline = Instant::now() + wait;
    loop {
        let why = match lock.try_lock() {
            Ok(()) => {
                // the lock is ours, so a socket file still here is left from a crashed run
                match fs::remove_file(&socket) {
                    Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
                let listener = UnixListener::bind(&socket)?;
                return Ok(Start::First(Guard {
                    _lock: lock,
                    listener,
                }));
            }
            Err(TryLockError::WouldBlock) => match ask_to_show(&socket) {
                Ok(()) => return Ok(Start::Shown),
                Err(e) => e,
            },
            Err(TryLockError::Error(e)) => return Err(e),
        };
        if Instant::now() >= deadline {
            return Err(io::Error::other(format!(
                "rgbgui is already running, but it didn't answer on {}: {why}",
                socket.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Ok only once the running instance acknowledged: a bound socket accepts a connection even
/// when nobody serves it.
fn ask_to_show(socket: &Path) -> io::Result<()> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(ACK_TIMEOUT))?;
    stream.write_all(b"show\n")?;
    let mut ack = [0u8; 1];
    stream.read_exact(&mut ack)?;
    Ok(())
}

impl Guard {
    /// Calls `show` (on a thread of its own) each time a later launch asks for the window.
    /// `show` returns whether the request was handed on; only then does the launch get its ack.
    pub fn on_show(&self, show: impl Fn() -> bool + Send + 'static) -> io::Result<()> {
        let listener = self.listener.try_clone()?;
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                if show() {
                    let _ = stream.write_all(b"k");
                }
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    fn temp_dir() -> PathBuf {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rgbgui-instance-test-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_held_lock_refuses_a_second_guard_and_shows_the_first() {
        let dir = temp_dir();
        let Start::First(guard) = start(&dir, "t").unwrap() else {
            panic!("first start must get the guard")
        };
        let (tx, rx) = mpsc::channel();
        guard.on_show(move || tx.send(()).is_ok()).unwrap();
        assert!(matches!(start(&dir, "t").unwrap(), Start::Shown));
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the first instance was asked to show");
        // another name (a mock run) doesn't clash
        assert!(matches!(start(&dir, "t-mock").unwrap(), Start::First(_)));
        drop(guard);
        assert!(
            matches!(start(&dir, "t").unwrap(), Start::First(_)),
            "the lock goes with the guard"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_stale_socket_from_a_crashed_run_does_not_block_startup() {
        let dir = temp_dir();
        // a bound-then-dropped listener leaves its socket file behind, like a crash
        drop(UnixListener::bind(dir.join("t.sock")).unwrap());
        assert!(dir.join("t.sock").exists());
        let Start::First(guard) = start(&dir, "t").unwrap() else {
            panic!("a stale socket must not count as a running instance")
        };
        let (tx, rx) = mpsc::channel();
        guard.on_show(move || tx.send(()).is_ok()).unwrap();
        assert!(matches!(start(&dir, "t").unwrap(), Start::Shown));
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn no_answer_is_an_error_not_a_second_instance() {
        let dir = temp_dir();
        // the lock is held by an instance whose socket is bound but never served (hung)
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
    fn a_closing_instance_hands_over_once_it_releases_the_lock() {
        let dir = temp_dir();
        let lock = File::create(dir.join("t.lock")).unwrap();
        lock.lock().unwrap();
        // still inside finish(): holds the lock without answering, then exits
        let closing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(lock);
        });
        let started = start_within(&dir, "t", Duration::from_secs(5)).unwrap();
        assert!(matches!(started, Start::First(_)));
        closing.join().unwrap();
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
