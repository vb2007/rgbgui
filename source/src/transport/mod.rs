//! Shared transports: std file I/O plus Linux ioctls through `libc`.

pub mod hidraw;
pub mod i2c;
pub mod uevent;

use std::io;
use std::os::fd::AsRawFd;

const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

/// Linux `_IOC(dir, type, nr, size)` in the asm-generic layout (x86, arm).
const fn ioc(dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
    assert!(size < 1 << 14);
    (dir << 30) | ((size as u32) << 16) | ((ty as u32) << 8) | nr as u32
}

/// Runs one ioctl and turns -1 into the errno.
fn ioctl<T>(fd: &impl AsRawFd, request: u32, arg: *mut T) -> io::Result<libc::c_int> {
    // SAFETY: callers pass a request whose encoded size matches what `arg` points to.
    let ret = unsafe { libc::ioctl(fd.as_raw_fd(), request as libc::Ioctl, arg) };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioc_matches_kernel_headers() {
        // HIDIOCGRDESCSIZE = _IOR('H', 0x01, int)
        assert_eq!(ioc(IOC_READ, b'H', 0x01, 4), 0x8004_4801);
        // HIDIOCSFEATURE(64) = _IOC(_IOC_WRITE|_IOC_READ, 'H', 0x06, 64)
        assert_eq!(ioc(IOC_WRITE | IOC_READ, b'H', 0x06, 64), 0xC040_4806);
    }
}
