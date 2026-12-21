//! i2c-dev SMBus access to one fixed address, with the memory guard built in.
//!
//! Safety rules, enforced here so no driver can skip them:
//! - Adapters are found by name and PCI id, never by bus number, and nothing scans the bus.
//! - The address is bound once, in `open`, with `I2C_SLAVE`. `I2C_SLAVE_FORCE` is never used,
//!   so an address that a kernel driver owns fails with EBUSY.
//! - No transaction of any kind reaches 0x18–0x1F (DIMM thermal sensors), 0x30–0x37 (DDR4 SPD
//!   commands) or 0x50–0x57 (SPD EEPROMs). An SMBus read sends its command byte as a write first, so reads are refused too.
//! - The fd stays private, and only byte, byte-data, I2C-block and plain read/write transfers
//!   exist: no quick, no process call, no `I2C_RDWR`.

use super::ioctl;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const I2C_SLAVE: u32 = 0x0703;
const I2C_SMBUS: u32 = 0x0720;
const I2C_SMBUS_READ: u8 = 1;
const I2C_SMBUS_WRITE: u8 = 0;
const I2C_SMBUS_BYTE: u32 = 1;
const I2C_SMBUS_BYTE_DATA: u32 = 2;
const I2C_SMBUS_I2C_BLOCK_DATA: u32 = 8;
const BLOCK_MAX: usize = 32;

/// `union i2c_smbus_data`: byte at [0], block length at [0] and data from [1].
type SmbusData = [u8; BLOCK_MAX + 2];

/// `struct i2c_smbus_ioctl_data`
#[repr(C)]
struct SmbusIoctl {
    read_write: u8,
    command: u8,
    size: u32,
    data: *mut SmbusData,
}

/// Whether the guard lets any transaction reach `addr`.
pub const fn allowed(addr: u8) -> bool {
    matches!(addr, 0x08..=0x77) && !matches!(addr, 0x18..=0x1F | 0x30..=0x37 | 0x50..=0x57)
}

fn refuse(addr: u8) -> io::Result<()> {
    if allowed(addr) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("i2c address {addr:#04x} is off limits"),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PciId {
    pub vendor: u16,
    pub device: u16,
    pub subsystem_vendor: u16,
    pub subsystem_device: u16,
}

/// An i2c-dev adapter found in sysfs. Finding it opens nothing.
#[derive(Clone, Debug, PartialEq)]
pub struct Adapter {
    /// `/dev/i2c-N`. N changes between boots: match on `name` and `pci`.
    pub dev: PathBuf,
    /// For example `SMBus I801 adapter at 0000:00:1f.4` or `NVIDIA i2c adapter 1 at 1:00.0`.
    pub name: String,
    /// The PCI device the adapter belongs to, when it has one.
    pub pci: Option<PciId>,
}

pub fn adapters() -> Vec<Adapter> {
    adapters_in(Path::new("/sys"))
}

fn adapters_in(sys: &Path) -> Vec<Adapter> {
    let Ok(entries) = fs::read_dir(sys.join("class/i2c-dev")) else {
        return Vec::new();
    };
    let mut list: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let name = fs::read_to_string(e.path().join("name"))
                .ok()?
                .trim()
                .to_string();
            let pci = fs::canonicalize(e.path().join("device"))
                .ok()
                .and_then(|d| pci_id(d.parent()?));
            Some(Adapter {
                dev: Path::new("/dev").join(e.file_name()),
                name,
                pci,
            })
        })
        .collect();
    list.sort_by(|a, b| a.dev.cmp(&b.dev));
    list
}

fn pci_id(dir: &Path) -> Option<PciId> {
    let read = |f: &str| {
        let s = fs::read_to_string(dir.join(f)).ok()?;
        u16::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
    };
    Some(PciId {
        vendor: read("vendor")?,
        device: read("device")?,
        subsystem_vendor: read("subsystem_vendor")?,
        subsystem_device: read("subsystem_device")?,
    })
}

/// SMBus access to one address on one adapter.
pub struct I2c {
    file: File,
    addr: u8,
}

