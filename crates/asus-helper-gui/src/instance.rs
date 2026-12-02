// SPDX-License-Identifier: GPL-3.0-or-later

//! One overlay at a time.
//!
//! The overlay is a toggle: starting `asus-helper-gui` while a panel is open
//! closes that panel. The first process takes an advisory lock on a file in
//! `$XDG_RUNTIME_DIR` and listens on a socket next to it; a later process
//! that finds the lock taken sends its message there and exits.
//!
//! A click on the tray icon is a special case. On most desktops the click
//! takes the focus away from the panel first, which closes it, and only then
//! starts the new process, which would open it again. The panel therefore
//! leaves a time stamp when it closes because it lost the focus, and a toggle
//! that arrives right after one does nothing.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A toggle this soon after the panel hid itself was the click that hid it.
const DISMISS_WINDOW: Duration = Duration::from_millis(400);
const CONNECT_ATTEMPTS: u32 = 12;
const CONNECT_PAUSE: Duration = Duration::from_millis(40);

/// What a later invocation asks the open panel to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Message {
    /// Close the panel.
    Toggle,
    /// Keep the panel and bring it to the front.
    Show,
}

impl Message {
    fn wire(self) -> &'static [u8] {
        match self {
            Message::Toggle => b"toggle\n",
            Message::Show => b"show\n",
        }
    }

    fn parse(raw: &[u8]) -> Option<Self> {
        match raw.split(|b| *b == b'\n').next()? {
            b"toggle" => Some(Message::Toggle),
            b"show" => Some(Message::Show),
            _ => None,
        }
    }
}

/// Where the lock, the socket and the time stamp of one instance live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    lock: PathBuf,
    socket: PathBuf,
    dismissed: PathBuf,
}

impl Paths {
    /// Files below `runtime_dir` for the panel of the daemon at
    /// `daemon_socket`. A panel for another daemon (a simulated one, say) is
    /// another instance.
    pub fn new(runtime_dir: &Path, daemon_socket: &Path, default_socket: &Path) -> Self {
        let stem = if daemon_socket == default_socket {
            "asus-helper-gui".to_string()
        } else {
            format!(
                "asus-helper-gui-{:016x}",
                fnv1a(daemon_socket.as_os_str().as_encoded_bytes())
            )
        };
        Self {
            lock: runtime_dir.join(format!("{stem}.lock")),
            socket: runtime_dir.join(format!("{stem}.sock")),
            dismissed: runtime_dir.join(format!("{stem}.dismissed")),
        }
    }

    /// The usual place, or `None` without a session runtime directory (the
    /// panel then simply opens every time).
    pub fn for_session(daemon_socket: &Path, default_socket: &Path) -> Option<Self> {
        let dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty())?;
        let dir = PathBuf::from(dir);
        dir.is_dir()
            .then(|| Self::new(&dir, daemon_socket, default_socket))
    }

    /// Note that the panel closed because it lost the focus.
    pub fn mark_dismissed(&self) {
        let _ = File::create(&self.dismissed);
    }

    /// Whether the panel hid itself a moment ago. Asking uses the mark up.
    fn take_recent_dismissal(&self) -> bool {
        let age = fs::metadata(&self.dismissed)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| SystemTime::now().duration_since(at).ok());
        let _ = fs::remove_file(&self.dismissed);
        age.is_some_and(|age| age < DISMISS_WINDOW)
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// The instance that owns the panel.
#[derive(Debug)]
pub struct Primary {
    // Held for its lock, which lasts as long as the file is open.
    _lock: File,
    listener: UnixListener,
    paths: Paths,
}

/// Outcome of trying to become the instance.
#[derive(Debug)]
pub enum Claim {
    /// This process shows the panel.
    Primary(Primary),
    /// A panel is open already and has been told; nothing left to do.
    Delivered,
    /// The click that started this process had just closed the panel.
    Dismissed,
}

