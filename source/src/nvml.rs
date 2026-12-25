//! NVIDIA's NVML (`libnvidia-ml.so.1`, shipped with the driver), loaded at run time with
//! `dlopen` (#185), so the app still runs where the NVIDIA driver isn't installed. The `Api`
//! trait is read-only; the two fan writes are inherent methods on `Nvml`, used only by the fan
//! helper (`rgbgui-fand`, #195), which runs as root.
//!
//! Prototypes follow NVIDIA's `nvml.h` (NVML 13.5); every symbol used is exported by driver
//! 620.85. A GPU is named by its PCI bus id, as `/proc/driver/nvidia/gpus` lists it
//! (`0000:01:00.0`), never by NVML's index.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::io;

/// `nvmlReturn_t`, a C enum.
type Ret = c_int;
type Handle = *mut c_void;
const SUCCESS: Ret = 0;
const ERROR_NOT_SUPPORTED: Ret = 3;
const TEMPERATURE_GPU: c_uint = 0;
/// `NVML_DEVICE_NAME_V2_BUFFER_SIZE`.
const NAME_SIZE: usize = 96;
const SONAME: &CStr = c"libnvidia-ml.so.1";

/// `nvmlFanSpeedInfo_v1_t`.
#[repr(C)]
struct FanSpeedInfo {
    version: c_uint,
    fan: c_uint,
    speed: c_uint,
}
/// `NVML_STRUCT_VERSION(FanSpeedInfo, 1)`.
const FAN_SPEED_INFO_V1: c_uint = size_of::<FanSpeedInfo>() as c_uint | 1 << 24;

type Get = unsafe extern "C" fn(Handle, *mut c_uint) -> Ret;
type GetFan = unsafe extern "C" fn(Handle, c_uint, *mut c_uint) -> Ret;

/// The NVML calls the app makes. A trait, so tests run on a fake.
pub trait Api: Send {
    fn name(&self, gpu: &str) -> io::Result<String>;
    /// GPU core temperature in °C.
    fn temperature(&self, gpu: &str) -> io::Result<u32>;
    /// `Unsupported` for a fanless card, or a driver without the call.
    fn num_fans(&self, gpu: &str) -> io::Result<u32>;
    /// The fan speed in % of the card's maximum noise-tolerance speed (can pass 100). NVIDIA
    /// documents it as intended, not measured: a blocked fan may still read its intended speed.
    /// On an RTX 4060 Ti (fan 0, driver 620.85.02) it isn't simply the target: set to 100 %, it
    /// climbed from 30 to 96 % over 10 s (#195). A blocked fan wasn't tried.
    fn fan_duty(&self, gpu: &str, fan: u32) -> io::Result<u32>;
    /// The fan speed in RPM, with `fan_duty`'s caveat; it climbed along with it there, from 1055
    /// to 3379 RPM.
    fn fan_rpm(&self, _gpu: &str, _fan: u32) -> io::Result<u32> {
        Err(unsupported())
    }
    fn target_fan_duty(&self, _gpu: &str, _fan: u32) -> io::Result<u32> {
        Err(unsupported())
    }
    /// The lowest and highest duty the card accepts, in %.
    fn min_max_fan_duty(&self, _gpu: &str) -> io::Result<(u32, u32)> {
        Err(unsupported())
    }
    /// `nvmlFanControlPolicy_t`: 0 automatic, 1 manual.
    fn fan_policy(&self, _gpu: &str, _fan: u32) -> io::Result<u32> {
        Err(unsupported())
    }
}

fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "not supported")
}

/// A loaded and initialised NVML. Dropping it calls `nvmlShutdown`; the library stays mapped.
pub struct Nvml {
    shutdown: unsafe extern "C" fn() -> Ret,
    error_string: unsafe extern "C" fn(Ret) -> *const c_char,
    by_bus_id: unsafe extern "C" fn(*const c_char, *mut Handle) -> Ret,
    name: unsafe extern "C" fn(Handle, *mut c_char, c_uint) -> Ret,
    temperature: unsafe extern "C" fn(Handle, c_uint, *mut c_uint) -> Ret,
    // Optional: older drivers lack them (R470 has no nvmlDeviceGetNumFans), and the
    // temperature still shows. The last four are for #75's helper's limits; see
    // `Api::fan_duty` on how far the speeds are measurements.
    num_fans: Option<Get>,
    fan_speed: Option<GetFan>,
    fan_rpm: Option<unsafe extern "C" fn(Handle, *mut FanSpeedInfo) -> Ret>,
    target_fan_speed: Option<GetFan>,
    min_max_fan_speed: Option<unsafe extern "C" fn(Handle, *mut c_uint, *mut c_uint) -> Ret>,
    fan_control_policy: Option<GetFan>,
    // The fan helper's writes (#195). `nvmlDeviceSetFanSpeed_v2` switches the fan to manual;
    // `nvmlDeviceSetDefaultFanSpeed_v2` hands it back to the driver's own control.
    set_fan_speed: Option<unsafe extern "C" fn(Handle, c_uint, c_uint) -> Ret>,
    set_default_fan_speed: Option<unsafe extern "C" fn(Handle, c_uint) -> Ret>,
}

