// SPDX-License-Identifier: GPL-3.0-or-later

//! The NVIDIA Management Library (`libnvidia-ml.so.1`), loaded at run time.
//!
//! Loading it with `dlopen` instead of linking keeps asus-helper working on
//! machines without the NVIDIA driver. Only the handful of functions needed
//! for clock tuning are looked up.
//!
//! Every [`ClockBackend`] call initialises NVML, does its work and shuts
//! NVML down again, so that the daemon never keeps `/dev/nvidia*` open: an
//! open handle would show up as a user of the dGPU and block Eco mode.
//! Initialising NVML wakes a runtime-suspended GPU, so callers must check
//! that the GPU is awake first.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::fmt;

use crate::error::{Error, Result};
use crate::gpu_clocks::{ClockBackend, ClockReading, ClockTarget, LOCK_FLOOR_MHZ};

const LIBRARY: &CStr = c"libnvidia-ml.so.1";

type Ret = c_uint;
type Device = *mut c_void;

const NVML_SUCCESS: Ret = 0;
const NVML_ERROR_NOT_SUPPORTED: Ret = 3;
const NVML_ERROR_NO_PERMISSION: Ret = 4;
const NVML_CLOCK_GRAPHICS: c_uint = 0;

/// The functions asus-helper uses, resolved once.
#[derive(Clone, Copy)]
struct Api {
    init: unsafe extern "C" fn() -> Ret,
    shutdown: unsafe extern "C" fn() -> Ret,
    error_string: unsafe extern "C" fn(Ret) -> *const c_char,
    handle_by_pci: unsafe extern "C" fn(*const c_char, *mut Device) -> Ret,
    gpc_offset: unsafe extern "C" fn(Device, *mut c_int) -> Ret,
    mem_offset: unsafe extern "C" fn(Device, *mut c_int) -> Ret,
    gpc_offset_range: unsafe extern "C" fn(Device, *mut c_int, *mut c_int) -> Ret,
    mem_offset_range: unsafe extern "C" fn(Device, *mut c_int, *mut c_int) -> Ret,
    set_gpc_offset: unsafe extern "C" fn(Device, c_int) -> Ret,
    set_mem_offset: unsafe extern "C" fn(Device, c_int) -> Ret,
    max_clock: unsafe extern "C" fn(Device, c_uint, *mut c_uint) -> Ret,
    supported_mem_clocks: unsafe extern "C" fn(Device, *mut c_uint, *mut c_uint) -> Ret,
    supported_gfx_clocks: unsafe extern "C" fn(Device, c_uint, *mut c_uint, *mut c_uint) -> Ret,
    lock_clocks: unsafe extern "C" fn(Device, c_uint, c_uint) -> Ret,
    reset_locked_clocks: unsafe extern "C" fn(Device) -> Ret,
}

/// A loaded `libnvidia-ml.so.1`. The library stays loaded for the life of
/// the process.
pub struct Nvml {
    api: Api,
}

impl fmt::Debug for Nvml {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Nvml")
    }
}

// SAFETY: `Api` only holds function pointers into the library, which is
// never unloaded; NVML itself is documented as thread-safe.
unsafe impl Send for Nvml {}
unsafe impl Sync for Nvml {}

/// Look a symbol up and reinterpret it as a function pointer of type `T`.
///
/// # Safety
/// `T` must be the function pointer type matching the symbol's C signature.
unsafe fn symbol<T: Copy>(lib: *mut c_void, name: &CStr) -> Result<T> {
    debug_assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
    let ptr = libc::dlsym(lib, name.as_ptr());
    if ptr.is_null() {
        return Err(Error::Unsupported(format!(
            "GPU clock tuning ({} lacks {})",
            LIBRARY.to_string_lossy(),
            name.to_string_lossy()
        )));
    }
    Ok(std::mem::transmute_copy::<*mut c_void, T>(&ptr))
}

