// SPDX-License-Identifier: GPL-3.0-or-later

//! The socket protocol, end to end: a real server on a temp socket in front
//! of a daemon that drives a fake machine.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use asus_helper_core::error::ErrorKind;
use asus_helper_core::fake::FakeMachine;
use asus_helper_core::fan::Fan;
use asus_helper_core::gpu::GpuMode;
use asus_helper_core::ipc::{Client, ClientError, Request, ServerMsg};
use asus_helperd::{Daemon, ServerHandle, ServerOptions};
use common::*;

struct Served {
    dir: tempfile::TempDir,
    machine: FakeMachine,
    server: ServerHandle,
    socket: PathBuf,
}

fn serve() -> Served {
    let dir = tempfile::tempdir().unwrap();
    let machine = FakeMachine::create(dir.path()).unwrap();
    let fs = machine.fs();
    let mut daemon = Daemon::new(Rig::options_for(&dir, &fs));
    assert!(daemon.startup().is_ok());
    let socket = dir.path().join("run/asus-helper/asus-helper.sock");
    let mut opts = ServerOptions::new(&socket);
    opts.group = None;
    opts.tick = Duration::from_millis(40);
    opts.watch_sleep = false;
    let server = asus_helperd::start(daemon, opts).unwrap();
    Served {
        dir,
        machine,
        server,
        socket,
    }
}

fn client(served: &Served) -> Client {
    let client = Client::connect(&served.socket).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
}

/// Read pushed messages until one satisfies `pick`.
fn wait_for<T>(client: &mut Client, mut pick: impl FnMut(ServerMsg) -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "no matching message arrived");
        if let Some(found) = pick(client.recv().unwrap()) {
            return found;
        }
    }
}

#[test]
fn socket_is_group_accessible_only() {
    let served = serve();
    let mode = std::fs::metadata(&served.socket)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o660);
}

#[test]
fn requests_and_responses_round_trip() {
    let served = serve();
    let mut c = client(&served);

    let pong = c.call(Request::Ping).unwrap();
    assert!(pong.ok && pong.status.is_none());

    let status = c.call(Request::Status).unwrap().status.unwrap();
    assert_eq!(status.mode.active, "Balanced");
    assert_eq!(
        status.model.as_deref(),
        Some("ROG Zephyrus G16 GU605CR_GU605CR")
    );

    let r = c
        .call(Request::SetMode {
            name: "Turbo".into(),
        })
        .unwrap();
    assert_eq!(r.status.unwrap().mode.active, "Turbo");
    assert_eq!(served.machine.get(PROFILE), "performance");

    let r = c.call(Request::NextMode).unwrap();
    assert_eq!(r.status.unwrap().mode.active, "Silent");

    // Failures come back as structured errors, not dropped connections.
    let err = c
        .call(Request::SetMode {
            name: "Nope".into(),
        })
        .unwrap_err();
    match err {
        ClientError::Daemon { kind, message } => {
            assert_eq!(kind, Some(ErrorKind::Invalid));
            assert!(message.contains("Nope"), "{message}");
        }
        other => panic!("unexpected error: {other}"),
    }

    let r = c
        .request(Request::SetFanCurve {
            mode: None,
            fan: Fan::Cpu,
            curve: "30:0,40:0,50:0,60:5,70:10,80:15,90:20,100:30"
                .parse()
                .unwrap(),
            force: false,
        })
        .unwrap();
    assert!(!r.ok);
    assert_eq!(r.error_kind, Some(ErrorKind::Unsafe));

    let r = c
        .call(Request::SetLimits {
            mode: None,
            limits: [("ppt_pl1_spl".to_string(), 45)].into_iter().collect(),
        })
        .unwrap();
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(served.machine.get(&attr("ppt_pl1_spl")), "45");
    assert!(c.call(Request::Ping).is_ok(), "connection still usable");
}

