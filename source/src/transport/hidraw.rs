//! hidraw: output and input reports through read/write, feature reports through ioctls.
//! Output and feature reports start with the report id byte (0 when the device uses none).
//! Input reports start with it only on devices with numbered reports.

use super::{IOC_READ, IOC_WRITE, ioc, ioctl};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A hidraw node found in sysfs. Finding it opens nothing.
#[derive(Clone, Debug, PartialEq)]
pub struct HidrawNode {
    /// `/dev/hidrawN`
    pub dev: PathBuf,
    pub vid: u16,
    pub pid: u16,
    /// USB interface number; one device often has several nodes.
    pub interface: Option<u8>,
    pub name: String,
    /// `HID_PHYS`, e.g. `usb-0000:00:14.0-11.3/input2`: bus path, port and interface.
    pub phys: String,
    sysfs: PathBuf,
}

impl HidrawNode {
    /// The HID report descriptor, read from sysfs without opening the node.
    pub fn report_descriptor(&self) -> io::Result<Vec<u8>> {
        fs::read(self.sysfs.join("device/report_descriptor"))
    }
}

/// All hidraw nodes of VID:PID.
pub fn find(vid: u16, pid: u16) -> Vec<HidrawNode> {
    find_in(Path::new("/sys"), vid, pid)
}

/// All hidraw nodes of VID:PID under `sys` (`/sys`, or a fake tree in tests).
pub fn find_in(sys: &Path, vid: u16, pid: u16) -> Vec<HidrawNode> {
    enumerate(sys)
        .into_iter()
        .filter(|n| n.vid == vid && n.pid == pid)
        .collect()
}

fn enumerate(sys: &Path) -> Vec<HidrawNode> {
    let Ok(entries) = fs::read_dir(sys.join("class/hidraw")) else {
        return Vec::new();
    };
    let mut nodes: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let sysfs = e.path();
            let (vid, pid, name, phys) =
                parse_uevent(&fs::read_to_string(sysfs.join("device/uevent")).ok()?)?;
            // device -> .../<usb interface>/<hid device>; the interface dir holds bInterfaceNumber
            let interface = fs::canonicalize(sysfs.join("device"))
                .ok()
                .and_then(|d| fs::read_to_string(d.parent()?.join("bInterfaceNumber")).ok())
                .and_then(|s| u8::from_str_radix(s.trim(), 16).ok());
            let dev = Path::new("/dev").join(e.file_name());
            Some(HidrawNode {
                dev,
                vid,
                pid,
                interface,
                name,
                phys,
                sysfs,
            })
        })
        .collect();
    nodes.sort_by(|a, b| a.dev.cmp(&b.dev));
    nodes
}

/// VID, PID, `HID_NAME` and `HID_PHYS` from a HID device's uevent (`HID_ID=0003:0000046D:0000C08D`).
fn parse_uevent(text: &str) -> Option<(u16, u16, String, String)> {
    let field = |key: &str| text.lines().find_map(|l| l.strip_prefix(key));
    let mut id = field("HID_ID=")?.split(':').skip(1);
    let vid = u16::try_from(u32::from_str_radix(id.next()?, 16).ok()?).ok()?;
    let pid = u16::try_from(u32::from_str_radix(id.next()?, 16).ok()?).ok()?;
    let text_field = |key: &str| field(key).unwrap_or_default().to_string();
    Some((vid, pid, text_field("HID_NAME="), text_field("HID_PHYS=")))
}

const fn hidioc(nr: u8, len: usize) -> u32 {
    ioc(IOC_WRITE | IOC_READ, b'H', nr, len)
}
const HIDIOCSFEATURE: u8 = 0x06;
const HIDIOCGFEATURE: u8 = 0x07;
const HIDIOCGRAWINFO: u32 = ioc(IOC_READ, b'H', 0x03, size_of::<DevInfo>());
const PHYS_LEN: usize = 256;
const HIDIOCGRAWPHYS: u32 = ioc(IOC_READ, b'H', 0x05, PHYS_LEN);