// SAFETY: NVML is thread-safe, and `Nvml` holds only function pointers into it.
unsafe impl Send for Nvml {}

/// Loads and initialises NVML. `NotFound` when the library is missing, `Unsupported` when it
/// lacks a required symbol (too old).
pub fn load() -> io::Result<Nvml> {
    load_from(SONAME)
}

fn load_from(soname: &CStr) -> io::Result<Nvml> {
    // SAFETY: a fixed soname, never a path from the environment; never closed.
    let lib = unsafe { libc::dlopen(soname.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if lib.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} not found", soname.to_string_lossy()),
        ));
    }
    // SAFETY (for every symbol below): each type is its `nvml.h` prototype.
    let init: unsafe extern "C" fn() -> Ret = unsafe { need(lib, c"nvmlInit_v2")? };
    let nvml = unsafe {
        Nvml {
            shutdown: need(lib, c"nvmlShutdown")?,
            error_string: need(lib, c"nvmlErrorString")?,
            by_bus_id: need(lib, c"nvmlDeviceGetHandleByPciBusId_v2")?,
            name: need(lib, c"nvmlDeviceGetName")?,
            temperature: need(lib, c"nvmlDeviceGetTemperature")?,
            num_fans: sym(lib, c"nvmlDeviceGetNumFans"),
            fan_speed: sym(lib, c"nvmlDeviceGetFanSpeed_v2"),
            fan_rpm: sym(lib, c"nvmlDeviceGetFanSpeedRPM"),
            target_fan_speed: sym(lib, c"nvmlDeviceGetTargetFanSpeed"),
            min_max_fan_speed: sym(lib, c"nvmlDeviceGetMinMaxFanSpeed"),
            fan_control_policy: sym(lib, c"nvmlDeviceGetFanControlPolicy_v2"),
            set_fan_speed: sym(lib, c"nvmlDeviceSetFanSpeed_v2"),
            set_default_fan_speed: sym(lib, c"nvmlDeviceSetDefaultFanSpeed_v2"),
        }
    };
    // Checked by hand: on failure there is no init to undo, so `nvml` must not drop into Shutdown.
    let r = unsafe { init() };
    if r != SUCCESS {
        let e = nvml.error(r);
        std::mem::forget(nvml);
        return Err(io::Error::other(format!("nvmlInit_v2: {e}")));
    }
    Ok(nvml)
}

/// # Safety
/// `T` must be the symbol's real function pointer type.
unsafe fn sym<T>(lib: *mut c_void, name: &CStr) -> Option<T> {
    assert_eq!(size_of::<T>(), size_of::<*mut c_void>());
    let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
    // SAFETY: the caller names the type; a fn pointer and a data pointer have one size here.
    (!p.is_null()).then(|| unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
}

/// # Safety
/// As for [`sym`].
unsafe fn need<T>(lib: *mut c_void, name: &CStr) -> io::Result<T> {
    unsafe { sym(lib, name) }.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "NVML too old: {} missing; update the NVIDIA driver",
                name.to_string_lossy()
            ),
        )
    })
}

impl Nvml {
    fn error(&self, r: Ret) -> io::Error {
        // SAFETY: nvmlErrorString returns a static string, or null for an unknown code.
        let p = unsafe { (self.error_string)(r) };
        let msg = if p.is_null() {
            format!("NVML error {r}")
        } else {
            unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
        };
        let kind = if r == ERROR_NOT_SUPPORTED {
            io::ErrorKind::Unsupported
        } else {
            io::ErrorKind::Other
        };
        io::Error::new(kind, msg)
    }

    fn check(&self, r: Ret) -> io::Result<()> {
        if r == SUCCESS {
            Ok(())
        } else {
            Err(self.error(r))
        }
    }

    fn device(&self, gpu: &str) -> io::Result<Handle> {
        let id = CString::new(gpu).map_err(|_| io::Error::other("bus id has a NUL"))?;
        let mut h: Handle = std::ptr::null_mut();
        self.check(unsafe { (self.by_bus_id)(id.as_ptr(), &mut h) })?;
        Ok(h)
    }

    /// One `unsigned int` out-parameter from the GPU `gpu`.
    fn get(&self, gpu: &str, f: impl FnOnce(Handle, *mut c_uint) -> Ret) -> io::Result<u32> {
        let h = self.device(gpu)?;
        let mut v: c_uint = 0;
        self.check(f(h, &mut v))?;
        Ok(v)
    }
}

