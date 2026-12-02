use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context};
use clap::Parser;
use kestrel_core::config::DEFAULT_CONFIG_PATH;
use kestrel_core::fake::{FakeFirmware, FakeMachine};
use kestrel_core::{ipc, SysFs};
use kestreld::{Daemon, Options, ServerOptions};
use tracing::{info, warn};

const DEFAULT_STATE_DIR: &str = "/run/kestrel";
/// How long to wait at startup for the kernel drivers to show up.
const HARDWARE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// Kestrel daemon: applies performance modes, power limits, fan curves, GPU
/// modes and battery settings on ASUS laptops.
#[derive(Debug, Parser)]
#[command(name = "kestreld", version)]
struct Args {
    /// Unix socket to listen on [env: KESTREL_SOCKET] [default: /run/kestrel/kestrel.sock]
    #[arg(long)]
    socket: Option<PathBuf>,

    /// Configuration file.
    #[arg(long, default_value = DEFAULT_CONFIG_PATH)]
    config: PathBuf,

    /// Directory for volatile state; must be cleared on reboot.
    #[arg(long, default_value = DEFAULT_STATE_DIR)]
    state_dir: PathBuf,

    /// Group allowed to control the daemon through the socket.
    #[arg(long, default_value = "wheel")]
    group: String,

    /// Do not watch logind for suspend/resume.
    #[arg(long)]
    no_sleep_watch: bool,

    /// Try Kestrel without touching the hardware: run against a simulated
    /// laptop kept in DIR (created if missing). Needs no root; the socket,
    /// configuration and state live in DIR too unless given explicitly.
    #[arg(long, value_name = "DIR")]
    simulate: Option<PathBuf>,
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("KESTREL_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    // journald adds its own timestamps.
    if std::env::var_os("JOURNAL_STREAM").is_some() {
        builder.without_time().with_ansi(false).init();
    } else {
        builder.init();
    }
}

fn effective_uid() -> Option<u32> {
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

/// Tell systemd (`Type=notify`) that startup is complete: the hardware
/// state has been applied and the socket accepts clients. A no-op when not
/// started by systemd.
fn notify_ready() {
    let Some(socket) = std::env::var_os(kestreld::boot::NOTIFY_SOCKET_ENV) else {
        return;
    };
    if let Err(e) = kestreld::boot::notify_ready(&socket) {
        warn!(
            "could not notify systemd at {}: {e}",
            socket.to_string_lossy()
        );
    }
}

/// Paths and filesystem handle for `--simulate`.
fn simulated(dir: &std::path::Path) -> anyhow::Result<SysFs> {
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let dir = dir
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", dir.display()))?;
    if !dir.join("sys").exists() {
        FakeMachine::create(&dir)
            .with_context(|| format!("cannot create a simulated machine in {}", dir.display()))?;
        info!("created a simulated machine in {}", dir.display());
    }
    Ok(SysFs::with_root(dir).with_hook(Arc::new(FakeFirmware::default())))
}

fn main() -> anyhow::Result<()> {
    let mut args = Args::parse();
    init_logging();

    let fs = if let Some(dir) = args.simulate.take() {
        let fs = simulated(&dir)?;
        let root = fs.root().to_path_buf();
        if args.socket.is_none() && std::env::var_os(ipc::SOCKET_ENV).is_none() {
            args.socket = Some(root.join("kestrel.sock"));
        }
        if args.config == std::path::Path::new(DEFAULT_CONFIG_PATH) {
            args.config = root.join("etc/kestrel/config.toml");
        }
        if args.state_dir == std::path::Path::new(DEFAULT_STATE_DIR) {
            args.state_dir = root.join("run/kestrel");
        }
        args.no_sleep_watch = true;
        args.group = String::new();
        fs
    } else {
        let mut fs = SysFs::from_env();
        if fs.is_real() {
            if effective_uid() != Some(0) {
                bail!(
                    "kestreld must run as root to control the hardware \
                     (use --simulate DIR to try it on a simulated machine instead)"
                );
            }
        } else if std::env::var_os("KESTREL_FAKE_FIRMWARE")
            .is_some_and(|v| !v.is_empty() && v != "0")
        {
            fs = fs.with_hook(Arc::new(FakeFirmware::default()));
            info!("firmware emulation enabled");
        }
        fs
    };
    if !fs.is_real() {
        warn!(
            "using the simulated machine at {}; the real hardware is not touched",
            fs.root().display()
        );
    }

    let socket = args.socket.unwrap_or_else(ipc::socket_path);
    info!("kestreld {} starting", kestrel_core::VERSION);

    // Early in the boot the platform drivers may still be loading.
    if fs.is_real() && !kestreld::boot::wait_for_hardware(&fs, HARDWARE_WAIT) {
        warn!(
            "no ASUS platform interfaces appeared within {} s; \
             is this an ASUS laptop with the asus-wmi driver loaded?",
            HARDWARE_WAIT.as_secs()
        );
    }

    let mut daemon = Daemon::new(Options::new(fs, &args.config, &args.state_dir));
    daemon.startup();

    let mut server_opts = ServerOptions::new(&socket);
    server_opts.group = (!args.group.is_empty()).then_some(args.group);
    server_opts.watch_sleep = !args.no_sleep_watch;
    let server = kestreld::start(daemon, server_opts)
        .with_context(|| format!("cannot serve on {}", socket.display()))?;
    notify_ready();
    server.wait();
    Ok(())
}
