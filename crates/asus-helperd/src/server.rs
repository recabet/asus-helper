// SPDX-License-Identifier: GPL-3.0-or-later

//! Unix socket server around [`Daemon`].
//!
//! One thread per client connection, one ticker thread for housekeeping and
//! sensor broadcasts, and optional watchers (sleep/resume, GPU telemetry).
//! All of them serialise on a single mutex around the daemon, so hardware
//! writes never interleave.

use std::fs;
use std::io::{self, BufReader, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use asus_helper_core::error::ErrorKind;
use asus_helper_core::ipc::{self, Request, RequestEnvelope, Response, ServerMsg};
use tracing::{debug, info, warn};

use crate::daemon::Daemon;
use crate::telemetry;

/// Upper bound on simultaneous client connections.
const MAX_CONNECTIONS: usize = 64;
/// A client that does not drain its socket for this long is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct ServerOptions {
    pub socket: PathBuf,
    /// Group that may talk to the daemon (socket mode 0660).
    pub group: Option<String>,
    /// Housekeeping and sensor broadcast interval.
    pub tick: Duration,
    /// Re-apply state after resume (logind `PrepareForSleep`).
    pub watch_sleep: bool,
}

impl ServerOptions {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            group: Some("wheel".into()),
            tick: Duration::from_secs(1),
            watch_sleep: true,
        }
    }
}

struct Subscriber {
    id: u64,
    writer: Arc<Mutex<UnixStream>>,
    sensors: bool,
}

struct Shared {
    daemon: Mutex<Daemon>,
    subscribers: Mutex<Vec<Subscriber>>,
    stop: Arc<AtomicBool>,
    connections: AtomicUsize,
    next_id: AtomicU64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

impl Shared {
    fn send(writer: &Mutex<UnixStream>, msg: &ServerMsg) -> io::Result<()> {
        let line = ipc::encode(msg)?;
        lock(writer).write_all(&line)
    }

    /// Push a message to subscribers; slow or gone clients are dropped.
    fn broadcast(&self, msg: &ServerMsg, sensors_only: bool) {
        let targets: Vec<(u64, Arc<Mutex<UnixStream>>)> = lock(&self.subscribers)
            .iter()
            .filter(|s| !sensors_only || s.sensors)
            .map(|s| (s.id, s.writer.clone()))
            .collect();
        let mut dead = Vec::new();
        for (id, writer) in targets {
            if Self::send(&writer, msg).is_err() {
                dead.push(id);
            }
        }
        if !dead.is_empty() {
            lock(&self.subscribers).retain(|s| !dead.contains(&s.id));
        }
    }

    fn wants_sensors(&self) -> bool {
        lock(&self.subscribers).iter().any(|s| s.sensors)
    }

    /// Broadcast the status if the daemon reports a change. Takes the
    /// daemon guard so the snapshot matches the state that was just set.
    fn broadcast_if_changed(&self, mut daemon: MutexGuard<'_, Daemon>) {
        if !daemon.take_changed() {
            return;
        }
        let status = Box::new(daemon.status(false));
        drop(daemon);
        self.broadcast(&ServerMsg::Status { status }, false);
    }
}

/// A running server.
pub struct ServerHandle {
    shared: Arc<Shared>,
    socket: PathBuf,
    accept_thread: Option<JoinHandle<()>>,
}

impl ServerHandle {
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Run a closure against the daemon (tests, in-process control).
    pub fn with_daemon<R>(&self, f: impl FnOnce(&mut Daemon) -> R) -> R {
        let mut daemon = lock(&self.shared.daemon);
        let result = f(&mut daemon);
        self.shared.broadcast_if_changed(daemon);
        result
    }

    /// Block until the accept loop ends.
    pub fn wait(mut self) {
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
    }

    /// Stop accepting connections and remove the socket.
    pub fn shutdown(mut self) {
        self.stop();
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
    }

    fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop.
        let _ = UnixStream::connect(&self.socket);
        let _ = fs::remove_file(&self.socket);
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        if self.accept_thread.is_some() {
            self.stop();
        }
    }
}

/// Look up a group id in `/etc/group`.
fn group_id(name: &str) -> Option<u32> {
    fs::read_to_string("/etc/group")
        .ok()?
        .lines()
        .find_map(|line| {
            let mut parts = line.split(':');
            (parts.next()? == name).then(|| parts.nth(1)?.parse().ok())?
        })
}