impl Nvml {
    /// Load the library. Fails with [`Error::Unsupported`] where the NVIDIA
    /// driver is not installed. Touches no device.
    pub fn load() -> Result<Nvml> {
        // SAFETY: plain dlopen/dlsym; every symbol is cast to the signature
        // documented in nvml.h.
        unsafe {
            let lib = libc::dlopen(LIBRARY.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if lib.is_null() {
                return Err(Error::Unsupported(format!(
                    "GPU clock tuning ({} not found; is the NVIDIA driver installed?)",
                    LIBRARY.to_string_lossy()
                )));
            }
            let api = Api {
                init: symbol(lib, c"nvmlInit_v2")?,
                shutdown: symbol(lib, c"nvmlShutdown")?,
                error_string: symbol(lib, c"nvmlErrorString")?,
                handle_by_pci: symbol(lib, c"nvmlDeviceGetHandleByPciBusId_v2")?,
                gpc_offset: symbol(lib, c"nvmlDeviceGetGpcClkVfOffset")?,
                mem_offset: symbol(lib, c"nvmlDeviceGetMemClkVfOffset")?,
                gpc_offset_range: symbol(lib, c"nvmlDeviceGetGpcClkMinMaxVfOffset")?,
                mem_offset_range: symbol(lib, c"nvmlDeviceGetMemClkMinMaxVfOffset")?,
                set_gpc_offset: symbol(lib, c"nvmlDeviceSetGpcClkVfOffset")?,
                set_mem_offset: symbol(lib, c"nvmlDeviceSetMemClkVfOffset")?,
                max_clock: symbol(lib, c"nvmlDeviceGetMaxClockInfo")?,
                supported_mem_clocks: symbol(lib, c"nvmlDeviceGetSupportedMemoryClocks")?,
                supported_gfx_clocks: symbol(lib, c"nvmlDeviceGetSupportedGraphicsClocks")?,
                lock_clocks: symbol(lib, c"nvmlDeviceSetGpuLockedClocks")?,
                reset_locked_clocks: symbol(lib, c"nvmlDeviceResetGpuLockedClocks")?,
            };
            Ok(Nvml { api })
        }
    }

    fn describe(&self, ret: Ret) -> String {
        // SAFETY: nvmlErrorString returns a static NUL-terminated string.
        let text = unsafe { (self.api.error_string)(ret) };
        if text.is_null() {
            format!("NVML error {ret}")
        } else {
            unsafe { CStr::from_ptr(text) }
                .to_string_lossy()
                .into_owned()
        }
    }

    fn check(&self, ret: Ret, what: &str) -> Result<()> {
        match ret {
            NVML_SUCCESS => Ok(()),
            NVML_ERROR_NOT_SUPPORTED => Err(Error::Unsupported(format!(
                "{what} on this GPU ({})",
                self.describe(ret)
            ))),
            NVML_ERROR_NO_PERMISSION => Err(Error::Other(format!(
                "{what}: {} (the daemon needs to run as root)",
                self.describe(ret)
            ))),
            _ => Err(Error::Other(format!("{what}: {}", self.describe(ret)))),
        }
    }

    /// Run `f` between nvmlInit and nvmlShutdown with the device at `pci`.
    fn session<T>(&self, pci: &str, f: impl FnOnce(&Self, Device) -> Result<T>) -> Result<T> {
        let bus_id =
            CString::new(pci).map_err(|_| Error::invalid(format!("bad PCI address {pci:?}")))?;
        // SAFETY: calls follow nvml.h; the handle is only used inside the
        // session and NVML is shut down on every path.
        unsafe {
            self.check((self.api.init)(), "initialising NVML")?;
            let mut device: Device = std::ptr::null_mut();
            let result = self
                .check(
                    (self.api.handle_by_pci)(bus_id.as_ptr(), &mut device),
                    &format!("finding the GPU at {pci}"),
                )
                .and_then(|()| f(self, device));
            (self.api.shutdown)();
            result
        }
    }

    /// Lowest supported graphics clock at the highest memory clock.
    ///
    /// # Safety
    /// `device` must be a valid handle of the current session.
    unsafe fn min_core_clock(&self, device: Device) -> Option<u32> {
        let mut mem = [0 as c_uint; 32];
        let mut count = mem.len() as c_uint;
        if (self.api.supported_mem_clocks)(device, &mut count, mem.as_mut_ptr()) != NVML_SUCCESS {
            return None;
        }
        let top = *mem[..(count as usize).min(mem.len())].iter().max()?;
        let mut gfx = vec![0 as c_uint; 1024];
        let mut count = gfx.len() as c_uint;
        if (self.api.supported_gfx_clocks)(device, top, &mut count, gfx.as_mut_ptr())
            != NVML_SUCCESS
        {
            return None;
        }
        gfx[..(count as usize).min(gfx.len())]
            .iter()
            .copied()
            .filter(|c| *c > 0)
            .min()
    }
}

impl ClockBackend for Nvml {
    fn read(&self, pci: &str) -> Result<ClockReading> {
        self.session(pci, |nvml, device| {
            let api = &nvml.api;
            let (mut core, mut mem) = (0, 0);
            let (mut core_lo, mut core_hi, mut mem_lo, mut mem_hi) = (0, 0, 0, 0);
            let mut max = 0;
            // SAFETY: valid handle, out-pointers to locals.
            unsafe {
                nvml.check(
                    (api.gpc_offset)(device, &mut core),
                    "reading the core clock offset",
                )?;
                nvml.check(
                    (api.mem_offset)(device, &mut mem),
                    "reading the memory clock offset",
                )?;
                nvml.check(
                    (api.gpc_offset_range)(device, &mut core_lo, &mut core_hi),
                    "reading the core clock offset range",
                )?;
                nvml.check(
                    (api.mem_offset_range)(device, &mut mem_lo, &mut mem_hi),
                    "reading the memory clock offset range",
                )?;
                nvml.check(
                    (api.max_clock)(device, NVML_CLOCK_GRAPHICS, &mut max),
                    "reading the maximum core clock",
                )?;
                // The reported maximum includes the current offset.
                let stock_max = i64::from(max) - i64::from(core);
                Ok(ClockReading {
                    core_offset: core,
                    mem_offset: mem,
                    core_offset_range: (core_lo, core_hi),
                    mem_offset_range: (mem_lo, mem_hi),
                    max_core_clock: stock_max.clamp(0, i64::from(u32::MAX)) as u32,
                    min_core_clock: nvml.min_core_clock(device).unwrap_or(LOCK_FLOOR_MHZ),
                })
            }
        })
    }

