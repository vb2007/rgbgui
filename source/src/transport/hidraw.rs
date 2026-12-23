//! hidraw: output and input reports through read/write, feature reports through ioctls.
//! Output and feature reports start with the report id byte (0 when the device uses none).
//! Input reports start with it only on devices with numbered reports.

use super::{IOC_READ, IOC_WRITE, ioc, ioctl};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// Checks that an open hidraw fd is still the device `node` describes: same VID:PID, and the
/// same bus path and interface (`HID_PHYS`). After an unplug the kernel reuses the node
/// number, so a stored path can lead to another device. A mismatch is NotFound, which the
/// worker shows as Disconnected. Call it after every open, also when not using `Hidraw`.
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
        let file = OpenOptions::new().read(true).write(true).open(&node.dev)?;
        verify(&file, node)?;
        Ok(Self { file })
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
        let mut pfd = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        // SAFETY: one valid pollfd.
        match unsafe { libc::poll(&mut pfd, 1, ms) } {
            r if r < 0 => Err(io::Error::last_os_error()),
            0 => Ok(0),
            // unplugged: the kernel reports an error or hang-up instead of data
            _ if pfd.revents & libc::POLLIN == 0 => Err(io::Error::from_raw_os_error(libc::ENODEV)),
            _ => (&self.file).read(buf),
        }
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
mod tests {
    use super::*;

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
        assert!(Hidraw::open(&node).is_err());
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
