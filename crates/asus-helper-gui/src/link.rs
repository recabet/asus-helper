// SPDX-License-Identifier: GPL-3.0-or-later

//! Connection to the daemon, shared by the window and the tray.
//!
//! Two threads: one keeps an event subscription open (and reconnects when
//! the daemon goes away), the other sends requests one at a time. The UI
//! thread never blocks on the socket.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use asus_helper_core::fan::{Fan, FanCurve};
use asus_helper_core::ipc::{Client, ClientError, Request, Response, Sensors, ServerMsg, Status};

/// Called whenever the shared state changed (to repaint or refresh).
pub type Wake = Arc<dyn Fn() + Send + Sync>;

const RECONNECT_DELAY: Duration = Duration::from_millis(1500);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Warning,
    Error,
}

/// Outcome of the last action, shown to the user.
#[derive(Debug, Clone)]
pub struct Notice {
    pub kind: NoticeKind,
    pub text: String,
    pub at: Instant,
}

#[derive(Default)]
struct State {
    status: Option<Arc<Status>>,
    sensors: Option<Sensors>,
    connected: bool,
    error: Option<String>,
    notice: Option<Notice>,
    loaded_curve: Option<(Fan, FanCurve)>,
}

/// A consistent copy of what is known about the daemon.
#[derive(Clone, Default)]
pub struct Snapshot {
    pub status: Option<Arc<Status>>,
    /// Latest readings (newer than the ones inside `status`).
    pub sensors: Option<Sensors>,
    pub connected: bool,
    /// Why the daemon cannot be reached.
    pub error: Option<String>,
    pub notice: Option<Notice>,
}

struct Job {
    key: Option<&'static str>,
    request: Request,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// Key of the request being executed right now.
    running: Option<&'static str>,
}

struct Inner {
    socket: PathBuf,
    state: Mutex<State>,
    queue: Mutex<Queue>,
    queue_ready: Condvar,
    wake: Wake,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// Handle to the daemon connection. Cheap to clone.
#[derive(Clone)]
pub struct Link {
    inner: Arc<Inner>,
}

impl Link {
    /// Start the background threads. `sensors` asks for live readings.
    pub fn start(socket: PathBuf, sensors: bool, wake: Wake) -> Self {
        let inner = Arc::new(Inner {
            socket,
            state: Mutex::new(State::default()),
            queue: Mutex::new(Queue::default()),
            queue_ready: Condvar::new(),
            wake,
        });
        {
            let inner = inner.clone();
            spawn("asus-helper-events", move || {
                subscribe_loop(&inner, sensors)
            });
        }
        {
            let inner = inner.clone();
            spawn("asus-helper-requests", move || request_loop(&inner));
        }
        Self { inner }
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = lock(&self.inner.state);
        Snapshot {
            status: state.status.clone(),
            sensors: state.sensors.clone(),
            connected: state.connected,
            error: state.error.clone(),
            notice: state.notice.clone(),
        }
    }

    /// Queue a request.
    pub fn send(&self, request: Request) {
        self.push(None, request);
    }

    /// Queue a request, replacing a not yet sent one with the same key.
    /// For values that change continuously (colour pickers, sliders).
    pub fn send_latest(&self, key: &'static str, request: Request) {
        self.push(Some(key), request);
    }

    fn push(&self, key: Option<&'static str>, request: Request) {
        let mut queue = lock(&self.inner.queue);
        if let Some(key) = key {
            queue.jobs.retain(|job| job.key != Some(key));
        }
        queue.jobs.push_back(Job { key, request });
        self.inner.queue_ready.notify_one();
    }

    /// Whether a request with this key is queued or being executed.
    pub fn is_busy(&self, key: &'static str) -> bool {
        let queue = lock(&self.inner.queue);
        queue.running == Some(key) || queue.jobs.iter().any(|job| job.key == Some(key))
    }

    /// A firmware default curve that was requested and has arrived.
    pub fn take_loaded_curve(&self) -> Option<(Fan, FanCurve)> {
        lock(&self.inner.state).loaded_curve.take()
    }