/// `struct hidraw_devinfo`
#[repr(C)]
#[derive(Default)]
struct DevInfo {
    bustype: u32,
    vendor: i16,
    product: i16,
}

/// The path `node`'s device has now: after a replug it can have another number (#341). The kernel
/// keeps the old one while anyone still has it open. Matched by what the device is: VID:PID,
/// interface, and `HID_PHYS` (bus path and port). Never a guess: two matches are an error.
pub fn locate(node: &HidrawNode) -> io::Result<PathBuf> {
    // <sys>/class/hidraw/hidrawN
    let sys = node.sysfs.ancestors().nth(3).unwrap_or(Path::new(""));
    let same = |n: &HidrawNode| {
        (n.vid, n.pid, n.interface, &n.phys) == (node.vid, node.pid, node.interface, &node.phys)
    };
    let mut found = enumerate(sys).into_iter().filter(same);
    match (found.next(), found.next()) {
        (Some(n), None) => Ok(node
            .dev
            .with_file_name(n.dev.file_name().unwrap_or_default())),
        (None, _) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} isn't plugged in", node.name),
        )),
        _ => Err(io::Error::other(format!(
            "two devices look like {}: unplug one",
            node.name
        ))),
    }
}

/// Opens `node`'s device with `open`, wherever it is now, and checks that it is that device.
/// The only way a driver opens a node.
pub fn open_with(
    node: &HidrawNode,
    open: impl FnOnce(&Path) -> io::Result<File>,
) -> io::Result<File> {
    let file = open(&locate(node)?)?;
    verify(&file, node)?;
    Ok(file)
}

/// Checks that an open hidraw fd is still the device `node` describes: same VID:PID, and the
/// same bus path and interface (`HID_PHYS`). The kernel reuses node numbers, so the path can
/// lead to another device by the time it's opened. A mismatch is NotFound, which the worker
/// shows as Disconnected.
pub fn verify(fd: &impl AsRawFd, node: &HidrawNode) -> io::Result<()> {
    let mut info = DevInfo::default();
    ioctl(fd, HIDIOCGRAWINFO, &mut info)?;
    let mut phys = [0u8; PHYS_LEN];
    ioctl(fd, HIDIOCGRAWPHYS, phys.as_mut_ptr())?;
    let found = (info.vendor as u16, info.product as u16, c_str(&phys));
    if found != (node.vid, node.pid, node.phys.as_str()) {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "{} is now {:04x}:{:04x} at {:?}, not {}",
                node.dev.display(),
                found.0,
                found.1,
                found.2,
                node.name
            ),
        ));
    }
    Ok(())
}

/// The text before the first NUL.
fn c_str(buf: &[u8]) -> &str {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    std::str::from_utf8(&buf[..end]).unwrap_or_default()
}

pub struct Hidraw {
    file: File,
}

impl Hidraw {
    /// Opens `node` and checks it is still that device (see `verify`).
    pub fn open(node: &HidrawNode) -> io::Result<Self> {
        let file = open_with(node, |p| OpenOptions::new().read(true).write(true).open(p))?;
        Ok(Self { file })
    }

    /// Whether the device was unplugged since the open; this handle then never works again.
    pub fn gone(&self) -> bool {
        gone(&self.file)
    }

