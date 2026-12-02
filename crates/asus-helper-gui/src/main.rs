// SPDX-License-Identifier: GPL-3.0-or-later

//! `asus-helper-gui`: the overlay panel, the regular window and the tray icon
//! for the asus-helper daemon.

mod app;
mod curve;
mod icon;
mod instance;
mod link;
mod theme;
mod tray;

use std::path::PathBuf;
use std::process::ExitCode;

use asus_helper_core::ipc;
use eframe::egui;

use crate::app::{Launch, Section};
use crate::instance::{Claim, Message};

const USAGE: &str = "\
asus-helper control panel

Usage: asus-helper-gui [OPTIONS]

Without options this opens a small panel that closes again on Escape or when
another window gets the focus. Running it a second time closes the open
panel, so one key can show and hide it.

Options:
      --window         Open a regular, resizable window instead of the panel
      --no-autohide    Keep the panel open when it loses the focus
      --show           Open the panel if there is none; never close one
      --tray           Run as a tray icon (for autostart); a click toggles the panel
      --section <S>    Unfold a section: fans, keyboard, other, settings or none
      --socket <PATH>  Daemon socket [default: $ASUS_HELPER_SOCKET or /run/asus-helper/asus-helper.sock]
  -h, --help           Print help
  -V, --version        Print version";

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
struct Options {
    tray: bool,
    window: bool,
    autohide: bool,
    show: bool,
    section: Option<Section>,
    socket: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            tray: false,
            window: false,
            autohide: true,
            show: false,
            section: None,
            socket: None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Parsed {
    Run(Options),
    Help,
    Version,
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Parsed, String> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--tray" => options.tray = true,
            "--window" => options.window = true,
            "--no-autohide" => options.autohide = false,
            "--show" => options.show = true,
            "--socket" => {
                let path = args.next().ok_or("--socket needs a path")?;
                options.socket = Some(PathBuf::from(path));
            }
            // --tab is the name this option had before the panel.
            "--section" | "--tab" => {
                let value = args.next().ok_or(format!("{arg} needs a value"))?;
                options.section = Section::parse(&value)?;
            }
            "-h" | "--help" => return Ok(Parsed::Help),
            "-V" | "--version" => return Ok(Parsed::Version),
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    if options.tray && options.window {
        return Err("--tray and --window cannot be combined".to_string());
    }
    Ok(Parsed::Run(options))
}

fn run_panel(launch: Launch) -> anyhow::Result<()> {
    let viewport = egui::ViewportBuilder::default()
        // Matches asus-helper.desktop, so the compositor finds the icon and
        // window rules can target the panel.
        .with_app_id("asus-helper")
        .with_icon(app::window_icon());
    let viewport = if launch.overlay {
        viewport
            .with_title(app::OVERLAY_TITLE)
            .with_inner_size(app::OVERLAY_SIZE)
            .with_min_inner_size(app::OVERLAY_SIZE)
            .with_max_inner_size(app::OVERLAY_SIZE)
            .with_resizable(false)
            .with_decorations(false)
            .with_transparent(true)
            .with_window_level(egui::WindowLevel::AlwaysOnTop)
            // Keeps the panel out of task bars and pagers where the
            // platform has a say in it (X11, Windows).
            .with_window_type(egui::X11WindowType::Utility)
            .with_taskbar(false)
    } else {
        viewport
            .with_title(app::WINDOW_TITLE)
            .with_inner_size([440.0, 760.0])
            .with_min_inner_size([380.0, 320.0])
    };
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "asus-helper",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, launch)))),
    )
    .map_err(|e| anyhow::anyhow!("could not open the window: {e}"))
}

fn run(options: Options) -> anyhow::Result<()> {
    let default_socket = ipc::socket_path();
    let socket = options.socket.unwrap_or_else(|| default_socket.clone());
    if options.tray {
        return tray::run(socket);
    }

    let overlay = !options.window;
    let mut primary = None;
    if overlay {
        // One panel at a time; a second invocation talks to the first.
        if let Some(paths) = instance::Paths::for_session(&socket, &default_socket) {
            let message = if options.show {
                Message::Show
            } else {
                Message::Toggle
            };
            match instance::claim(&paths, message) {
                Ok(Claim::Primary(instance)) => primary = Some(instance),
                Ok(Claim::Delivered | Claim::Dismissed) => return Ok(()),
                // Without the lock the panel still opens; it just is not
                // a toggle.
                Err(e) => eprintln!("asus-helper-gui: single-instance check failed: {e}"),
            }
        }
    }
    run_panel(Launch {
        socket,
        overlay,
        autohide: options.autohide,
        section: options.section,
        instance: primary,
    })
}

fn main() -> ExitCode {
    let options = match parse_args(std::env::args().skip(1)) {
        Ok(Parsed::Run(options)) => options,
        Ok(Parsed::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Version) => {
            println!("asus-helper-gui {}", asus_helper_core::VERSION);
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("asus-helper-gui: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("asus-helper-gui: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Parsed, String> {
        parse_args(args.iter().map(|a| (*a).to_string()))
    }

    #[test]
    fn the_overlay_is_the_default() {
        assert_eq!(parse(&[]), Ok(Parsed::Run(Options::default())));
        let Ok(Parsed::Run(options)) = parse(&[]) else {
            unreachable!()
        };
        assert!(!options.window && options.autohide && !options.show);
    }

    #[test]
    fn options_are_understood() {
        assert_eq!(
            parse(&[
                "--no-autohide",
                "--section",
                "fans",
                "--socket",
                "/tmp/x.sock"
            ]),
            Ok(Parsed::Run(Options {
                autohide: false,
                section: Some(Section::Fans),
                socket: Some(PathBuf::from("/tmp/x.sock")),
                ..Options::default()
            }))
        );
        assert_eq!(
            parse(&["--window", "--tab", "tuning"]),
            Ok(Parsed::Run(Options {
                window: true,
                section: Some(Section::Fans),
                ..Options::default()
            }))
        );
        assert_eq!(
            parse(&["--show", "--tab", "overview"]),
            Ok(Parsed::Run(Options {
                show: true,
                ..Options::default()
            }))
        );
        assert_eq!(parse(&["--help"]), Ok(Parsed::Help));
        assert_eq!(parse(&["-V"]), Ok(Parsed::Version));
    }

    #[test]
    fn mistakes_are_reported() {
        assert!(parse(&["--socket"]).is_err());
        assert!(parse(&["--section", "matrix"]).is_err());
        assert!(parse(&["--frobnicate"]).is_err());
        assert!(parse(&["--tray", "--window"]).is_err());
    }
}