// SAFETY (for every call below): a handle from `device`, and out-pointers to live locals.
impl Api for Nvml {
    fn name(&self, gpu: &str) -> io::Result<String> {
        let h = self.device(gpu)?;
        let mut buf = [0 as c_char; NAME_SIZE];
        self.check(unsafe { (self.name)(h, buf.as_mut_ptr(), NAME_SIZE as c_uint) })?;
        // The buffer is zeroed and NVML writes a terminated string shorter than it.
        Ok(unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned())
    }
    fn temperature(&self, gpu: &str) -> io::Result<u32> {
        self.get(gpu, |h, v| unsafe {
            (self.temperature)(h, TEMPERATURE_GPU, v)
        })
    }
    fn num_fans(&self, gpu: &str) -> io::Result<u32> {
        let f = self.num_fans.ok_or_else(unsupported)?;
        self.get(gpu, |h, v| unsafe { f(h, v) })
    }
    fn fan_duty(&self, gpu: &str, fan: u32) -> io::Result<u32> {
        let f = self.fan_speed.ok_or_else(unsupported)?;
        self.get(gpu, |h, v| unsafe { f(h, fan, v) })
    }
    fn fan_rpm(&self, gpu: &str, fan: u32) -> io::Result<u32> {
        let f = self.fan_rpm.ok_or_else(unsupported)?;
        let h = self.device(gpu)?;
        let mut info = FanSpeedInfo {
            version: FAN_SPEED_INFO_V1,
            fan,
            speed: 0,
        };
        self.check(unsafe { f(h, &mut info) })?;
        Ok(info.speed)
    }
    fn target_fan_duty(&self, gpu: &str, fan: u32) -> io::Result<u32> {
        let f = self.target_fan_speed.ok_or_else(unsupported)?;
        self.get(gpu, |h, v| unsafe { f(h, fan, v) })
    }
    fn min_max_fan_duty(&self, gpu: &str) -> io::Result<(u32, u32)> {
        let f = self.min_max_fan_speed.ok_or_else(unsupported)?;
        let h = self.device(gpu)?;
        let (mut lo, mut hi): (c_uint, c_uint) = (0, 0);
        self.check(unsafe { f(h, &mut lo, &mut hi) })?;
        Ok((lo, hi))
    }
    fn fan_policy(&self, gpu: &str, fan: u32) -> io::Result<u32> {
        let f = self.fan_control_policy.ok_or_else(unsupported)?;
        self.get(gpu, |h, v| unsafe { f(h, fan, v) })
    }
}

/// The fan helper's writes. Not on `Api`: the app's readout never writes.
impl Nvml {
    /// `nvmlDeviceSetFanSpeed_v2(device, fan, percent)`: the fan goes to manual at `percent`.
    /// Needs root with CAP_SYS_ADMIN (else NVML_ERROR_NO_PERMISSION).
    pub fn set_fan_duty(&self, gpu: &str, fan: u32, percent: u32) -> io::Result<()> {
        let f = self.set_fan_speed.ok_or_else(unsupported)?;
        let h = self.device(gpu)?;
        // SAFETY: a handle from `device`; plain integer arguments.
        self.check(unsafe { f(h, fan, percent) })
    }

    /// `nvmlDeviceSetDefaultFanSpeed_v2(device, fan)`: back to the driver's own control.
    pub fn set_default_fan_duty(&self, gpu: &str, fan: u32) -> io::Result<()> {
        let f = self.set_default_fan_speed.ok_or_else(unsupported)?;
        let h = self.device(gpu)?;
        // SAFETY: a handle from `device`; a plain integer argument.
        self.check(unsafe { f(h, fan) })
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        // SAFETY: only an `Nvml` whose init succeeded is ever dropped.
        unsafe { (self.shutdown)() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_library_is_not_found() {
        let e = load_from(c"libnvidia-ml-rgbgui-test-missing.so.1")
            .err()
            .expect("no such library");
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn fan_speed_info_matches_nvml_h() {
        assert_eq!(size_of::<FanSpeedInfo>(), 12);
        assert_eq!(FAN_SPEED_INFO_V1, 0x0100_000C);
    }

    /// Loads the real NVML and prints this machine's GPU readings. Read-only: compare with
    /// `nvidia-smi --query-gpu=temperature.gpu,fan.speed --format=csv`.
    #[test]
    #[ignore]
    fn prints_this_machine() {
        let n = load().unwrap();
        for e in std::fs::read_dir("/proc/driver/nvidia/gpus").unwrap() {
            let gpu = e.unwrap().file_name().into_string().unwrap();
            println!("{gpu}: {:?}, {:?} °C", n.name(&gpu), n.temperature(&gpu));
            println!("  min/max duty {:?}", n.min_max_fan_duty(&gpu));
            for fan in 0..n.num_fans(&gpu).unwrap_or(0) {
                println!(
                    "  fan {fan}: duty {:?} %, rpm {:?}, target {:?}, policy {:?}",
                    n.fan_duty(&gpu, fan),
                    n.fan_rpm(&gpu, fan),
                    n.target_fan_duty(&gpu, fan),
                    n.fan_policy(&gpu, fan)
                );
            }
        }
    }
}