/// Become the instance, or hand `message` to the one that exists.
pub fn claim(paths: &Paths, message: Message) -> io::Result<Claim> {
    if message == Message::Toggle && paths.take_recent_dismissal() {
        return Ok(Claim::Dismissed);
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&paths.lock)?;
    match lock.try_lock() {
        Ok(()) => {
            // Nobody else holds the lock, so a socket file is a leftover.
            let _ = fs::remove_file(&paths.socket);
            let listener = UnixListener::bind(&paths.socket)?;
            Ok(Claim::Primary(Primary {
                _lock: lock,
                listener,
                paths: paths.clone(),
            }))
        }
        Err(TryLockError::WouldBlock) => {
            deliver(&paths.socket, message)?;
            Ok(Claim::Delivered)
        }
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Send a message to the instance. It may still be starting, so a missing
/// socket is tried again for a moment.
fn deliver(socket: &Path, message: Message) -> io::Result<()> {
    let mut last = None;
    for attempt in 0..CONNECT_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(CONNECT_PAUSE);
        }
        match UnixStream::connect(socket) {
            Ok(mut stream) => return stream.write_all(message.wire()),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("no attempt was made")))
}

impl Primary {
    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    /// Call `on_message` for every message from a later invocation, on a
    /// thread of its own.
    pub fn listen(&self, on_message: impl Fn(Message) + Send + 'static) -> io::Result<()> {
        let listener = self.listener.try_clone()?;
        std::thread::Builder::new()
            .name("asus-helper-instance".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut raw = [0u8; 16];
                    let mut len = 0;
                    while len < raw.len() {
                        match stream.read(&mut raw[len..]) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => len += n,
                        }
                        if raw[..len].contains(&b'\n') {
                            break;
                        }
                    }
                    if let Some(message) = Message::parse(&raw[..len]) {
                        on_message(message);
                    }
                }
            })
            .map(|_| ())
    }
}

impl Drop for Primary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.paths.socket);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn paths(dir: &Path) -> Paths {
        Paths::new(dir, Path::new("/run/d.sock"), Path::new("/run/d.sock"))
    }

    #[test]
    fn the_second_invocation_reaches_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let Claim::Primary(primary) = claim(&paths, Message::Toggle).unwrap() else {
            panic!("the first claim must win");
        };
        let (tx, rx) = mpsc::channel();
        primary
            .listen(move |message| {
                let _ = tx.send(message);
            })
            .unwrap();

        assert!(matches!(
            claim(&paths, Message::Toggle).unwrap(),
            Claim::Delivered
        ));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Message::Toggle
        );
        assert!(matches!(
            claim(&paths, Message::Show).unwrap(),
            Claim::Delivered
        ));
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            Message::Show
        );

        // Once the first one is gone the next invocation takes over, also
        // when the socket file was left behind.
        drop(primary);
        File::create(&paths.socket).unwrap();
        assert!(matches!(
            claim(&paths, Message::Toggle).unwrap(),
            Claim::Primary(_)
        ));
    }

    #[test]
    fn a_toggle_right_after_a_dismissal_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        paths.mark_dismissed();
        assert!(matches!(
            claim(&paths, Message::Toggle).unwrap(),
            Claim::Dismissed
        ));
        // The mark is used up.
        assert!(matches!(
            claim(&paths, Message::Toggle).unwrap(),
            Claim::Primary(_)
        ));

        // "Show" always opens, and an old mark means nothing.
        let dir = tempfile::tempdir().unwrap();
        let paths = super::tests::paths(dir.path());
        paths.mark_dismissed();
        assert!(matches!(
            claim(&paths, Message::Show).unwrap(),
            Claim::Primary(_)
        ));
        paths.mark_dismissed();
        let old = SystemTime::now() - Duration::from_secs(5);
        File::options()
            .write(true)
            .open(&paths.dismissed)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(!paths.take_recent_dismissal());
    }

    #[test]
    fn each_daemon_socket_has_its_own_instance() {
        let dir = Path::new("/run/user/1000");
        let default = Path::new("/run/asus-helper/asus-helper.sock");
        let usual = Paths::new(dir, default, default);
        assert_eq!(usual.socket, dir.join("asus-helper-gui.sock"));
        assert_eq!(usual.lock, dir.join("asus-helper-gui.lock"));
        let other = Paths::new(dir, Path::new("/tmp/sim/d.sock"), default);
        assert_ne!(other, usual);
        assert_eq!(
            other,
            Paths::new(dir, Path::new("/tmp/sim/d.sock"), default)
        );
        assert!(other
            .socket
            .to_string_lossy()
            .starts_with("/run/user/1000/asus-helper-gui-"));
    }

    #[test]
    fn messages_survive_the_wire() {
        for message in [Message::Toggle, Message::Show] {
            assert_eq!(Message::parse(message.wire()), Some(message));
        }
        assert_eq!(Message::parse(b"quit\n"), None);
        assert_eq!(Message::parse(b""), None);
    }
}