#[test]
fn the_wire_format_is_plain_json_lines() {
    let served = serve();
    let mut stream = UnixStream::connect(&served.socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut ask = |line: &str| -> serde_json::Value {
        stream.write_all(line.as_bytes()).unwrap();
        stream.write_all(b"\n").unwrap();
        let mut answer = String::new();
        reader.read_line(&mut answer).unwrap();
        serde_json::from_str(&answer).unwrap()
    };

    let v = ask(r#"{"id":7,"cmd":"ping"}"#);
    assert_eq!(v["type"], "response");
    assert_eq!(v["id"], 7);
    assert_eq!(v["ok"], true);

    let v = ask(r#"{"id":8,"cmd":"set_mode","name":"Turbo"}"#);
    assert_eq!(v["ok"], true);
    assert_eq!(v["status"]["mode"]["active"], "Turbo");
    assert_eq!(v["status"]["mode"]["profile"], "performance");

    let v = ask(r#"{"id":9,"cmd":"set_gpu_mode","mode":"ultimate"}"#);
    assert_eq!(v["ok"], true);
    assert_eq!(v["status"]["gpu"]["pending_reboot"], true);

    let v = ask(r#"{"id":10,"cmd":"set_battery_limit","percent":150}"#);
    assert_eq!(v["ok"], false);
    assert_eq!(v["error_kind"], "invalid");
    assert!(v["error"].is_string());

    // Garbage is answered with an error and the connection survives.
    for bad in [
        "this is not json",
        r#"{"id":1,"cmd":"launch_missiles"}"#,
        r#"{"cmd":"set_mode"}"#,
    ] {
        let v = ask(bad);
        assert_eq!(v["type"], "response", "{bad}");
        assert_eq!(v["ok"], false, "{bad}");
        assert_eq!(v["error_kind"], "invalid", "{bad}");
    }
    assert_eq!(ask(r#"{"id":11,"cmd":"ping"}"#)["id"], 11);
}

#[test]
fn subscribers_are_told_about_changes_made_by_others() {
    let served = serve();
    let mut watcher = client(&served);
    let first = watcher.call(Request::Subscribe { sensors: false }).unwrap();
    assert_eq!(first.status.unwrap().mode.active, "Balanced");

    let mut other = client(&served);
    other
        .call(Request::SetMode {
            name: "Silent".into(),
        })
        .unwrap();
    let status = wait_for(&mut watcher, |msg| match msg {
        ServerMsg::Status { status } => Some(status),
        _ => None,
    });
    assert_eq!(status.mode.active, "Silent", "exactly one event per change");

    other
        .call(Request::SetGpuMode {
            mode: GpuMode::Ultimate,
            force: false,
        })
        .unwrap();
    let status = wait_for(&mut watcher, |msg| match msg {
        ServerMsg::Status { status } => Some(status),
        _ => None,
    });
    assert!(status.gpu.pending_reboot);

    // Hardware-side changes (here: the fan key cycling the profile) are
    // picked up by the housekeeping tick and broadcast as well.
    served.machine.set(PROFILE, "performance");
    let status = wait_for(&mut watcher, |msg| match msg {
        ServerMsg::Status { status } if status.mode.active == "Turbo" => Some(status),
        _ => None,
    });
    assert_eq!(status.mode.profile.map(|p| p.as_str()), Some("performance"));
}

#[test]
fn sensor_events_go_only_to_those_who_asked() {
    let served = serve();
    served
        .machine
        .set("/sys/class/hwmon/hwmon5/fan1_input", "3100");
    served
        .machine
        .set("/sys/class/hwmon/hwmon8/temp1_input", "58000");

    let mut quiet = client(&served);
    quiet.call(Request::Subscribe { sensors: false }).unwrap();
    let mut live = client(&served);
    live.call(Request::Subscribe { sensors: true }).unwrap();

    let sensors = wait_for(&mut live, |msg| match msg {
        ServerMsg::Sensors { sensors } => Some(sensors),
        _ => None,
    });
    assert_eq!(sensors.cpu_fan_rpm, Some(3100));
    assert_eq!(sensors.cpu_temp, Some(58.0));
    assert_eq!(sensors.ac_online, Some(true));
    // And they keep coming.
    wait_for(&mut live, |msg| {
        matches!(msg, ServerMsg::Sensors { .. }).then_some(())
    });

    quiet
        .set_read_timeout(Some(Duration::from_millis(250)))
        .unwrap();
    match quiet.recv() {
        Err(ClientError::Io(e)) => assert!(
            matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ),
            "{e}"
        ),
        other => panic!("a status-only subscriber received {other:?}"),
    }
}

#[test]
fn in_process_changes_reach_subscribers_too() {
    let served = serve();
    let mut watcher = client(&served);
    watcher.call(Request::Subscribe { sensors: false }).unwrap();
    // What the resume watcher does: act on the daemon directly.
    served.server.with_daemon(|daemon| {
        let r = daemon.handle(1, &Request::SetBatteryLimit { percent: 70 });
        assert!(r.ok);
    });
    let status = wait_for(&mut watcher, |msg| match msg {
        ServerMsg::Status { status } => Some(status),
        _ => None,
    });
    assert_eq!(status.battery.unwrap().limit, Some(70));
}

#[test]
fn a_second_instance_refuses_to_take_over_a_live_socket() {
    let served = serve();
    let fs = served.machine.fs();
    let daemon = Daemon::new(Rig::options_for(&served.dir, &fs));
    let mut opts = ServerOptions::new(&served.socket);
    opts.group = None;
    opts.watch_sleep = false;
    let err = match asus_helperd::start(daemon, opts) {
        Err(e) => e,
        Ok(_) => panic!("second instance started"),
    };
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    // The first one is unaffected.
    assert!(client(&served).call(Request::Ping).is_ok());
}

#[test]
fn shutdown_removes_the_socket_and_a_stale_one_is_replaced() {
    let served = serve();
    let socket = served.socket.clone();
    let Served {
        dir,
        machine,
        server,
        ..
    } = served;
    server.shutdown();
    assert!(!socket.exists());
    assert!(matches!(
        Client::connect(&socket),
        Err(ClientError::Connect { .. })
    ));

    // A socket file left behind by a crashed daemon is replaced.
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    assert!(socket.exists());
    let fs = machine.fs();
    let daemon = Daemon::new(Rig::options_for(&dir, &fs));
    let mut opts = ServerOptions::new(&socket);
    opts.group = None;
    opts.watch_sleep = false;
    let server = asus_helperd::start(daemon, opts).unwrap();
    let mut c = Client::connect(server.socket()).unwrap();
    assert!(c.call(Request::Ping).is_ok());
}