impl I2c {
    /// Binds `addr`, the one address the calling driver owns, on `adapter`.
    pub fn open(adapter: &Adapter, addr: u8) -> io::Result<Self> {
        refuse(addr)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&adapter.dev)?;
        // I2C_SLAVE takes the address as the argument itself, not a pointer.
        ioctl(&file, I2C_SLAVE, addr as usize as *mut u8)?;
        Ok(Self { file, addr })
    }

    pub fn read_byte(&self) -> io::Result<u8> {
        let mut d = [0; BLOCK_MAX + 2];
        self.smbus(I2C_SMBUS_READ, 0, I2C_SMBUS_BYTE, &mut d)?;
        Ok(d[0])
    }

    pub fn write_byte(&self, value: u8) -> io::Result<()> {
        self.smbus(
            I2C_SMBUS_WRITE,
            value,
            I2C_SMBUS_BYTE,
            &mut [0; BLOCK_MAX + 2],
        )
    }

    pub fn read_byte_data(&self, reg: u8) -> io::Result<u8> {
        let mut d = [0; BLOCK_MAX + 2];
        self.smbus(I2C_SMBUS_READ, reg, I2C_SMBUS_BYTE_DATA, &mut d)?;
        Ok(d[0])
    }

    pub fn write_byte_data(&self, reg: u8, value: u8) -> io::Result<()> {
        let mut d = [0; BLOCK_MAX + 2];
        d[0] = value;
        self.smbus(I2C_SMBUS_WRITE, reg, I2C_SMBUS_BYTE_DATA, &mut d)
    }

    pub fn read_i2c_block_data(&self, reg: u8, len: usize) -> io::Result<Vec<u8>> {
        let mut d = block(&vec![0; len])?;
        self.smbus(I2C_SMBUS_READ, reg, I2C_SMBUS_I2C_BLOCK_DATA, &mut d)?;
        let n = (d[0] as usize).min(BLOCK_MAX);
        Ok(d[1..=n].to_vec())
    }

    pub fn write_i2c_block_data(&self, reg: u8, data: &[u8]) -> io::Result<()> {
        self.smbus(
            I2C_SMBUS_WRITE,
            reg,
            I2C_SMBUS_I2C_BLOCK_DATA,
            &mut block(data)?,
        )
    }

    /// A plain read with no command byte: `S addr+R d0..dn P`, 1 to 32 bytes.
    /// Needs an adapter with I2C_FUNC_I2C (e.g. NVIDIA); SMBus-only adapters like i801 give EOPNOTSUPP.
    pub fn read(&self, buf: &mut [u8]) -> io::Result<()> {
        refuse(self.addr)?;
        if buf.is_empty() || buf.len() > BLOCK_MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("read length {} not in 1..=32", buf.len()),
            ));
        }
        let n = (&self.file).read(buf)?;
        if n != buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("short i2c read: {n} of {}", buf.len()),
            ));
        }
        Ok(())
    }

    /// A plain write with no command byte: `S addr+W d0..dn P`, 1 to 32 bytes.
    /// Needs an adapter with I2C_FUNC_I2C, like `read`.
    pub fn write(&self, data: &[u8]) -> io::Result<()> {
        refuse(self.addr)?;
        if data.is_empty() || data.len() > BLOCK_MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("write length {} not in 1..=32", data.len()),
            ));
        }
        let n = (&self.file).write(data)?;
        if n != data.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("short i2c write: {n} of {}", data.len()),
            ));
        }
        Ok(())
    }

    /// The only path to the bus besides `read` and `write`.
    fn smbus(
        &self,
        read_write: u8,
        command: u8,
        size: u32,
        data: &mut SmbusData,
    ) -> io::Result<()> {
        refuse(self.addr)?;
        let mut args = SmbusIoctl {
            read_write,
            command,
            size,
            data,
        };
        ioctl(&self.file, I2C_SMBUS, &mut args).map(drop)
    }
}

