//! `asus-helper-gui`: control panel window and tray icon for the asus-helper daemon.

mod app;
mod curve;
mod icon;
mod link;
mod theme;
mod tray;

use std::path::PathBuf;
use std::process::ExitCode;

use asus_helper_core::ipc;
use eframe::egui;

const USAGE: &str = "\
asus-helper control panel

Usage: asus-helper-gui [OPTIONS]

Options:
      --tray           Run as a tray icon (for autostart); a click opens the window
      --tab <TAB>      Page to open: overview (default) or tuning (fans and power limits)
      --socket <PATH>  Daemon socket [default: $ASUS_HELPER_SOCKET or /run/asus-helper/asus-helper.sock]
  -h, --help           Print help
  -V, --version        Print version";

fn run_window(socket: PathBuf, tab: app::Tab) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("asus-helper")
            // Matches asus-helper.desktop, so the compositor can find the icon
            // and window rules can target it.
            .with_app_id("asus-helper")
            .with_inner_size([484.0, 800.0])
            .with_min_inner_size([440.0, 320.0])
            .with_icon(app::window_icon()),
        ..Default::default()
    };
    eframe::run_native(
        "asus-helper",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, socket, tab)))),
    )
    .map_err(|e| anyhow::anyhow!("could not open the window: {e}"))
}

fn main() -> ExitCode {
    let mut tray = false;
    let mut socket: Option<PathBuf> = None;
    let mut tab = app::Tab::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--tray" => tray = true,
            "--socket" => match args.next() {
                Some(path) => socket = Some(PathBuf::from(path)),
                None => {
                    eprintln!("asus-helper-gui: --socket needs a path");
                    return ExitCode::from(2);
                }
            },
            "--tab" => match args.next().as_deref().map(str::parse) {
                Some(Ok(value)) => tab = value,
                Some(Err(e)) => {
                    eprintln!("asus-helper-gui: {e}");
                    return ExitCode::from(2);
                }
                None => {
                    eprintln!("asus-helper-gui: --tab needs a value");
                    return ExitCode::from(2);
                }
            },
            "-h" | "--help" => {
                println!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "-V" | "--version" => {
                println!("asus-helper-gui {}", asus_helper_core::VERSION);
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("asus-helper-gui: unknown argument '{other}'\n\n{USAGE}");
                return ExitCode::from(2);
            }
        }
    }
    let socket = socket.unwrap_or_else(ipc::socket_path);

    let result = if tray {
        tray::run(socket)
    } else {
        run_window(socket, tab)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("asus-helper-gui: {e}");
            ExitCode::FAILURE
        }
    }
}
