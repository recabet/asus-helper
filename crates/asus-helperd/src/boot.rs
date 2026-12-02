// SPDX-License-Identifier: GPL-3.0-or-later

//! Start-up plumbing: waiting for the kernel drivers and telling systemd
//! when the daemon is ready.
//!
//! The daemon discovers its hardware interfaces once, at startup. Early in
//! the boot the ASUS platform drivers may still be loading, so discovery has
//! to wait until their sysfs files have appeared and stopped changing.

use std::ffi::OsStr;
use std::io;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::time::{Duration, Instant};

use asus_helper_core::attrs::{ARMOURY_DIR, LEGACY_DIR};
use asus_helper_core::fan::{HWMON_CURVES, HWMON_FANS};
use asus_helper_core::keyboard::KBD_LED;
use asus_helper_core::{hwmon, SysFs};

const POLL: Duration = Duration::from_millis(250);
/// Unchanged polls required before the interfaces count as settled.
const STABLE_POLLS: u32 = 3;

/// What exists right now. Compared between polls, never interpreted.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    platform: bool,
    armoury_attrs: usize,
    profile: bool,
    fans: bool,
    curves: bool,
    keyboard: bool,
}

fn look(fs: &SysFs) -> Seen {
    Seen {
        platform: fs.is_dir(LEGACY_DIR),
        armoury_attrs: fs.list_dir(ARMOURY_DIR).map_or(0, |names| names.len()),
        profile: fs.exists(asus_helper_core::profile::PLATFORM_PROFILE),
        fans: hwmon::find(fs, HWMON_FANS).is_some(),
        curves: hwmon::find(fs, HWMON_CURVES).is_some(),
        keyboard: fs.is_dir(KBD_LED),
    }
}

impl Seen {
    fn any(&self) -> bool {
        self.platform || self.armoury_attrs > 0 || self.fans || self.curves
    }
}

/// Block until the ASUS interfaces are present and stable, or `timeout`
/// passes. Returns whether any were found.
pub fn wait_for_hardware(fs: &SysFs, timeout: Duration) -> bool {
    wait_with(fs, timeout, POLL)
}

fn wait_with(fs: &SysFs, timeout: Duration, poll: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut last = look(fs);
    let mut stable = 0;
    loop {
        if last.any() && stable >= STABLE_POLLS {
            return true;
        }
        if Instant::now() >= deadline {
            return last.any();
        }
        std::thread::sleep(poll);
        let now = look(fs);
        if now == last {
            stable += 1;
        } else {
            stable = 0;
            last = now;
        }
    }
}

/// Environment variable through which systemd passes its notification socket.
pub const NOTIFY_SOCKET_ENV: &str = "NOTIFY_SOCKET";

/// Send `READY=1` to a systemd notification socket (`sd_notify` protocol).
/// `socket` is the value of `$NOTIFY_SOCKET`: a filesystem path, or `@name`
/// for a socket in the abstract namespace.
pub fn notify_ready(socket: &OsStr) -> io::Result<()> {
    let bytes = socket.as_bytes();
    let addr = match bytes.first() {
        Some(b'/') => SocketAddr::from_pathname(socket)?,
        Some(b'@') => SocketAddr::from_abstract_name(&bytes[1..])?,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not an absolute path or @abstract name",
            ))
        }
    };
    UnixDatagram::unbound()?.send_to_addr(b"READY=1", &addr)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use asus_helper_core::fake::FakeMachine;

    const FAST: Duration = Duration::from_millis(5);

    #[test]
    fn a_ready_machine_is_accepted_quickly() {
        let dir = tempfile::tempdir().unwrap();
        let machine = FakeMachine::create(dir.path()).unwrap();
        let started = Instant::now();
        assert!(wait_with(
            &machine.plain_fs(),
            Duration::from_secs(10),
            FAST
        ));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_machine_without_the_drivers_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let fs = SysFs::with_root(dir.path());
        let started = Instant::now();
        assert!(!wait_with(&fs, Duration::from_millis(60), FAST));
        assert!(started.elapsed() >= Duration::from_millis(60));
    }

    #[test]
    fn drivers_that_appear_late_are_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let fs = SysFs::with_root(&root);
        let loader = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            FakeMachine::create(&root).unwrap();
        });
        assert!(wait_with(&fs, Duration::from_secs(10), FAST));
        loader.join().unwrap();
        let seen = look(&fs);
        assert!(seen.platform && seen.profile && seen.fans && seen.curves && seen.keyboard);
        assert!(seen.armoury_attrs > 5);
    }

    #[test]
    fn readiness_is_sent_to_a_path_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let receiver = UnixDatagram::bind(&path).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        notify_ready(path.as_os_str()).unwrap();
        let mut buf = [0u8; 32];
        let n = receiver.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
    }

    #[test]
    fn readiness_is_sent_to_an_abstract_socket() {
        let name = format!("asus-helper-test-notify-{}", std::process::id());
        let addr = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let receiver = UnixDatagram::bind_addr(&addr).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        notify_ready(OsStr::new(&format!("@{name}"))).unwrap();
        let mut buf = [0u8; 32];
        let n = receiver.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"READY=1");
    }

    #[test]
    fn unusable_notification_sockets_are_errors_not_panics() {
        assert!(notify_ready(OsStr::new("relative/path")).is_err());
        assert!(notify_ready(OsStr::new("")).is_err());
        assert!(notify_ready(OsStr::new("/nonexistent/asus-helper/notify")).is_err());
    }
}
