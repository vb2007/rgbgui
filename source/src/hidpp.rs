//! Logitech HID++ 2.0 over any `Read + Write` handle (a hidraw node, or a fake in tests).
//!
//! Requests go out as long reports (0x11). Replies are matched on device index, feature
//! index and the function/software-ID byte, so traffic from the kernel's
//! `hid_logitech_hidpp` driver (software ID 1) and notifications are skipped. A device's
//! watcher reads notifications on its own handle with [`decode_notification`].

use std::collections::HashMap;
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::time::{Duration, Instant};

pub const REPORT_SHORT: u8 = 0x10;
pub const REPORT_LONG: u8 = 0x11;
pub const REPORT_VERY_LONG: u8 = 0x12;
/// Device index of a device addressed directly: on its own cable, or behind a
/// single-device dongle such as the G733's (`046d:0afe`). Not for multi-device receivers.
pub const DEVICE_INDEX_WIRED: u8 = 0xFF;

pub const FEATURE_ROOT: u16 = 0x0000;
pub const FEATURE_SET: u16 = 0x0001;

const LONG_LEN: usize = 20;
const ERR_HIDPP20: u8 = 0xFF;
const ERR_HIDPP10: u8 = 0x8F;
/// HID++ 2.0 only: the device can't take the request now, for example because another program
/// is asking it. In HID++ 1.0 the same number means "unknown device".
const ERR20_BUSY: u8 = 0x08;
/// How often a request is sent while the device is busy, as the kernel's driver does.
const BUSY_TRIES: usize = 3;
/// The reports a hidraw handle queues at most.
const QUEUE_LEN: usize = 64;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Timeout,
    /// HID++ 1.0 error code (reply sub-ID 0x8F), e.g. a device that speaks only 1.0.
    Hidpp10(u8),
    /// HID++ 2.0 error code (reply feature index 0xFF).
    Hidpp20(u8),
    FeatureMissing(u16),
    /// A request that can't be encoded: function above 0xF (pass `n`, not the
    /// pre-shifted `n << 4`), software ID outside 1..=0xF, or more than 16 parameter bytes.
    BadParams,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "HID++ I/O error: {e}"),
            Error::Timeout => write!(f, "HID++ request timed out"),
            Error::Hidpp10(c) => write!(f, "HID++ 1.0 error 0x{c:02X}"),
            Error::Hidpp20(c) => write!(f, "HID++ 2.0 error 0x{c:02X}"),
            Error::FeatureMissing(id) => write!(f, "HID++ feature 0x{id:04X} not present"),
            Error::BadParams => write!(
                f,
                "bad HID++ request: function above 0xF, software ID outside 1..=0xF, or more than 16 parameter bytes"
            ),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureInfo {
    pub index: u8,
    pub id: u16,
    /// Feature type bits: 0x80 obsolete, 0x40 hidden, 0x20 engineering.
    pub flags: u8,
    pub version: u8,
}

/// Encodes a long request report.
pub fn encode_request(
    device_index: u8,
    feature_index: u8,
    function: u8,
    sw_id: u8,
    params: &[u8],
) -> Result<[u8; LONG_LEN]> {
    if params.len() > 16 || function > 0x0F || sw_id == 0 || sw_id > 0x0F {
        return Err(Error::BadParams);
    }
    let mut r = [0u8; LONG_LEN];
    r[0] = REPORT_LONG;
    r[1] = device_index;
    r[2] = feature_index;
    r[3] = (function << 4) | sw_id;
    r[4..4 + params.len()].copy_from_slice(params);
    Ok(r)
}

/// What one input report means for a pending request.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// Not ours: kernel traffic, notifications, other devices, or garbage.
    Other,
    Ok([u8; 16]),
    Err(Error20Or10),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error20Or10 {
    V20(u8),
    V10(u8),
}

