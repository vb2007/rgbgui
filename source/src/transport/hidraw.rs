//! hidraw: output and input reports through read/write, feature reports through ioctls.
//! Every report starts with its report id byte (0 when the device uses none).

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
    enumerate(Path::new("/sys"))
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
            let (vid, pid, name) =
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
                sysfs,
            })
        })
        .collect();
    nodes.sort_by(|a, b| a.dev.cmp(&b.dev));
    nodes
}

/// `HID_ID=0003:0000046D:0000C08D` and `HID_NAME=...` from a HID device's uevent.
fn parse_uevent(text: &str) -> Option<(u16, u16, String)> {
    let field = |key: &str| text.lines().find_map(|l| l.strip_prefix(key));
    let mut id = field("HID_ID=")?.split(':').skip(1);
    let vid = u16::try_from(u32::from_str_radix(id.next()?, 16).ok()?).ok()?;
    let pid = u16::try_from(u32::from_str_radix(id.next()?, 16).ok()?).ok()?;
    Some((vid, pid, field("HID_NAME=").unwrap_or_default().to_string()))
}

const fn hidioc(nr: u8, len: usize) -> u32 {
    ioc(IOC_WRITE | IOC_READ, b'H', nr, len)
}
const HIDIOCSFEATURE: u8 = 0x06;
const HIDIOCGFEATURE: u8 = 0x07;

pub struct Hidraw {
    file: File,
}

impl Hidraw {
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self {
            file: OpenOptions::new().read(true).write(true).open(path)?,
        })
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
            Some((0x046D, 0xC08D, "Logitech G502".into()))
        );
        assert_eq!(parse_uevent("HID_ID=0003:0001046D:0000C08D"), None);
        assert_eq!(parse_uevent("DRIVER=x"), None);
    }

    #[test]
    fn enumerate_reads_sysfs_fixture() {
        let sys = std::env::temp_dir().join(format!("rgbgui-hidraw-{}", std::process::id()));
        let node = sys.join("class/hidraw/hidraw5");
        fs::create_dir_all(node.join("device")).unwrap();
        fs::write(
            node.join("device/uevent"),
            "HID_ID=0003:0000048D:00005702\nHID_NAME=ITE\n",
        )
        .unwrap();
        fs::write(node.join("bInterfaceNumber"), "02\n").unwrap();
        let nodes = enumerate(&sys);
        fs::remove_dir_all(&sys).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(
            (nodes[0].vid, nodes[0].pid, nodes[0].interface),
            (0x048D, 0x5702, Some(2))
        );
        assert_eq!(nodes[0].dev, Path::new("/dev/hidraw5"));
    }

    /// Reads the live /sys only (opens no node): `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn print_live_hidraw_nodes() {
        for n in enumerate(Path::new("/sys")) {
            println!("{n:?}");
        }
    }
}
