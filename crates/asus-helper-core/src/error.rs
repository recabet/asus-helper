// SPDX-License-Identifier: GPL-3.0-or-later

use std::io;

use serde::{Deserialize, Serialize};

/// Errors produced by the hardware layer and by validation.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The machine does not expose the required kernel interface.
    #[error("{0} is not supported on this machine")]
    Unsupported(String),
    /// The value is malformed or outside the range the hardware reports.
    #[error("{0}")]
    Invalid(String),
    /// The request is valid but was refused by a safety guard. It can be
    /// repeated with `force` to override the guard.
    #[error("{0}")]
    Unsafe(String),
    /// The hardware (or another process) is busy; retry later.
    #[error("{0}")]
    Busy(String),
    /// Reading or writing a kernel file failed.
    #[error("{path}: {source}")]
    Io {
        path: String,
        #[source]
        source: io::Error,
    },
    /// The configuration file could not be read, parsed or written.
    #[error("configuration: {0}")]
    Config(String),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Coarse error class carried over IPC so clients can react (for example by
/// offering `--force` after an [`ErrorKind::Unsafe`] refusal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Unsupported,
    Invalid,
    Unsafe,
    Busy,
    Io,
    Config,
    Other,
}

impl Error {
    pub fn io(path: impl Into<String>, source: io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }

    pub fn invalid(msg: impl Into<String>) -> Self {
        Error::Invalid(msg.into())
    }

    pub fn kind(&self) -> ErrorKind {
        match self {
            Error::Unsupported(_) => ErrorKind::Unsupported,
            Error::Invalid(_) => ErrorKind::Invalid,
            Error::Unsafe(_) => ErrorKind::Unsafe,
            Error::Busy(_) => ErrorKind::Busy,
            Error::Io { .. } => ErrorKind::Io,
            Error::Config(_) => ErrorKind::Config,
            Error::Other(_) => ErrorKind::Other,
        }
    }

    /// The raw OS error number when this is an I/O error.
    pub fn errno(&self) -> Option<i32> {
        match self {
            Error::Io { source, .. } => source.raw_os_error(),
            _ => None,
        }
    }
}

/// `EBUSY`: returned by asus-armoury for PPT writes that need an active fan
/// curve, and for dGPU changes while the device is in use.
pub const EBUSY: i32 = 16;
/// `EINVAL`
pub const EINVAL: i32 = 22;
/// `ENODEV`
pub const ENODEV: i32 = 19;
