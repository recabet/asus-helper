use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context};
use clap::Parser;
use kestrel_core::config::DEFAULT_CONFIG_PATH;
use kestrel_core::fake::FakeFirmware;
use kestrel_core::{ipc, SysFs};
use kestreld::{Daemon, Options, ServerOptions};
use tracing::{info, warn};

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
    #[arg(long, default_value = "/run/kestrel")]
    state_dir: PathBuf,

    /// Group allowed to control the daemon through the socket.
    #[arg(long, default_value = "wheel")]
    group: String,

    /// Do not watch logind for suspend/resume.
    #[arg(long)]
    no_sleep_watch: bool,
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

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    init_logging();

    let mut fs = SysFs::from_env();
    if fs.is_real() {
        if effective_uid() != Some(0) {
            bail!(
                "kestreld must run as root to control the hardware \
                 (set {} to run against a simulated machine instead)",
                kestrel_core::sysfs::ROOT_ENV
            );
        }
    } else {
        warn!(
            "using the simulated machine at {}; the real hardware is not touched",
            fs.root().display()
        );
        if std::env::var_os("KESTREL_FAKE_FIRMWARE").is_some_and(|v| !v.is_empty() && v != "0") {
            fs = fs.with_hook(Arc::new(FakeFirmware::default()));
            info!("firmware emulation enabled");
        }
    }

    let socket = args.socket.unwrap_or_else(ipc::socket_path);
    info!("kestreld {} starting", kestrel_core::VERSION);

    let mut daemon = Daemon::new(Options::new(fs, &args.config, &args.state_dir));
    daemon.startup();

    let mut server_opts = ServerOptions::new(&socket);
    server_opts.group = Some(args.group);
    server_opts.watch_sleep = !args.no_sleep_watch;
    let server = kestreld::start(daemon, server_opts)
        .with_context(|| format!("cannot serve on {}", socket.display()))?;
    server.wait();
    Ok(())
}
