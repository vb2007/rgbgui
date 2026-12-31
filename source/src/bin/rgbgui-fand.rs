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

#[cfg(not(test))]
#[macro_use(eprintln)] // the one that can't panic (#408)
extern crate rgbgui;

use rgbgui::devices::fans::NVIDIA_GPUS;
use rgbgui::fand::gpu::{Nvidia, NvmlGpu};
use rgbgui::fand::hwmon::Hwmon;
use rgbgui::fand::{Backend, Helper, other_talkers, restore_file};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const STATE: &str = "/run/rgbgui-fand/state";
const CONF: &str = "/etc/rgbgui/fans.conf";
const HWMON: &str = "/sys/class/hwmon";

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

/// GPU fans through NVML (#195); an error while the NVIDIA driver isn't up.
fn gpu() -> io::Result<Box<dyn Backend>> {
    Ok(Box::new(Nvidia::new(NvmlGpu::load()?)))
}

/// `threaded`: temperatures on reader threads, for the running helper. `--restore` needs no
/// temperatures and must exit promptly, so it reads nothing in the background.
/// Also why there is no GPU backend, if there is none.
fn backends(hwmon: &Path, threaded: bool) -> (Vec<Box<dyn Backend>>, Option<String>) {
    // headers stay off until the user decides on it87 (#75 §1); temperatures only
    let hwmon = match threaded {
        true => Hwmon::threaded(hwmon, false),
        false => Hwmon::new(hwmon, false),
    };
    let mut b: Vec<Box<dyn Backend>> = vec![Box::new(hwmon)];
    // --restore needs the GPU too, to hand its fans back
    let no_gpu = match gpu() {
        Ok(gpu) => {
            b.push(gpu);
            None
        }
        Err(e) => {
            eprintln!("rgbgui-fand: no GPU fans: {e}");
            Some(e.to_string())
        }
    };
    (b, no_gpu)
}

fn run() -> io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let state = arg(&args, "--state").unwrap_or_else(|| STATE.into());
    let conf = arg(&args, "--conf").unwrap_or_else(|| CONF.into());
    let hwmon = arg(&args, "--hwmon").unwrap_or_else(|| HWMON.into());
    if args.iter().any(|a| a == "--restore") {
        // never gated on other instances: this is what runs after one was killed
        if !state.exists() {
            return Ok(()); // nothing was ever saved: no need to load NVML at all
        }
        let failed = restore_file(&mut backends(&hwmon, false).0, &state)?;
        for f in &failed {
            eprintln!("rgbgui-fand --restore: {f}");
        }
        return match failed.is_empty() {
            true => Ok(()),
            false => Err(io::Error::other("some fans could not be restored")),
        };
    }
    let (others, unsure) = other_talkers(Path::new("/proc"));
    for line in unsure {
        eprintln!("rgbgui-fand: {line}");
    }
    if !others.is_empty() {
        return Err(io::Error::other(format!(
            "refusing to start: {} running",
            others.join(", ")
        )));
    }
    let listener = listener(&args)?;
    listener.set_nonblocking(true)?;
    refuse_descriptors(&listener);
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: a valid handler that only stores to an atomic; sigaction is zero-initialised.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(sig, &action, std::ptr::null_mut());
        }
    }
    let (backends, no_gpu) = backends(&hwmon, true);
    let mut helper = Helper::start(backends, &state, &conf);
    if let Some(mut last) = no_gpu {
        helper.add_when_ready(move || {
            // without the driver's list of GPUs NVML can't start: don't even load it
            if !Path::new(NVIDIA_GPUS).exists() {
                return None;
            }
            // shortcut: NVML loads on the control loop, move it to a thread before motherboard
            // headers are enabled (it would hold up their failsafe)
            notify("WATCHDOG=1"); // the load gets the whole 5 s, and so does the rest of the tick
            let loaded = gpu();
            notify("WATCHDOG=1");
            match loaded {
                Ok(gpu) => {
                    eprintln!("rgbgui-fand: the NVIDIA driver is up now: GPU fans added");
                    Some(gpu)
                }
                Err(e) => {
                    // tried every 10 s: log a failure once, not each time
                    let e = e.to_string();
                    if e != last {
                        eprintln!("rgbgui-fand: still no GPU fans: {e}");
                        last = e;
                    }
                    None
                }
            }
        });
    }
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

