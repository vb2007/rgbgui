//! The kernel's own device events (uevents) over netlink: what `udevadm monitor --kernel`
//! shows. Listening opens no device node.

use std::fs::File;
use std::io;
use std::os::fd::FromRawFd;

/// The multicast group the kernel sends its events to (udev's own events use group 2).
const KERNEL_GROUP: u32 = 1;

/// A socket that gives one event per read. Only root can send to it besides the kernel. A read
/// fails with `ENOBUFS` when events were lost because they weren't read in time; the next one
/// works again.
pub fn open() -> io::Result<File> {
    let kind = libc::SOCK_RAW | libc::SOCK_CLOEXEC;
    // SAFETY: no pointers are passed.
    let fd = unsafe { libc::socket(libc::AF_NETLINK, kind, libc::NETLINK_KOBJECT_UEVENT) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a new descriptor that nothing else owns.
    let socket = unsafe { File::from_raw_fd(fd) };
    // SAFETY: `sockaddr_nl` is plain integers, so all zeros is a valid value.
    let mut address: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    address.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    address.nl_groups = KERNEL_GROUP;
    let len = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
    // SAFETY: `address` is a valid `sockaddr_nl` of `len` bytes.
    if unsafe { libc::bind(fd, (&raw const address).cast(), len) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}

/// The value of `key` in an event: `add@/devices/…`, then `KEY=value` texts, all NUL-separated.
pub fn field<'a>(event: &'a [u8], key: &str) -> Option<&'a str> {
    event.split(|&b| b == 0).find_map(|text| {
        let (k, value) = std::str::from_utf8(text).ok()?.split_once('=')?;
        (k == key).then_some(value)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_socket_opens_without_root() {
        open().unwrap();
    }

    #[test]
    fn fields_are_matched_by_their_whole_key() {
        let event = b"add@/devices/a\0ACTION=add\0POWER_SUPPLY_STATUS=Full\0STATUS=a=b\0";
        assert_eq!(field(event, "ACTION"), Some("add"));
        assert_eq!(field(event, "STATUS"), Some("a=b"));
        assert_eq!(field(event, "SUBSYSTEM"), None);
        assert_eq!(field(b"", "ACTION"), None);
    }
}
