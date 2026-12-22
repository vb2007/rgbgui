//! `rgbgui-fand`: the root fan helper (#186). See `rgbgui::fand` and
//! `packaging/rgbgui-fand.service`.
//!
//! ```text
//! rgbgui-fand                 serve the socket systemd passes in (LISTEN_FDS)
//! rgbgui-fand --socket PATH   serve PATH instead (development)
//! rgbgui-fand --restore       hand back every fan in the state file, then exit
//! ```
//! Also `--state PATH`, `--conf PATH` and `--hwmon DIR` (fake trees in development).
//!
//! A panic unwinds through `Helper`'s Drop, which hands the fans back: never build this
//! with `panic = "abort"`.

use rgbgui::fand::hwmon::Hwmon;
use rgbgui::fand::{Backend, Helper, restore_file};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const STATE: &str = "/run/rgbgui-fand/state";
const CONF: &str = "/etc/rgbgui/fans.conf";
const HWMON: &str = "/sys/class/hwmon";
/// Programs that write fans themselves: one talker per fan (§3.5).
const OTHERS: [&str; 3] = ["fancontrol", "coolercontrold", "rgbgui-fand"];

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn main() {
    if let Err(e) = run() {
        eprintln!("rgbgui-fand: {e}");
        std::process::exit(1);
    }
}

fn arg(args: &[String], name: &str) -> Option<PathBuf> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1).map(PathBuf::from)
}

fn backends(hwmon: &Path) -> Vec<Box<dyn Backend>> {
    // headers stay off until the user decides on it87 (#75 §1); temperatures only.
    // shortcut: no GPU backend until the shared NVML loader and its write calls are reviewed
    vec![Box::new(Hwmon::new(hwmon, false))]
}

fn run() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let state = arg(&args, "--state").unwrap_or_else(|| STATE.into());
    let conf = arg(&args, "--conf").unwrap_or_else(|| CONF.into());
    let hwmon = arg(&args, "--hwmon").unwrap_or_else(|| HWMON.into());
    if args.iter().any(|a| a == "--restore") {
        // never gated on other instances: this is what runs after one was killed
        let failed = restore_file(&mut backends(&hwmon), &state)?;
        for f in &failed {
            eprintln!("rgbgui-fand --restore: {f}");
        }
        return match failed.is_empty() {
            true => Ok(()),
            false => Err(io::Error::other("some fans could not be restored")),
        };
    }
    let others = other_talkers();
    if !others.is_empty() {
        return Err(io::Error::other(format!(
            "refusing to start: {} running",
            others.join(", ")
        )));
    }
    let listener = listener(&args)?;
    listener.set_nonblocking(true)?;
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: a valid handler that only stores to an atomic; sigaction is zero-initialised.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
    }
    let mut helper = Helper::start(backends(&hwmon), &state, &conf);
    notify("READY=1");
    let start = Instant::now();
    let mut next = 0.0;
    while !STOP.load(Ordering::SeqCst) {
        let now = start.elapsed().as_secs_f64();
        if now >= next {
            helper.tick(now);
            for line in helper.take_log() {
                eprintln!("{line}");
            }
            // only after a whole loop: a hung helper misses it and the watchdog kills it
            notify("WATCHDOG=1");
            next += 1.0;
            if next < now {
                next = now + 1.0; // a long stall: don't burst to catch up
            }
        }
        let wait = ((next - start.elapsed().as_secs_f64()).max(0.0) * 1000.0) as i32;
        if readable(&listener, wait.min(1000)) {
            // clients never hold up a due tick: the rest wait in the backlog
            while start.elapsed().as_secs_f64() < next
                && let Ok((stream, _)) = listener.accept()
            {
                if let Err(e) = serve(&mut helper, stream) {
                    eprintln!("client: {e}");
                }
            }
        }
    }
    // Drop hands the fans back
    drop(helper);
    Ok(())
}

/// The socket systemd passed in (fd 3), or `--socket PATH`.
fn listener(args: &[String]) -> io::Result<UnixListener> {
    let ours = std::env::var("LISTEN_PID").ok() == Some(std::process::id().to_string());
    if ours && std::env::var("LISTEN_FDS").ok().as_deref() == Some("1") {
        // SAFETY: systemd passes the listening socket as fd 3 (SD_LISTEN_FDS_START).
        return Ok(unsafe { UnixListener::from_raw_fd(3) });
    }
    let path = arg(args, "--socket").ok_or_else(|| {
        io::Error::other("no socket: run from rgbgui-fand.socket, or pass --socket PATH")
    })?;
    let _ = std::fs::remove_file(&path);
    UnixListener::bind(&path)
}

fn readable(listener: &UnixListener, ms: i32) -> bool {
    let mut pfd = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut pfd, 1, ms) > 0 }
}

/// One request line, one reply line. A slow or silent client gets 200 ms.
fn serve(helper: &mut Helper, stream: UnixStream) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_millis(200)))?;
    stream.set_write_timeout(Some(Duration::from_millis(200)))?;
    let mut line = String::new();
    BufReader::new((&stream).take(64 * 1024)).read_line(&mut line)?;
    let reply = helper.handle(line.trim());
    (&stream).write_all(format!("{reply}\n").as_bytes())
}

/// `sd_notify`: a datagram to `$NOTIFY_SOCKET`, a path or an abstract name (`@…`).
fn notify(msg: &str) {
    let Ok(path) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    let Ok(sock) = UnixDatagram::unbound() else {
        return;
    };
    let _ = match path.strip_prefix('@') {
        Some(name) => {
            use std::os::linux::net::SocketAddrExt;
            std::os::unix::net::SocketAddr::from_abstract_name(name)
                .and_then(|a| sock.send_to_addr(msg.as_bytes(), &a))
        }
        None => sock.send_to(msg.as_bytes(), path),
    };
}

/// Running programs that write fans, this process left out.
fn other_talkers() -> Vec<String> {
    let me = std::process::id();
    let mut found: Vec<String> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
                .is_some_and(|p| p != me)
        })
        .filter_map(|e| std::fs::read_to_string(e.path().join("comm")).ok())
        .map(|c| c.trim().to_string())
        .filter(|c| OTHERS.contains(&c.as_str()))
        .collect();
    found.sort();
    found.dedup();
    found
}
