//! One app instance per user, so two workers never drive the same devices at once (#105).
//!
//! The first instance holds an exclusive lock on `<name>.lock` in the runtime directory and
//! listens on `<name>.sock` beside it. A later launch finds the lock taken, asks the first
//! instance to show its window through the socket, and exits without touching any device.

use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// `$XDG_RUNTIME_DIR`, or else a private `rgbgui-<uid>` directory in the temp dir.
pub fn runtime_dir() -> io::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        return Ok(dir);
    }
    // SAFETY: getuid has no preconditions and can't fail.
    let uid = unsafe { libc::getuid() };
    let dir = std::env::temp_dir().join(format!("rgbgui-{uid}"));
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    // the temp dir is shared: refuse a directory (or link) someone else planted there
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
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{name}.lock")))?;
    let socket = dir.join(format!("{name}.sock"));
    match lock.try_lock() {
        Ok(()) => {
            // the lock is ours, so a socket file still here is left over from a crashed run
            match fs::remove_file(&socket) {
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            let listener = UnixListener::bind(&socket)?;
            Ok(Start::First(Guard {
                _lock: lock,
                listener,
            }))
        }
        Err(TryLockError::WouldBlock) => {
            ask_to_show(&socket)?;
            Ok(Start::Shown)
        }
        Err(TryLockError::Error(e)) => Err(e),
    }
}

fn ask_to_show(socket: &Path) -> io::Result<()> {
    // the first instance binds its socket just after taking the lock: give it a moment
    let mut last = io::Error::from(ErrorKind::NotFound);
    for _ in 0..10 {
        match UnixStream::connect(socket) {
            Ok(mut stream) => return stream.write_all(b"show\n"),
            Err(e) => last = e,
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(io::Error::other(format!(
        "rgbgui is already running, but it didn't answer on {}: {last}",
        socket.display()
    )))
}

impl Guard {
    /// Calls `show` (on a thread of its own) each time a later launch asks for the window.
    pub fn on_show(&self, show: impl Fn() + Send + 'static) -> io::Result<()> {
        let listener = self.listener.try_clone()?;
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stream.is_ok() {
                    show();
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
        guard.on_show(move || tx.send(()).unwrap()).unwrap();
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
        guard.on_show(move || tx.send(()).unwrap()).unwrap();
        assert!(matches!(start(&dir, "t").unwrap(), Start::Shown));
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn no_answer_is_an_error_not_a_second_instance() {
        let dir = temp_dir();
        // the lock is held by a process that never listens
        let lock = File::create(dir.join("t.lock")).unwrap();
        lock.lock().unwrap();
        let e = start(&dir, "t").err().expect("must not start");
        assert!(e.to_string().contains("already running"), "{e}");
        fs::remove_dir_all(dir).unwrap();
    }
}