    /// Sends one output report.
    pub fn write(&self, report: &[u8]) -> io::Result<()> {
        let n = (&self.file).write(report)?;
        if n != report.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("short hidraw write: {n} of {}", report.len()),
            ));
        }
        Ok(())
    }

    /// Reads one input report, or returns `Ok(0)` when none arrives within `timeout`.
    pub fn read_timeout(&self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        read_timeout(&self.file, buf, timeout)
    }

    /// `report[0]` is the report id.
    pub fn send_feature(&self, report: &[u8]) -> io::Result<()> {
        check_len(report.len())?;
        ioctl(
            &self.file,
            hidioc(HIDIOCSFEATURE, report.len()),
            report.as_ptr().cast_mut(),
        )
        .map(drop)
    }

    /// Set `buf[0]` to the report id. Returns the length read, report id included.
    pub fn get_feature(&self, buf: &mut [u8]) -> io::Result<usize> {
        check_len(buf.len())?;
        ioctl(
            &self.file,
            hidioc(HIDIOCGFEATURE, buf.len()),
            buf.as_mut_ptr(),
        )
        .map(|n| n as usize)
    }
}

/// Reads one input report, or returns `Ok(0)` when none arrives within `timeout`.
pub fn read_timeout(mut file: &File, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
    let end = Instant::now() + timeout;
    let mut pfd = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let mut left = timeout;
    loop {
        let ms = left.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: one valid pollfd.
        match unsafe { libc::poll(&mut pfd, 1, ms) } {
            r if r < 0 => match io::Error::last_os_error() {
                // a signal must not break off the write this reply belongs to (#427)
                e if e.kind() == io::ErrorKind::Interrupted => {
                    left = end.saturating_duration_since(Instant::now());
                }
                e => return Err(e),
            },
            0 => return Ok(0),
            // unplugged: the kernel reports an error or hang-up instead of data
            _ if pfd.revents & libc::POLLIN == 0 => {
                return Err(io::Error::from_raw_os_error(libc::ENODEV));
            }
            _ => return file.read(buf),
        }
    }
}

/// The kernel reports a hang-up on a handle whose device is gone. Sends nothing.
pub fn gone(fd: &impl AsRawFd) -> bool {
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: 0,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    unsafe { libc::poll(&mut pfd, 1, 0) > 0 && pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0 }
}

