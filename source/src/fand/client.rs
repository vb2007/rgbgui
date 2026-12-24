//! The app's side of rgbgui-fand's socket (#260): one JSON request line, one reply line.

use serde_json::Value as Json;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The helper's socket (`rgbgui-fand.socket`); `RGBGUI_FAND_SOCKET` points at a helper run
/// by hand with `--socket PATH`.
pub fn socket() -> PathBuf {
    std::env::var_os("RGBGUI_FAND_SOCKET")
        .map_or_else(|| "/run/rgbgui-fand.sock".into(), PathBuf::from)
}

/// The whole exchange: the helper answers between its 1 s ticks.
const DEADLINE: Duration = Duration::from_secs(3);
/// The shortest wait set on the socket: zero would mean no timeout at all.
const MIN_WAIT: Duration = Duration::from_millis(1);
/// The longest reply taken, as the helper caps a request (`REQUEST_MAX`).
const REPLY_MAX: usize = 64 * 1024;

/// One request, one reply line: the helper serves one request per connection. A helper that
/// doesn't answer within 3 s gives `TimedOut`; one that refuses gives its own words.
pub fn request(socket: &Path, req: &Json) -> io::Result<Json> {
    exchange(socket, req, DEADLINE)
}

pub(crate) fn exchange(socket: &Path, req: &Json, deadline: Duration) -> io::Result<Json> {
    let end = Instant::now() + deadline;
    // a zero timeout means "none": an expired deadline still waits only a millisecond
    let left = || end.saturating_duration_since(Instant::now()).max(MIN_WAIT);
    let timed_out = |e: io::Error| match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "the fan helper didn't answer within {} s (a change may still apply)",
                deadline.as_secs_f32()
            ),
        ),
        _ => e,
    };
    let mut stream = connect(socket, left()).map_err(timed_out)?;
    stream.set_write_timeout(Some(left()))?;
    stream
        .write_all(format!("{req}\n").as_bytes())
        .map_err(timed_out)?;
    let mut line = Vec::new();
    let mut buf = [0u8; 4096];
    while !line.contains(&b'\n') {
        if Instant::now() >= end {
            return Err(timed_out(io::ErrorKind::TimedOut.into()));
        }
        if line.len() > REPLY_MAX {
            return Err(io::Error::other("the fan helper's reply is too long"));
        }
        stream.set_read_timeout(Some(left()))?;
        match stream.read(&mut buf).map_err(timed_out)? {
            // it ended or gave up on us: whatever came is no whole reply
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => line.extend_from_slice(&buf[..n]),
        }
    }
    let reply: Json = serde_json::from_slice(line.split(|&b| b == b'\n').next().unwrap_or(&[]))
        .map_err(|e| io::Error::other(format!("the fan helper's reply isn't JSON: {e}")))?;
    if reply["ok"] == true {
        Ok(reply["result"].clone())
    } else {
        Err(io::Error::other(
            reply["error"]
                .as_str()
                .unwrap_or("the fan helper refused")
                .to_string(),
        ))
    }
}

/// `path` as a Unix socket address.
pub(crate) fn address(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    // SAFETY: sockaddr_un is plain data; all zeroes is a valid, empty address.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() {
        // a leading NUL would name an abstract socket instead
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no socket path",
        ));
    }
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "socket path too long",
        ));
    }
    for (d, &b) in addr.sun_path.iter_mut().zip(bytes) {
        *d = b as libc::c_char;
    }
    let len = std::mem::size_of::<libc::sa_family_t>() + bytes.len() + 1;
    Ok((addr, len as libc::socklen_t))
}

/// A stream socket, closed when dropped.
pub(crate) fn unix_socket() -> io::Result<OwnedFd> {
    // SAFETY: socket(2) has no memory preconditions; the fd is owned at once.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a fresh descriptor nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// A socket timeout of at least `MIN_WAIT`: {0, 0}, from zero or a sub-microsecond rest,
/// would mean wait for ever.
fn timeval(timeout: Duration) -> libc::timeval {
    let t = timeout.max(MIN_WAIT);
    libc::timeval {
        tv_sec: t.as_secs() as libc::time_t,
        tv_usec: t.subsec_micros() as libc::suseconds_t,
    }
}

/// `UnixStream::connect` with a timeout, which std lacks: a helper that hangs without
/// accepting fills its queue, and a plain connect would then block the device worker for good.
/// Linux gives up after SO_SNDTIMEO with EAGAIN.
fn connect(path: &Path, timeout: Duration) -> io::Result<UnixStream> {
    let (addr, len) = address(path)?;
    let fd = unix_socket()?;
    let tv = timeval(timeout);
    // SAFETY: tv outlives the call, and its size is passed with it.
    let r = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&raw const tv).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: addr outlives the call, and len is its filled length.
    let r = unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast(), len) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(UnixStream::from(fd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_socket_timeout_is_never_zero_and_an_empty_path_is_refused() {
        for d in [Duration::ZERO, Duration::from_nanos(999)] {
            let tv = timeval(d);
            assert_eq!((tv.tv_sec, tv.tv_usec), (0, 1000), "{d:?}");
        }
        let tv = timeval(Duration::from_millis(2500));
        assert_eq!((tv.tv_sec, tv.tv_usec), (2, 500_000));
        let e = address(Path::new("")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        let e = request(Path::new(""), &serde_json::json!({"cmd": "status"})).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    }

    /// A helper that hung without accepting: a listening socket whose queue is full.
    #[test]
    fn a_full_queue_runs_into_the_deadline_instead_of_blocking_connect() {
        let dir = std::env::temp_dir().join(format!("rgbgui-fand-q-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sock");
        let listener = unix_socket().unwrap();
        let (addr, len) = address(&path).unwrap();
        // SAFETY: addr outlives the calls, and len is its filled length.
        unsafe {
            assert_eq!(
                libc::bind(listener.as_raw_fd(), (&raw const addr).cast(), len),
                0
            );
            assert_eq!(libc::listen(listener.as_raw_fd(), 0), 0); // a queue of one
        }
        // fill the queue: the next connect would wait for an accept that never comes
        let mut queued = Vec::new();
        let full = (0..64).any(|_| match connect(&path, Duration::from_millis(50)) {
            Ok(s) => {
                queued.push(s);
                false
            }
            Err(e) => e.kind() == io::ErrorKind::WouldBlock,
        });
        assert!(full, "the queue never filled ({} queued)", queued.len());
        let start = Instant::now();
        let e = exchange(
            &path,
            &serde_json::json!({"cmd": "status"}),
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