fn bind_socket(opts: &ServerOptions) -> io::Result<UnixListener> {
    let path = &opts.socket;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            if UnixStream::connect(path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("another asus-helperd is already serving {}", path.display()),
                ));
            }
            fs::remove_file(path)?;
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ))
        }
        Err(_) => {}
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
    if let Some(group) = &opts.group {
        match group_id(group) {
            Some(gid) => {
                if let Err(e) = std::os::unix::fs::chown(path, None, Some(gid)) {
                    warn!("could not give the socket to group {group}: {e}");
                }
            }
            None => warn!("group {group} does not exist; the socket stays root-only"),
        }
    }
    Ok(listener)
}

/// Start serving. The daemon should already have run [`Daemon::startup`].
pub fn start(mut daemon: Daemon, opts: ServerOptions) -> io::Result<ServerHandle> {
    let listener = bind_socket(&opts)?;
    info!("listening on {}", opts.socket.display());
    // Nobody is subscribed yet; whatever startup changed is part of the
    // first snapshot a client gets anyway.
    daemon.take_changed();

    let stop = Arc::new(AtomicBool::new(false));
    let telemetry_cache = daemon.telemetry();
    let fs = daemon.fs().clone();
    let shared = Arc::new(Shared {
        daemon: Mutex::new(daemon),
        subscribers: Mutex::new(Vec::new()),
        stop: stop.clone(),
        connections: AtomicUsize::new(0),
        next_id: AtomicU64::new(1),
    });

    telemetry::spawn_poller(fs, telemetry_cache, stop.clone())?;

    // Ticker: housekeeping plus sensor broadcasts.
    {
        let shared = shared.clone();
        let tick = opts.tick;
        std::thread::Builder::new()
            .name("ticker".into())
            .spawn(move || {
                while !shared.stop.load(Ordering::SeqCst) {
                    std::thread::sleep(tick);
                    let mut daemon = lock(&shared.daemon);
                    daemon.tick();
                    let sensors = shared.wants_sensors().then(|| daemon.sensors(false));
                    shared.broadcast_if_changed(daemon);
                    if let Some(sensors) = sensors {
                        shared.broadcast(&ServerMsg::Sensors { sensors }, true);
                    }
                }
            })?;
    }

    if opts.watch_sleep {
        let shared = shared.clone();
        crate::logind::spawn_resume_watcher(move || {
            let mut daemon = lock(&shared.daemon);
            daemon.on_resume();
            shared.broadcast_if_changed(daemon);
        })?;
    }

    let accept_shared = shared.clone();
    let accept_thread = std::thread::Builder::new()
        .name("accept".into())
        .spawn(move || accept_loop(listener, accept_shared))?;

    Ok(ServerHandle {
        shared,
        socket: opts.socket,
        accept_thread: Some(accept_thread),
    })
}

fn accept_loop(listener: UnixListener, shared: Arc<Shared>) {
    for stream in listener.incoming() {
        if shared.stop.load(Ordering::SeqCst) {
            break;
        }
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                warn!("accept failed: {e}");
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        if shared.connections.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
            warn!("too many clients; connection refused");
            continue;
        }
        shared.connections.fetch_add(1, Ordering::SeqCst);
        let conn_shared = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("client".into())
            .spawn(move || {
                if let Err(e) = serve_client(stream, &conn_shared) {
                    debug!("client connection ended: {e}");
                }
                conn_shared.connections.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            shared.connections.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

fn serve_client(stream: UnixStream, shared: &Arc<Shared>) -> io::Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    let mut reader = BufReader::new(stream);
    let conn_id = shared.next_id.fetch_add(1, Ordering::SeqCst);

    let result = (|| -> io::Result<()> {
        while let Some(line) = ipc::read_line(&mut reader)? {
            if line.trim().is_empty() {
                continue;
            }
            let envelope: RequestEnvelope = match serde_json::from_str(&line) {
                Ok(env) => env,
                Err(e) => {
                    let resp =
                        Response::failure(0, ErrorKind::Invalid, format!("malformed request: {e}"));
                    Shared::send(&writer, &ServerMsg::Response(resp))?;
                    continue;
                }
            };
            debug!(id = envelope.id, request = ?envelope.request, "request");

            let mut daemon = lock(&shared.daemon);
            let response = daemon.handle(envelope.id, &envelope.request);
            if let Request::Subscribe { sensors } = envelope.request {
                // Register while holding the daemon lock so no status change
                // can slip between the snapshot and the subscription.
                let mut subs = lock(&shared.subscribers);
                subs.retain(|s| s.id != conn_id);
                subs.push(Subscriber {
                    id: conn_id,
                    writer: writer.clone(),
                    sensors,
                });
            }
            // Answer first, then tell everyone else.
            let sent = Shared::send(&writer, &ServerMsg::Response(response));
            shared.broadcast_if_changed(daemon);
            sent?;
        }
        Ok(())
    })();

    lock(&shared.subscribers).retain(|s| s.id != conn_id);
    result
}