/// Block framing: length in byte 0, then the data.
fn block(data: &[u8]) -> io::Result<SmbusData> {
    if data.is_empty() || data.len() > BLOCK_MAX {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("block length {} not in 1..=32", data.len()),
        ));
    }
    let mut d = [0; BLOCK_MAX + 2];
    d[0] = data.len() as u8;
    d[1..=data.len()].copy_from_slice(data);
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORBIDDEN: [std::ops::RangeInclusive<u8>; 3] = [0x18..=0x1F, 0x30..=0x37, 0x50..=0x57];

    #[test]
    fn guard_allows_only_valid_unprotected_addresses() {
        for addr in 0..=u8::MAX {
            let expected =
                (0x08..=0x77).contains(&addr) && !FORBIDDEN.iter().any(|r| r.contains(&addr));
            assert_eq!(allowed(addr), expected, "{addr:#04x}");
        }
        assert!(allowed(0x27) && allowed(0x71));
    }

    #[test]
    fn open_refuses_forbidden_address_before_touching_any_file() {
        let missing = Adapter {
            dev: "/nonexistent/i2c-x".into(),
            name: "x".into(),
            pci: None,
        };
        for addr in FORBIDDEN.into_iter().flatten() {
            let err = I2c::open(&missing, addr).err().unwrap();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{addr:#04x}");
        }
        // an allowed address gets as far as opening the file
        assert_eq!(
            I2c::open(&missing, 0x27).err().unwrap().kind(),
            io::ErrorKind::NotFound
        );
    }

    /// Every transaction kind on every forbidden address fails in the guard. Without the
    /// guard the ioctl would reach /dev/null and fail with ENOTTY instead.
    #[test]
    fn every_transaction_on_forbidden_address_is_refused_without_ioctl() {
        let denied =
            |r: io::Result<()>| r.err().map(|e| e.kind()) == Some(io::ErrorKind::PermissionDenied);
        for addr in FORBIDDEN.into_iter().flatten() {
            let bus = I2c {
                file: File::open("/dev/null").unwrap(),
                addr,
            };
            assert!(denied(bus.read_byte().map(drop)));
            assert!(denied(bus.write_byte(0)));
            assert!(denied(bus.read_byte_data(0).map(drop)));
            assert!(denied(bus.write_byte_data(0, 0)));
            assert!(denied(bus.read_i2c_block_data(0, 4).map(drop)));
            assert!(denied(bus.write_i2c_block_data(0, &[1, 2])));
            assert!(denied(bus.read(&mut [0; 4])));
            assert!(denied(bus.write(&[1, 2, 3, 4])));
        }
        let bus = I2c {
            file: File::open("/dev/null").unwrap(),
            addr: 0x27,
        };
        assert_eq!(
            bus.write_byte_data(0, 0).unwrap_err().raw_os_error(),
            Some(libc::ENOTTY)
        );
        // /dev/null reads 0 bytes: the guard let it through to read()
        assert_eq!(
            bus.read(&mut [0; 4]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(
            bus.read(&mut [0; 33]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        // the fd is read-only: EBADF shows the guard let the write through to write()
        assert_eq!(
            bus.write(&[1, 2]).unwrap_err().raw_os_error(),
            Some(libc::EBADF)
        );
        assert_eq!(
            bus.write(&[0; 33]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn block_framing() {
        assert_eq!(&block(&[0xAA, 0xBB]).unwrap()[..4], &[2, 0xAA, 0xBB, 0]);
        assert!(block(&[]).is_err());
        assert!(block(&[0; 33]).is_err());
        assert_eq!(std::mem::size_of::<SmbusIoctl>(), 16);
    }

    #[test]
    fn adapters_read_sysfs_fixture() {
        let sys = std::env::temp_dir().join(format!("rgbgui-i2c-{}", std::process::id()));
        let pci = sys.join("devices/0000:00:1f.4");
        fs::create_dir_all(pci.join("i2c-21")).unwrap();
        for (f, v) in [
            ("vendor", "0x8086"),
            ("device", "0x7a23"),
            ("subsystem_vendor", "0x1458"),
            ("subsystem_device", "0x5001"),
        ] {
            fs::write(pci.join(f), format!("{v}\n")).unwrap();
        }
        let class = sys.join("class/i2c-dev/i2c-21");
        fs::create_dir_all(&class).unwrap();
        fs::write(class.join("name"), "SMBus I801 adapter at 0000:00:1f.4\n").unwrap();
        std::os::unix::fs::symlink(pci.join("i2c-21"), class.join("device")).unwrap();
        let list = adapters_in(&sys);
        fs::remove_dir_all(&sys).unwrap();
        assert_eq!(
            list,
            vec![Adapter {
                dev: "/dev/i2c-21".into(),
                name: "SMBus I801 adapter at 0000:00:1f.4".into(),
                pci: Some(PciId {
                    vendor: 0x8086,
                    device: 0x7a23,
                    subsystem_vendor: 0x1458,
                    subsystem_device: 0x5001
                }),
            }]
        );
    }

    /// Reads the live /sys only (opens no node). Run it alone, never all ignored tests:
    /// `cargo test transport::i2c::tests::print_live_adapters -- --exact --ignored --nocapture`
    #[test]
    #[ignore]
    fn print_live_adapters() {
        for a in adapters() {
            println!("{a:?}");
        }
    }
}
