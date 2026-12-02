// SPDX-License-Identifier: GPL-3.0-or-later

//! asus-helper daemon: the only component that writes to the hardware.
//!
//! [`Daemon`] holds the state machine; [`server`] exposes it on a Unix
//! socket. The split keeps the hardware logic testable without sockets or
//! threads, and lets integration tests run a complete server in-process.

pub mod boot;
pub mod daemon;
pub mod logind;
pub mod server;
pub mod telemetry;

pub use daemon::{Daemon, Options, Report};
pub use server::{start, ServerHandle, ServerOptions};
