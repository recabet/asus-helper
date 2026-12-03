// SPDX-License-Identifier: GPL-3.0-or-later

//! asus-helper core: the sysfs hardware layer, configuration model, validation
//! and the IPC types shared by the daemon, the CLI and the GUI.
//!
//! Every hardware access goes through [`sysfs::SysFs`], which maps absolute
//! paths such as `/sys/class/hwmon` below a configurable root. Pointing the
//! root at a temporary directory (see [`fake`]) makes the whole stack testable
//! without touching the real machine.

pub mod attrs;
pub mod aura;
pub mod config;
pub mod devices;
pub mod error;
pub mod fake;
pub mod fan;
pub mod gpu;
pub mod gpu_clocks;
pub mod hwmon;
pub mod ipc;
pub mod keyboard;
pub mod nvml;
pub mod power;
pub mod profile;
pub mod rapl;
pub mod ratelimit;
pub mod report;
pub mod sysfs;

pub use error::{Error, Result};
pub use sysfs::SysFs;

/// Version of the workspace, reported by the daemon in its status.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