    fn apply(&self, pci: &str, target: &ClockTarget) -> Result<()> {
        self.session(pci, |nvml, device| {
            let api = &nvml.api;
            // SAFETY: valid handle.
            unsafe {
                nvml.check(
                    (api.set_gpc_offset)(device, target.core_offset),
                    "setting the core clock offset",
                )?;
                nvml.check(
                    (api.set_mem_offset)(device, target.mem_offset),
                    "setting the memory clock offset",
                )?;
                match target.lock {
                    Some((min, max)) => nvml.check(
                        (api.lock_clocks)(device, min, max),
                        "locking the core clock range",
                    ),
                    // A GPU that cannot lock clocks has nothing to unlock.
                    None => match (api.reset_locked_clocks)(device) {
                        NVML_ERROR_NOT_SUPPORTED => Ok(()),
                        ret => nvml.check(ret, "unlocking the core clock"),
                    },
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Loading only resolves symbols; no device is opened. Machines without
    /// the NVIDIA driver must get a clean "unsupported".
    #[test]
    fn loads_or_reports_unsupported() {
        match Nvml::load() {
            Ok(nvml) => assert_eq!(format!("{nvml:?}"), "Nvml"),
            Err(e) => {
                assert!(matches!(e, Error::Unsupported(_)), "{e}");
                // With the driver installed every symbol must be found.
                assert!(!e.to_string().contains(" lacks "), "{e}");
            }
        }
    }
}