/// Decodes `report` as the reply to the request `(device_index, feature_index, fn_sw)`.
pub fn decode_reply(report: &[u8], device_index: u8, feature_index: u8, fn_sw: u8) -> Reply {
    let len = match report.first() {
        Some(&REPORT_SHORT) => 7,
        Some(&REPORT_LONG) => 20,
        Some(&REPORT_VERY_LONG) => 64,
        _ => return Reply::Other,
    };
    if report.len() < 7 || report[1] != device_index {
        return Reply::Other;
    }
    let report = &report[..len.min(report.len())];
    if report[2] == feature_index && report[3] == fn_sw {
        let mut p = [0u8; 16];
        let body = &report[4..];
        let n = body.len().min(16);
        p[..n].copy_from_slice(&body[..n]);
        return Reply::Ok(p);
    }
    if (report[2] == ERR_HIDPP20 || report[2] == ERR_HIDPP10)
        && report[3] == feature_index
        && report[4] == fn_sw
    {
        return Reply::Err(if report[2] == ERR_HIDPP20 {
            Error20Or10::V20(report[5])
        } else {
            Error20Or10::V10(report[5])
        });
    }
    Reply::Other
}

/// An unsolicited HID++ 2.0 event: our device index, software ID 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Notification {
    pub feature_index: u8,
    /// The event number, in the function nibble.
    pub event: u8,
    pub params: [u8; 16],
}

/// Decodes `report` as a notification from `device_index`, or `None` for anything else:
/// replies (software ID 1..=0xF), errors, other devices and non-HID++ reports.
pub fn decode_notification(report: &[u8], device_index: u8) -> Option<Notification> {
    let len = match *report.first()? {
        REPORT_SHORT => 7,
        REPORT_LONG => 20,
        REPORT_VERY_LONG => 64,
        _ => return None,
    };
    if report.len() < 7
        || report[1] != device_index
        || report[2] == ERR_HIDPP20
        || report[2] == ERR_HIDPP10
        || report[3] & 0x0F != 0
    {
        return None;
    }
    let body = &report[4..len.min(report.len())];
    let mut params = [0u8; 16];
    let n = body.len().min(16);
    params[..n].copy_from_slice(&body[..n]);
    Some(Notification {
        feature_index: report[2],
        event: report[3] >> 4,
        params,
    })
}

/// Our software IDs. Others on the same node hold the rest: 0x1 the kernel's
/// hid_logitech_hidpp, 0x7 OpenRGB, 0x8 libratbag, 0xA LGSTrayEx, 0xB Solaar, 0xD G HUB,
/// 0xF wired firmware; 0x0 marks notifications. Solaar 1.1.14 to 1.1.19 steps through 2 to 15
/// though, so one of its answers can be taken for ours: hence the second look in
/// `feature_index` and in the G502's `read_sector` (#604).
const SW_ID_FIRST: u8 = 0x2;
const SW_ID_LAST: u8 = 0x6;

/// A start in our range that differs between processes, so two sessions on one node
/// (two app instances, parallel hardware tests) rarely share software IDs.
fn first_sw_id() -> u8 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    SW_ID_FIRST + ((std::process::id() ^ nanos) % (SW_ID_LAST - SW_ID_FIRST + 1) as u32) as u8
}

pub struct Hidpp<T: Read + Write> {
    io: T,
    device_index: u8,
    timeout: Duration,
    sw_id: u8,
    index_cache: HashMap<u16, Option<u8>>,
}

impl<T: Read + Write> Hidpp<T> {
    pub fn io(&self) -> &T {
        &self.io
    }