/// Clients can't pass open files with a request (#409): the helper would have to close them, on
/// the loop that watches the temperatures, and closing the wrong one takes seconds to minutes.
/// shortcut: before Linux 6.16 there is no such option, and they still can; since then,
/// those can that connected before the helper's first start. A thread for the clients would close
/// both gaps.
fn refuse_descriptors(listener: &UnixListener) {
    const SO_PASSRIGHTS: libc::c_int = 83; // asm-generic/socket.h; not in the libc crate yet
    let off: libc::c_int = 0;
    // SAFETY: `off` outlives the call, and its size is passed with it.
    unsafe {
        libc::setsockopt(
            listener.as_raw_fd(),
            libc::SOL_SOCKET,
            SO_PASSRIGHTS,
            (&raw const off).cast(),
            std::mem::size_of_val(&off) as libc::socklen_t,
        );
    }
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

/// One request line, one reply line, all within one 200 ms deadline: a client that trickles
/// bytes can't hold up the loop any longer than a silent one.
fn serve(helper: &mut Helper, stream: UnixStream) -> io::Result<()> {
    let deadline = Instant::now() + REQUEST_TIME;
    let line = read_request(&stream, deadline)?;
    let reply = helper.handle(line.trim());
    let left = deadline.saturating_duration_since(Instant::now());
    // a timeout of zero means "none": give the reply at least a millisecond
    stream.set_write_timeout(Some(left.max(Duration::from_millis(1))))?;
    (&stream).write_all(format!("{reply}\n").as_bytes())
}

const REQUEST_TIME: Duration = Duration::from_millis(200);
const REQUEST_MAX: usize = 64 * 1024;

/// The first line (up to `REQUEST_MAX` bytes), or an error once `deadline` passes.
fn read_request(stream: &UnixStream, deadline: Instant) -> io::Result<String> {
    stream.set_nonblocking(false)?;
    let mut line = Vec::new();
    let mut buf = [0u8; 4096];
    while !line.contains(&b'\n') && line.len() < REQUEST_MAX {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "request took over 200 ms",
            ));
        }
        stream.set_read_timeout(Some(left))?;
        match (&*stream).read(&mut buf) {
            Ok(0) => break,
            Ok(n) => line.extend_from_slice(&buf[..n]),
            // a read that ran into the deadline: Linux reports SO_RCVTIMEO as EAGAIN
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "request took over 200 ms",
                ));
            }
            Err(e) => return Err(e),
        }
    }
    line.truncate(REQUEST_MAX);
    let text = String::from_utf8_lossy(&line);
    Ok(text.lines().next().unwrap_or_default().to_string())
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

#[cfg(test)]
mod tests {
    use super::*;

    /// One byte every 50 ms, never a newline: dropped at the deadline, not when it stops.
    #[test]
    fn a_trickling_client_gets_one_deadline_for_the_whole_request() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            for _ in 0..40 {
                if (&theirs).write_all(b"{").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let start = Instant::now();
        let r = read_request(&ours, start + REQUEST_TIME);
        let took = start.elapsed();
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::TimedOut);
        // dropped at the deadline, long before the client would have finished (40 × 50 ms)
        assert!(took < Duration::from_millis(1500), "{took:?}");
        drop(ours);
        writer.join().unwrap();
    }

    /// A client that sends nothing: the read itself runs into the deadline (EAGAIN from
    /// SO_RCVTIMEO), which is reported as the request taking too long.
    #[test]
    fn a_silent_client_times_out() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        let r = read_request(&ours, Instant::now() + REQUEST_TIME);
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn a_request_is_its_first_line() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        (&theirs).write_all(b"{\"cmd\":\"status\"}\nmore").unwrap();
        let line = read_request(&ours, Instant::now() + REQUEST_TIME).unwrap();
        assert_eq!(line, r#"{"cmd":"status"}"#);
    }
}
