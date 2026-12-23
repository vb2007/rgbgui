//! The app's side of rgbgui-fand's socket (#260): one JSON request line, one reply line.

use serde_json::Value as Json;
use std::io::{self, Read, Write};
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
/// The longest reply taken, as the helper caps a request (`REQUEST_MAX`).
const REPLY_MAX: usize = 64 * 1024;

/// One request, one reply line: the helper serves one request per connection. A helper that
/// doesn't answer within 3 s gives `TimedOut`; one that refuses gives its own words.
pub fn request(socket: &Path, req: &Json) -> io::Result<Json> {
    exchange(socket, req, DEADLINE)
}

pub(crate) fn exchange(socket: &Path, req: &Json, deadline: Duration) -> io::Result<Json> {
    let end = Instant::now() + deadline;
    let left = || {
        let left = end.saturating_duration_since(Instant::now());
        // a zero timeout means "none": an expired deadline still waits only a millisecond
        Some(left.max(Duration::from_millis(1)))
    };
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
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(left())?;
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
        stream.set_read_timeout(left())?;
        match stream.read(&mut buf).map_err(timed_out)? {
            0 => break,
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