    /// `io` must return `WouldBlock` when no report is waiting (open hidraw with
    /// [`open_hidraw`]): the queue is emptied before each request.
    pub fn new(io: T, device_index: u8) -> Self {
        Hidpp {
            io,
            device_index,
            timeout: Duration::from_secs(1),
            sw_id: first_sw_id(),
            index_cache: HashMap::new(),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sends one request by feature index and waits for its reply's 16 parameter bytes. A busy
    /// device didn't carry it out, so it is asked again, for a write too.
    pub fn request(&mut self, feature_index: u8, function: u8, params: &[u8]) -> Result<[u8; 16]> {
        for _ in 1..BUSY_TRIES {
            match self.request_once(feature_index, function, params) {
                Err(Error::Hidpp20(ERR20_BUSY)) => std::thread::sleep(Duration::from_millis(10)),
                result => return result,
            }
        }
        self.request_once(feature_index, function, params)
    }

    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // hidraw's read reports a removed device as EIO, its write as ENODEV
        self.io.read(buf).map_err(|e| match e.raw_os_error() {
            Some(libc::EIO) => io::Error::from_raw_os_error(libc::ENODEV),
            _ => e,
        })
    }

    fn request_once(&mut self, feature_index: u8, function: u8, params: &[u8]) -> Result<[u8; 16]> {
        // Rotate within our range, so a late reply to a timed-out request can't match
        // the next one.
        let sw_id = self.sw_id;
        self.sw_id = if sw_id >= SW_ID_LAST {
            SW_ID_FIRST
        } else {
            sw_id + 1
        };
        let req = encode_request(self.device_index, feature_index, function, sw_id, params)?;
        let mut buf = [0u8; 64];
        // what came since the last request can't be the answer to this one
        for _ in 0..QUEUE_LEN {
            match self.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.io.write_all(&req)?;
        let fn_sw = req[3];
        let deadline = Instant::now().checked_add(self.timeout);
        loop {
            // Checked before every read, so a stream of foreign reports can't stall us.
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(Error::Timeout);
            }
            match self.read(&mut buf) {
                Ok(n) if n > 0 => {
                    match decode_reply(&buf[..n], self.device_index, feature_index, fn_sw) {
                        Reply::Ok(p) => return Ok(p),
                        Reply::Err(Error20Or10::V20(c)) => return Err(Error::Hidpp20(c)),
                        Reply::Err(Error20Or10::V10(c)) => return Err(Error::Hidpp10(c)),
                        Reply::Other => {}
                    }
                }
                Ok(_) => std::thread::sleep(Duration::from_millis(1)),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Looks up a feature's index with root function 0 (`getFeature`); cached once two answers
    /// in a row agree, as one can be another program's (see `SW_ID_FIRST`).
    pub fn feature_index(&mut self, feature_id: u16) -> Result<Option<u8>> {
        if feature_id == FEATURE_ROOT {
            return Ok(Some(0));
        }
        if let Some(&i) = self.index_cache.get(&feature_id) {
            return Ok(i);
        }
        let mut last = None;
        for _ in 0..4 {
            let r = self.request(0, 0, &feature_id.to_be_bytes())?;
            let i = (r[0] != 0).then_some(r[0]);
            if last.replace(i) == Some(i) {
                self.index_cache.insert(feature_id, i);
                return Ok(i);
            }
        }
        // no answer to trust: a wrong index would send the next request to another feature
        Err(Error::Timeout)
    }

    /// Calls `function` of feature `feature_id`, looking its index up first.
    pub fn call(&mut self, feature_id: u16, function: u8, params: &[u8]) -> Result<[u8; 16]> {
        let index = self
            .feature_index(feature_id)?
            .ok_or(Error::FeatureMissing(feature_id))?;
        self.request(index, function, params)
    }

    /// Root function 1 (`getProtocolVersion`): (major, minor). A HID++ 1.0 device
    /// answers with `Error::Hidpp10(0x01)`.
    pub fn protocol_version(&mut self) -> Result<(u8, u8)> {
        const PING: u8 = 0x5A;
        let r = self.request(0, 1, &[0, 0, PING])?;
        Ok((r[0], r[1]))
    }

    /// Reads the whole feature table with feature 0x0001; the root (index 0) comes first.
    /// Some firmware (G733) reports version 0 here; root `getFeature` has the real one.
    pub fn features(&mut self) -> Result<Vec<FeatureInfo>> {
        let set = self
            .feature_index(FEATURE_SET)?
            .ok_or(Error::FeatureMissing(FEATURE_SET))?;
        let count = self.request(set, 0, &[])?[0];
        let mut out = Vec::with_capacity(count as usize + 1);
        // getCount leaves the root out, so indices run 0..=count.
        for index in 0..=count {
            let r = self.request(set, 1, &[index])?;
            let info = FeatureInfo {
                index,
                id: u16::from_be_bytes([r[0], r[1]]),
                flags: r[2],
                version: r[3],
            };
            self.index_cache.insert(info.id, Some(index));
            out.push(info);
        }
        Ok(out)
    }
}

/// Opens a hidraw node read-write and non-blocking, for [`Hidpp::new`].
#[cfg(target_os = "linux")]
pub fn open_hidraw(path: impl AsRef<std::path::Path>) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A device that answers each written request with a scripted function of it.
    struct Fake<F: FnMut(&[u8]) -> Vec<Vec<u8>>> {
        respond: F,
        written: Vec<Vec<u8>>,
        inbox: VecDeque<Vec<u8>>,
    }

    impl<F: FnMut(&[u8]) -> Vec<Vec<u8>>> Fake<F> {
        fn new(respond: F) -> Self {
            Fake {
                respond,
                written: vec![],
                inbox: VecDeque::new(),
            }
        }
    }

    impl<F: FnMut(&[u8]) -> Vec<Vec<u8>>> Write for Fake<F> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.push(buf.to_vec());
            let replies = (self.respond)(buf);
            self.inbox.extend(replies);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<F: FnMut(&[u8]) -> Vec<Vec<u8>>> Read for Fake<F> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self.inbox.pop_front() {
                Some(r) => {
                    buf[..r.len()].copy_from_slice(&r);
                    Ok(r.len())
                }
                None => Err(ErrorKind::WouldBlock.into()),
            }
        }
    }

    fn long(bytes: &[u8]) -> Vec<u8> {
        let mut r = vec![0u8; 20];
        r[..bytes.len()].copy_from_slice(bytes);
        r
    }

    #[test]
    fn encodes_long_request() {
        let r = encode_request(0xFF, 0x00, 0x0, 0x2, &[0x80, 0x70]).unwrap();
        assert_eq!(
            r,
            [
                0x11, 0xFF, 0x00, 0x02, 0x80, 0x70, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
            ]
        );
        let r = encode_request(0x01, 0x0B, 0x3, 0xF, &[0xAA; 16]).unwrap();
        assert_eq!(&r[..4], &[0x11, 0x01, 0x0B, 0x3F]);
        assert_eq!(&r[4..], &[0xAA; 16]);
        for (function, sw_id, n) in [
            (0, 2, 17),
            (0x10, 2, 0),
            (0x1A, 2, 0),
            (0, 0, 0),
            (0, 0x10, 0),
        ] {
            assert!(
                matches!(
                    encode_request(0xFF, 0, function, sw_id, &vec![0; n]),
                    Err(Error::BadParams)
                ),
                "fn {function:#X} sw {sw_id:#X} params {n}"
            );
        }
    }

    #[test]
    fn decodes_replies_and_errors() {
        let ok = long(&[0x11, 0xFF, 0x05, 0x12, 1, 2, 3]);
        let mut want = [0u8; 16];
        want[..3].copy_from_slice(&[1, 2, 3]);
        assert_eq!(decode_reply(&ok, 0xFF, 0x05, 0x12), Reply::Ok(want));
        // Short reply: only 3 parameter bytes, rest zero.
        let short = [0x10, 0xFF, 0x05, 0x12, 9, 8, 7];
        let mut want = [0u8; 16];
        want[..3].copy_from_slice(&[9, 8, 7]);
        assert_eq!(decode_reply(&short, 0xFF, 0x05, 0x12), Reply::Ok(want));
        // Very long reply keeps the first 16 parameter bytes.
        let mut vl = vec![0u8; 64];
        vl[..4].copy_from_slice(&[0x12, 0xFF, 0x05, 0x12]);
        vl[4..24].copy_from_slice(&[0x33; 20]);
        assert_eq!(decode_reply(&vl, 0xFF, 0x05, 0x12), Reply::Ok([0x33; 16]));

        let e20 = long(&[0x11, 0xFF, 0xFF, 0x05, 0x12, 0x02]);
        assert_eq!(
            decode_reply(&e20, 0xFF, 0x05, 0x12),
            Reply::Err(Error20Or10::V20(0x02))
        );
        let e10 = [0x10, 0xFF, 0x8F, 0x00, 0x12, 0x01, 0x00];
        assert_eq!(
            decode_reply(&e10, 0xFF, 0x00, 0x12),
            Reply::Err(Error20Or10::V10(0x01))
        );
    }

    #[test]
    fn skips_foreign_traffic() {
        // Kernel's software ID 1, other device index, notification (sw id 0), unknown report.
        for r in [
            long(&[0x11, 0xFF, 0x05, 0x11, 1]),
            long(&[0x11, 0x01, 0x05, 0x12, 1]),
            long(&[0x11, 0xFF, 0x05, 0x00, 1]),
            vec![0x01, 0x00, 0x00],
            vec![0x10, 0xFF],
            vec![],
            long(&[0x11, 0xFF, 0xFF, 0x05, 0x11, 0x02]), // error for the kernel's request
        ] {
            assert_eq!(decode_reply(&r, 0xFF, 0x05, 0x12), Reply::Other, "{r:02X?}");
        }
    }

    #[test]
    fn request_skips_noise_and_rotates_sw_id() {
        let fake = Fake::new(|req: &[u8]| {
            vec![
                long(&[0x11, 0xFF, req[2], 0x01, 0xEE]), // kernel reply
                long(&[0x11, 0xFF, 0x04, 0x00]),         // notification
                long(&[0x11, 0xFF, req[2], req[3], 0x42]),
            ]
        });
        let mut h = Hidpp::new(fake, 0xFF);
        let mut sw_ids = vec![];
        for _ in 0..16 {
            assert_eq!(h.request(0x03, 0x2, &[]).unwrap()[0], 0x42);
        }
        for w in &h.io.written {
            sw_ids.push(w[3] & 0x0F);
        }
        assert!(sw_ids.iter().all(|&s| (2..=6).contains(&s)));
        let next = |s: u8| if s == 6 { 2 } else { s + 1 };
        assert!(sw_ids.windows(2).all(|w| w[1] == next(w[0])), "{sw_ids:?}");
        assert_eq!(sw_ids[5], sw_ids[0], "cycles through all 5 IDs");
    }

    #[test]
    fn never_matches_other_tools_software_ids() {
        // Replies carrying the request's function but OpenRGB's, libratbag's, LGSTrayEx's,
        // Solaar's, 0xC or G HUB's software ID, and a firmware-wired 0xF.
        for foreign in [0x7, 0x8, 0xA, 0xB, 0xC, 0xD, 0xF] {
            let fake = Fake::new(move |req: &[u8]| {
                vec![long(&[0x11, 0xFF, req[2], (req[3] & 0xF0) | foreign, 0x42])]
            });
            let mut h = Hidpp::new(fake, 0xFF).with_timeout(Duration::from_millis(5));
            for _ in 0..5 {
                assert!(
                    matches!(h.request(3, 1, &[]), Err(Error::Timeout)),
                    "sw {foreign:#X}"
                );
            }
        }
    }

    #[test]
    fn a_busy_device_is_asked_three_times() {
        // answers "busy" this often, as HID++ 2.0 or 1.0, then normally
        let ask = |busy: usize, version: u8| {
            let mut left = busy;
            let fake = Fake::new(move |req: &[u8]| {
                if left == 0 {
                    return vec![long(&[0x11, 0xFF, req[2], req[3], 0x42])];
                }
                left -= 1;
                vec![long(&[0x11, 0xFF, version, req[2], req[3], ERR20_BUSY])]
            });
            let mut h = Hidpp::new(fake, 0xFF);
            let answer = h.request(3, 1, &[7]).map(|p| p[0]);
            let sent = &h.io.written;
            assert!(sent.iter().all(|w| (w[2], w[3] >> 4, w[4]) == (3, 1, 7)));
            assert!(sent.windows(2).all(|w| w[0][3] != w[1][3]), "a new ID each");
            (answer, sent.len())
        };
        assert!(matches!(ask(2, ERR_HIDPP20), (Ok(0x42), 3)));
        assert!(matches!(ask(9, ERR_HIDPP20), (Err(Error::Hidpp20(8)), 3)));
        assert!(matches!(ask(9, ERR_HIDPP10), (Err(Error::Hidpp10(8)), 1)));
    }

    #[test]
    fn a_device_removed_during_a_request_is_gone() {
        struct Removed {
            written: bool,
        }
        impl Read for Removed {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(match self.written {
                    true => io::Error::from_raw_os_error(libc::EIO),
                    false => ErrorKind::WouldBlock.into(),
                })
            }
        }
        impl Write for Removed {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.written = true;
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let e = Hidpp::new(Removed { written: false }, 0xFF).request(1, 0, &[]);
        assert!(matches!(e, Err(Error::Io(e)) if e.raw_os_error() == Some(libc::ENODEV)));
    }

    /// Solaar 1.1.14 to 1.1.19 can use the software ID we're waiting for.
    #[test]
    fn another_programs_answers_dont_decide_a_feature_index() {
        // one that came before the request, with each of our IDs
        let fake = Fake::new(|req: &[u8]| vec![long(&[0x11, 0xFF, req[2], req[3], 0x42])]);
        let mut h = Hidpp::new(fake, 0xFF);
        let old = (SW_ID_FIRST..=SW_ID_LAST).map(|id| long(&[0x11, 0xFF, 3, 0x10 | id, 0xEE]));
        h.io.inbox.extend(old);
        assert_eq!(h.request(3, 1, &[]).unwrap()[0], 0x42);

        // one that comes before ours, for the first request or the second
        for nth in 0..2 {
            let mut n = 0;
            let fake = Fake::new(move |req: &[u8]| {
                let foreign = (n == nth).then(|| long(&[0x11, 0xFF, req[2], req[3], 0x09]));
                n += 1;
                let own = long(&[0x11, 0xFF, req[2], req[3], 0x04]);
                foreign.into_iter().chain([own]).collect()
            });
            let mut h = Hidpp::new(fake, 0xFF);
            assert_eq!(h.feature_index(0x8070).unwrap(), Some(4), "{nth}");
            let asked = h.io.written.len();
            assert_eq!(h.feature_index(0x8070).unwrap(), Some(4));
            assert_eq!(h.io.written.len(), asked, "kept");
        }

        // answers that never agree
        let mut n = 0;
        let fake = Fake::new(move |req: &[u8]| {
            n += 1;
            vec![long(&[0x11, 0xFF, req[2], req[3], n])]
        });
        let mut h = Hidpp::new(fake, 0xFF);
        assert!(matches!(h.feature_index(0x8070), Err(Error::Timeout)));
        assert_eq!(h.io.written.len(), 4);
    }

    #[test]
    fn request_times_out_and_maps_errors() {
        let mut h =
            Hidpp::new(Fake::new(|_: &[u8]| vec![]), 0xFF).with_timeout(Duration::from_millis(5));
        assert!(matches!(h.request(1, 0, &[]), Err(Error::Timeout)));

        // Only foreign traffic, endlessly (never WouldBlock): must still time out.
        struct Noisy;
        impl Read for Noisy {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                buf[..20].copy_from_slice(&long(&[0x11, 0xFF, 0x01, 0x01]));
                Ok(20)
            }
        }
        impl Write for Noisy {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut h = Hidpp::new(Noisy, 0xFF).with_timeout(Duration::from_millis(5));
        assert!(matches!(h.request(1, 0, &[]), Err(Error::Timeout)));

        let mut h = Hidpp::new(
            Fake::new(|req: &[u8]| vec![long(&[0x11, 0xFF, 0xFF, req[2], req[3], 0x07])]),
            0xFF,
        );
        assert!(matches!(h.request(1, 0, &[]), Err(Error::Hidpp20(0x07))));

        // HID++ 1.0 device answering the root ping.
        let mut h = Hidpp::new(
            Fake::new(|req: &[u8]| vec![vec![0x10, 0xFF, 0x8F, req[2], req[3], 0x01, 0x00]]),
            0xFF,
        );
        assert!(matches!(h.protocol_version(), Err(Error::Hidpp10(0x01))));
    }

    /// A HID++ 2.0 device with features root, 0x0001 at 1, 0x8070 at 2 (hidden, v4).
    fn fake_device(req: &[u8]) -> Vec<Vec<u8>> {
        let (idx, fn_sw) = (req[2], req[3]);
        let p = match (idx, fn_sw >> 4) {
            (0, 0) => match u16::from_be_bytes([req[4], req[5]]) {
                0x0001 => vec![1, 0, 0],
                0x8070 => vec![2, 0x40, 4],
                _ => vec![0, 0, 0],
            },
            (0, 1) => vec![4, 2, req[6]],
            (1, 0) => vec![2],
            (1, 1) => match req[4] {
                0 => vec![0x00, 0x00, 0x00, 0],
                1 => vec![0x00, 0x01, 0x00, 1],
                2 => vec![0x80, 0x70, 0x40, 4],
                _ => return vec![long(&[0x11, 0xFF, 0xFF, idx, fn_sw, 0x02])],
            },
            _ => return vec![long(&[0x11, 0xFF, 0xFF, idx, fn_sw, 0x07])],
        };
        let mut r = vec![0x11, 0xFF, idx, fn_sw];
        r.extend(p);
        vec![long(&r)]
    }

    #[test]
    fn root_and_feature_set() {
        let mut h = Hidpp::new(Fake::new(fake_device), 0xFF);
        assert_eq!(h.protocol_version().unwrap(), (4, 2));
        assert_eq!(h.feature_index(0x8070).unwrap(), Some(2));
        assert_eq!(h.feature_index(0x1234).unwrap(), None);
        let n = h.io.written.len();
        assert_eq!(h.feature_index(0x8070).unwrap(), Some(2), "cached");
        assert_eq!(h.io.written.len(), n);
        // getFeature request bytes: feature ID big-endian.
        let w = &h.io.written[1];
        assert_eq!(
            (&w[..3], w[3] >> 4, &w[4..6]),
            (&[0x11, 0xFF, 0x00][..], 0, &[0x80, 0x70][..])
        );

        assert!(matches!(
            h.call(0x1234, 0, &[]),
            Err(Error::FeatureMissing(0x1234))
        ));
        assert_eq!(
            h.features().unwrap(),
            vec![
                FeatureInfo {
                    index: 0,
                    id: 0x0000,
                    flags: 0,
                    version: 0
                },
                FeatureInfo {
                    index: 1,
                    id: 0x0001,
                    flags: 0,
                    version: 1
                },
                FeatureInfo {
                    index: 2,
                    id: 0x8070,
                    flags: 0x40,
                    version: 4
                },
            ]
        );
    }

    /// Read-only: prints the feature table of the first HID++ node with this VID:PID.
    /// `RGBGUI_HIDPP_ID=046D:C08D cargo test hidpp::tests::dump_feature_table -- --ignored --nocapture`
    #[test]
    #[cfg(target_os = "linux")]
    #[ignore = "needs hardware"]
    fn dump_feature_table() {
        let id = std::env::var("RGBGUI_HIDPP_ID")
            .unwrap_or("046D:C08D".into())
            .to_uppercase();
        let node = find_hidpp_node(&id).expect("no HID++ node with that VID:PID");
        println!("node {}", node.display());
        let mut h = Hidpp::new(open_hidraw(&node).unwrap(), DEVICE_INDEX_WIRED);
        println!("protocol {:?}", h.protocol_version().unwrap());
        for f in h.features().unwrap() {
            println!(
                "{:2} 0x{:04X} flags 0x{:02X} v{}",
                f.index, f.id, f.flags, f.version
            );
        }
    }

    /// The hidraw node of `vid:pid` (like "046D:C08D") whose descriptor is on the 0xFF00 page.
    #[cfg(target_os = "linux")]
    fn find_hidpp_node(id: &str) -> Option<std::path::PathBuf> {
        let (vid, pid) = id.split_once(':')?;
        let want = format!("0000{vid}:0000{pid}");
        for e in std::fs::read_dir("/sys/class/hidraw").ok()?.flatten() {
            let dev = e.path().join("device");
            let uevent = std::fs::read_to_string(dev.join("uevent")).unwrap_or_default();
            let desc = std::fs::read(dev.join("report_descriptor")).unwrap_or_default();
            if uevent.to_uppercase().contains(&want) && desc.starts_with(&[0x06, 0x00, 0xFF]) {
                return Some(std::path::Path::new("/dev").join(e.file_name()));
            }
        }
        None
    }
    #[test]
    fn decodes_notifications_only() {
        let mut want = [0u8; 16];
        want[..3].copy_from_slice(&[0x0E, 0xF3, 0x03]);
        // a G733 battery event (1F20 at index 8), as captured
        assert_eq!(
            decode_notification(&long(&[0x11, 0xFF, 0x08, 0x00, 0x0E, 0xF3, 0x03]), 0xFF),
            Some(Notification {
                feature_index: 8,
                event: 0,
                params: want
            })
        );
        let short = [0x10, 0xFF, 0x04, 0x10, 1, 2, 3];
        assert_eq!(
            decode_notification(&short, 0xFF).map(|n| (n.feature_index, n.event, n.params[2])),
            Some((4, 1, 3))
        );
        for r in [
            long(&[0x11, 0xFF, 0x08, 0x02, 1]),          // our reply
            long(&[0x11, 0xFF, 0x08, 0x01, 1]),          // the kernel's reply
            long(&[0x11, 0x01, 0x08, 0x00, 1]),          // another device
            long(&[0x11, 0xFF, 0xFF, 0x00, 0x02, 0x05]), // an error
            vec![0x10, 0xFF, 0x8F, 0x00, 0x00, 1, 0],
            vec![0x02, 0xE9, 0x00], // consumer volume key
            vec![0x07; 61],         // 0xFF13 report
            vec![0x11, 0xFF, 0x08],
            vec![],
        ] {
            assert_eq!(decode_notification(&r, 0xFF), None, "{r:02X?}");
        }
    }
}