fn check_len(len: usize) -> io::Result<()> {
    if len == 0 || len >= 1 << 14 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("bad report length {len}"),
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_signal_doesnt_break_off_a_read() {
        extern "C" fn nothing(_: libc::c_int) {}
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let file = File::from(std::os::fd::OwnedFd::from(ours));
        // SAFETY: a handler that does nothing, for a signal nothing else here uses.
        let me = unsafe {
            libc::signal(libc::SIGUSR2, nothing as *const () as usize);
            libc::pthread_self()
        };
        std::thread::scope(|s| {
            s.spawn(move || {
                for _ in 0..5 {
                    std::thread::sleep(Duration::from_millis(20));
                    // SAFETY: the scope keeps that thread alive.
                    unsafe { libc::pthread_kill(me, libc::SIGUSR2) };
                }
                (&theirs).write_all(b"reply").unwrap();
                std::thread::sleep(Duration::from_millis(100));
            });
            let mut buf = [0; 8];
            let n = read_timeout(&file, &mut buf, Duration::from_secs(20)).unwrap();
            assert_eq!(&buf[..n], b"reply");
        });
    }

    #[test]
    fn feature_ioctls_encode_length() {
        assert_eq!(hidioc(HIDIOCSFEATURE, 9), 0xC009_4806);
        assert_eq!(hidioc(HIDIOCGFEATURE, 65), 0xC041_4807);
        assert!(check_len(0).is_err());
        assert!(check_len(1 << 14).is_err());
    }

    #[test]
    fn uevent_parses_vid_pid_name() {
        let text = "DRIVER=hid-generic\nHID_ID=0003:0000046D:0000C08D\nHID_NAME=Logitech G502\nHID_PHYS=usb-0000:00:14.0-11.3/input2\n";
        assert_eq!(
            parse_uevent(text),
            Some((
                0x046D,
                0xC08D,
                "Logitech G502".into(),
                "usb-0000:00:14.0-11.3/input2".into()
            ))
        );
        assert_eq!(parse_uevent("HID_ID=0003:0001046D:0000C08D"), None);
        assert_eq!(parse_uevent("DRIVER=x"), None);
    }

    /// Mirrors the real tree: class/hidraw/hidrawN links into the HID device under its USB
    /// interface, and hidrawN/device links back up to the HID device.
    #[test]
    fn enumerate_reads_sysfs_fixture() {
        use std::os::unix::fs::symlink;
        let sys = std::env::temp_dir().join(format!("rgbgui-hidraw-{}", std::process::id()));
        let iface = sys.join("devices/pci0000:00/usb1/1-13/1-13:1.2");
        let hid = iface.join("0003:048D:5702.0005");
        fs::create_dir_all(hid.join("hidraw/hidraw5")).unwrap();
        fs::write(iface.join("bInterfaceNumber"), "02\n").unwrap();
        fs::write(
            hid.join("uevent"),
            "HID_ID=0003:0000048D:00005702\nHID_NAME=ITE\nHID_PHYS=usb-0000:00:14.0-13/input2\n",
        )
        .unwrap();
        symlink("../..", hid.join("hidraw/hidraw5/device")).unwrap();
        fs::create_dir_all(sys.join("class/hidraw")).unwrap();
        symlink(hid.join("hidraw/hidraw5"), sys.join("class/hidraw/hidraw5")).unwrap();

        let nodes = enumerate(&sys);
        fs::remove_dir_all(&sys).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(
            (nodes[0].vid, nodes[0].pid, nodes[0].interface),
            (0x048D, 0x5702, Some(2))
        );
        assert_eq!(nodes[0].dev, Path::new("/dev/hidraw5"));
        assert_eq!(nodes[0].phys, "usb-0000:00:14.0-13/input2");
    }

    #[test]
    fn identity_ioctls_and_phys_text() {
        // HIDIOCGRAWINFO = _IOR('H', 0x03, struct hidraw_devinfo), HIDIOCGRAWPHYS(256)
        assert_eq!(HIDIOCGRAWINFO, 0x8008_4803);
        assert_eq!(HIDIOCGRAWPHYS, 0x8100_4805);
        assert_eq!(
            c_str(b"usb-0000:00:14.0-11.3/input2\0\0junk"),
            "usb-0000:00:14.0-11.3/input2"
        );
        // not a hidraw node: verify fails instead of passing
        let node = HidrawNode {
            dev: "/dev/null".into(),
            vid: 0,
            pid: 0,
            interface: None,
            name: String::new(),
            phys: String::new(),
            sysfs: PathBuf::new(),
        };
        assert!(verify(&File::open(&node.dev).unwrap(), &node).is_err());
    }

    /// A sysfs tree of its own with `/dev` beside it; removed when dropped.
    pub(crate) struct Tree(PathBuf);

    impl Tree {
        pub(crate) fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("rgbgui-{name}-{}", std::process::id()));
            fs::create_dir_all(root.join("sys/class/hidraw")).unwrap();
            fs::create_dir_all(root.join("dev")).unwrap();
            Self(root)
        }

        /// Plugs a G502 in at `port`, interface 2, as hidraw`n`. Its node is a plain file.
        pub(crate) fn plug(&self, n: u8, port: &str) {
            let sys = self.0.join("sys");
            let hid = sys.join(format!("devices/{port}-{n}:1.2/0003:046D:C08D.{n:04}"));
            let node = hid.join(format!("hidraw/hidraw{n}"));
            fs::create_dir_all(&node).unwrap();
            fs::write(hid.join("../bInterfaceNumber"), "02\n").unwrap();
            let uevent = format!(
                "HID_ID=0003:0000046D:0000C08D\nHID_NAME=G502\nHID_PHYS=usb-{port}/input2\n"
            );
            fs::write(hid.join("uevent"), uevent).unwrap();
            std::os::unix::fs::symlink("../..", node.join("device")).unwrap();
            let class = sys.join(format!("class/hidraw/hidraw{n}"));
            std::os::unix::fs::symlink(&node, class).unwrap();
            fs::write(self.0.join(format!("dev/hidraw{n}")), "").unwrap();
        }

        pub(crate) fn unplug(&self, n: u8) {
            fs::remove_file(self.0.join(format!("sys/class/hidraw/hidraw{n}"))).unwrap();
            fs::remove_file(self.0.join(format!("dev/hidraw{n}"))).unwrap();
        }

        /// The one node there is, as `find` gives it at startup.
        pub(crate) fn found(&self) -> HidrawNode {
            let mut nodes = enumerate(&self.0.join("sys"));
            assert_eq!(nodes.len(), 1);
            let node = nodes.remove(0);
            HidrawNode {
                dev: self.0.join("dev").join(node.dev.file_name().unwrap()),
                ..node
            }
        }

        /// Two equal devices, at ports 11 and 12, in either order.
        pub(crate) fn two(&self, swapped: bool) -> Vec<HidrawNode> {
            let ports = if swapped { ["12", "11"] } else { ["11", "12"] };
            let mut n = 2;
            ports
                .map(|port| {
                    n += 1;
                    self.plug(n, port);
                    let node = self.found();
                    self.unplug(n);
                    node
                })
                .into()
        }

        fn number(&self, node: &HidrawNode) -> io::Result<String> {
            let dev = locate(node)?;
            Ok(dev.file_name().unwrap().to_str().unwrap().to_string())
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// #341: a device replugged while its old handle is open comes back under another number.
    #[test]
    fn a_replugged_device_is_found_under_its_new_number() {
        let t = Tree::new("replug");
        t.plug(3, "11");
        let node = t.found();
        assert_eq!(t.number(&node).unwrap(), "hidraw3");
        t.unplug(3);
        assert_eq!(t.number(&node).unwrap_err().kind(), io::ErrorKind::NotFound);
        // an equal one at another port takes the old number: not ours
        t.plug(3, "12");
        assert_eq!(t.number(&node).unwrap_err().kind(), io::ErrorKind::NotFound);
        t.plug(5, "11");
        assert_eq!(t.number(&node).unwrap(), "hidraw5");
        // and the open goes there: this one is a plain file, so the check after it refuses
        let mut opened = None;
        let open = |p: &Path| {
            opened = Some(p.to_path_buf());
            File::open(p)
        };
        let e = open_with(&node, open).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOTTY), "{e}");
        assert_eq!(opened, Some(t.0.join("dev/hidraw5")));
    }

    #[test]
    fn two_equal_devices_that_swap_numbers_keep_their_own() {
        let t = Tree::new("swap");
        t.plug(3, "11");
        let a = t.found();
        t.unplug(3);
        t.plug(5, "12");
        let b = t.found();
        t.unplug(5);
        t.plug(5, "11");
        t.plug(3, "12");
        assert_eq!(t.number(&a).unwrap(), "hidraw5");
        assert_eq!(t.number(&b).unwrap(), "hidraw3");
    }

    #[test]
    fn two_equal_devices_are_never_guessed_between() {
        let t = Tree::new("equal");
        t.plug(3, "11");
        let node = t.found();
        t.plug(5, "11");
        let e = t.number(&node).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Other, "shown with its reason: {e}");
    }

    #[test]
    fn a_handle_is_gone_only_after_a_hang_up() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(!gone(&a));
        drop(b);
        crate::until_closed(|| gone(&a));
    }

    /// Reads the live /sys only (opens no node). Run it alone, never all ignored tests:
    /// `cargo test transport::hidraw::tests::print_live_hidraw_nodes -- --exact --ignored --nocapture`
    #[test]
    #[ignore]
    fn print_live_hidraw_nodes() {
        for n in enumerate(Path::new("/sys")) {
            println!("{n:?}");
        }
    }
}