    pub fn dismiss_notice(&self) {
        lock(&self.inner.state).notice = None;
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    // Without these threads the UI simply shows "not connected".
    let _ = std::thread::Builder::new().name(name.into()).spawn(f);
}

fn set_disconnected(inner: &Inner, error: String) {
    {
        let mut state = lock(&inner.state);
        state.connected = false;
        state.error = Some(error);
        state.sensors = None;
    }
    (inner.wake)();
}

fn subscribe_loop(inner: &Inner, sensors: bool) {
    loop {
        match Client::connect(&inner.socket) {
            Ok(mut client) => match client.call(Request::Subscribe { sensors }) {
                Ok(first) => {
                    {
                        let mut state = lock(&inner.state);
                        state.connected = true;
                        state.error = None;
                        if let Some(status) = first.status {
                            state.sensors = Some(status.sensors.clone());
                            state.status = Some(Arc::from(status));
                        }
                    }
                    (inner.wake)();
                    let error = loop {
                        match client.recv() {
                            Ok(ServerMsg::Status { status }) => {
                                let mut state = lock(&inner.state);
                                state.sensors = Some(status.sensors.clone());
                                state.status = Some(Arc::from(status));
                            }
                            Ok(ServerMsg::Sensors { sensors }) => {
                                lock(&inner.state).sensors = Some(sensors);
                            }
                            Ok(ServerMsg::Response(_)) => continue,
                            Err(e) => break e,
                        }
                        (inner.wake)();
                    };
                    set_disconnected(
                        inner,
                        format!("Lost the connection to the daemon ({error})"),
                    );
                }
                Err(e) => set_disconnected(inner, e.to_string()),
            },
            Err(e) => set_disconnected(inner, e.to_string()),
        }
        std::thread::sleep(RECONNECT_DELAY);
    }
}

fn request_loop(inner: &Inner) {
    let mut client: Option<Client> = None;
    loop {
        let job = {
            let mut queue = lock(&inner.queue);
            loop {
                if let Some(job) = queue.jobs.pop_front() {
                    queue.running = job.key;
                    break job;
                }
                queue = inner
                    .queue_ready
                    .wait(queue)
                    .unwrap_or_else(|p| p.into_inner());
            }
        };

        let loaded_fan = match &job.request {
            Request::DefaultFanCurve { fan } => Some(*fan),
            _ => None,
        };
        let send = |client: &mut Option<Client>| {
            if client.is_none() {
                let new = Client::connect(&inner.socket)?;
                new.set_read_timeout(Some(REQUEST_TIMEOUT))?;
                *client = Some(new);
            }
            client
                .as_mut()
                .expect("connected above")
                .request(job.request.clone())
        };
        let reused = client.is_some();
        let mut result = send(&mut client);
        if reused && result.as_ref().is_err_and(is_dead_connection) {
            // The kept connection died with the daemon (restart, upgrade):
            // the request never got through, so send it on a fresh one.
            client = None;
            result = send(&mut client);
        }

        {
            let mut state = lock(&inner.state);
            match result {
                Ok(response) => apply_response(&mut state, response, loaded_fan),
                Err(e) => {
                    // Start over with a fresh connection next time.
                    client = None;
                    state.notice = Some(Notice {
                        kind: NoticeKind::Error,
                        text: e.to_string(),
                        at: Instant::now(),
                    });
                }
            }
        }
        lock(&inner.queue).running = None;
        (inner.wake)();
    }
}

/// A failure meaning the connection was already gone (not a timeout).
fn is_dead_connection(e: &ClientError) -> bool {
    use std::io::ErrorKind::*;
    match e {
        ClientError::Io(io) => matches!(
            io.kind(),
            BrokenPipe | ConnectionReset | ConnectionAborted | UnexpectedEof | NotConnected
        ),
        ClientError::Protocol(msg) => msg == "the daemon closed the connection",
        _ => false,
    }
}

fn apply_response(state: &mut State, response: Response, loaded_fan: Option<Fan>) {
    let now = Instant::now();
    if !response.ok {
        state.notice = Some(Notice {
            kind: NoticeKind::Error,
            text: response
                .error
                .unwrap_or_else(|| "The request failed".to_string()),
            at: now,
        });
        return;
    }
    if let (Some(fan), Some(curve)) = (loaded_fan, response.curve) {
        state.loaded_curve = Some((fan, curve));
    }
    // Status changes normally arrive through the subscription, in order.
    // Only fall back to the response while that connection is down.
    if let (false, Some(status)) = (state.connected, response.status) {
        state.sensors = Some(status.sensors.clone());
        state.status = Some(Arc::from(status));
    }
    let mut text = response.message.unwrap_or_default();
    let kind = if response.warnings.is_empty() {
        NoticeKind::Info
    } else {
        for warning in &response.warnings {
            if !text.is_empty() {
                text.push_str(" — ");
            }
            text.push_str(warning);
        }
        NoticeKind::Warning
    };
    if !text.is_empty() {
        state.notice = Some(Notice {
            kind,
            text,
            at: now,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_request_replaces_a_queued_one_with_the_same_key() {
        // No daemon behind this socket: nothing is ever dequeued successfully,
        // but the queue discipline can still be observed.
        let inner = Arc::new(Inner {
            socket: PathBuf::from("/nonexistent/asus-helper.sock"),
            state: Mutex::new(State::default()),
            queue: Mutex::new(Queue::default()),
            queue_ready: Condvar::new(),
            wake: Arc::new(|| {}),
        });
        let link = Link { inner };
        link.send_latest("kbd", Request::SetKbdBrightness { level: 1 });
        link.send(Request::Ping);
        link.send_latest("kbd", Request::SetKbdBrightness { level: 2 });
        link.send_latest("kbd", Request::SetKbdBrightness { level: 3 });
        let queue = lock(&link.inner.queue);
        let requests: Vec<&Request> = queue.jobs.iter().map(|j| &j.request).collect();
        assert_eq!(
            requests,
            vec![&Request::Ping, &Request::SetKbdBrightness { level: 3 }]
        );
        drop(queue);
        assert!(link.is_busy("kbd"));
        assert!(!link.is_busy("battery"));
    }

    #[test]
    fn responses_become_notices() {
        let mut state = State::default();
        apply_response(
            &mut state,
            Response {
                message: Some("Mode: Turbo".into()),
                ..Response::ok(1)
            },
            None,
        );
        let notice = state.notice.take().unwrap();
        assert_eq!(notice.kind, NoticeKind::Info);
        assert_eq!(notice.text, "Mode: Turbo");

        apply_response(
            &mut state,
            Response {
                message: Some("Limits updated".into()),
                warnings: vec!["nv_tgp is fixed on battery".into()],
                ..Response::ok(2)
            },
            None,
        );
        let notice = state.notice.take().unwrap();
        assert_eq!(notice.kind, NoticeKind::Warning);
        assert!(notice.text.contains("Limits updated") && notice.text.contains("nv_tgp"));

        apply_response(
            &mut state,
            Response::failure(
                3,
                asus_helper_core::error::ErrorKind::Busy,
                "the dGPU is in use",
            ),
            None,
        );
        let notice = state.notice.take().unwrap();
        assert_eq!(notice.kind, NoticeKind::Error);
        assert_eq!(notice.text, "the dGPU is in use");

        // A plain success without a message leaves the previous notice alone.
        apply_response(&mut state, Response::ok(4), None);
        assert!(state.notice.is_none());

        let curve: FanCurve = "30:0,40:5,50:10,60:20,70:35,80:55,90:65,100:100"
            .parse()
            .unwrap();
        apply_response(
            &mut state,
            Response {
                curve: Some(curve),
                ..Response::ok(5)
            },
            Some(Fan::Gpu),
        );
        assert_eq!(state.loaded_curve, Some((Fan::Gpu, curve)));
    }
}
