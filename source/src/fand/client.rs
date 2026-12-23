//! The app's side of rgbgui-fand's socket (#260): one JSON request line, one reply line.

use serde_json::Value as Json;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The helper's socket (`rgbgui-fand.socket`); `RGBGUI_FAND_SOCKET` points at a helper run
/// by hand with `--socket PATH`.
pub fn socket() -> PathBuf {
    std::env::var_os("RGBGUI_FAND_SOCKET")
        .map_or_else(|| "/run/rgbgui-fand.sock".into(), PathBuf::from)
}

/// One request, one reply line: the helper serves one request per connection. It answers
/// between its 1 s ticks, so a reply can take about a second.
pub fn request(socket: &Path, req: &Json) -> io::Result<Json> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    stream.write_all(format!("{req}\n").as_bytes())?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let reply: Json = serde_json::from_str(&line).map_err(io::Error::other)?;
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
