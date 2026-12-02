// SPDX-License-Identifier: GPL-3.0-or-later

//! Tray icon (StatusNotifierItem): quick mode and GPU switching, and a way
//! to show and hide the panel. Runs as its own small process
//! (`asus-helper-gui --tray`); the panel is another process that it starts.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use asus_helper_core::gpu::GpuMode;
use asus_helper_core::ipc::{Request, Status};
use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, RadioGroup, RadioItem, StandardItem, SubMenu};

use crate::icon;
use crate::link::{Link, NoticeKind, Snapshot};

const ICON_SIZES: [u32; 3] = [24, 48, 64];

struct HelperTray {
    link: Link,
    socket: PathBuf,
    snap: Snapshot,
    /// Panel processes started from here that have not been reaped yet.
    children: Vec<Child>,
}

impl HelperTray {
    fn status(&self) -> Option<&Status> {
        self.snap.status.as_deref().filter(|_| self.snap.connected)
    }

    /// Collect panel processes that have exited.
    fn reap(&mut self) {
        self.children
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }

    /// Start `asus-helper-gui`, which either becomes the panel or passes
    /// the request on to the one that is open and exits.
    fn launch(&mut self, extra: &[&str]) {
        self.reap();
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("asus-helper-gui"));
        match Command::new(exe)
            .arg("--socket")
            .arg(&self.socket)
            .args(extra)
            .stdin(Stdio::null())
            .spawn()
        {
            Ok(child) => self.children.push(child),
            Err(e) => notify("asus-helper", &format!("Could not open the panel: {e}")),
        }
    }

    /// A click on the icon opens the panel, a second one closes it again.
    fn toggle_panel(&mut self) {
        self.launch(&[]);
    }

    /// Open the panel, or bring the open one to the front.
    fn show_panel(&mut self) {
        self.launch(&["--show"]);
    }
}

impl ksni::Tray for HelperTray {
    fn id(&self) -> String {
        "asus-helper".into()
    }

    fn title(&self) -> String {
        match self.status() {
            Some(status) => format!("asus-helper: {}", status.mode.active),
            None => "asus-helper".into(),
        }
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::Hardware
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        let mode = self.status().and_then(|s| s.active_mode());
        let profile = mode.map(|m| m.base);
        let accent = icon::accent(profile, mode.is_some_and(|m| !m.is_builtin()));
        ICON_SIZES
            .iter()
            .map(|&size| ksni::Icon {
                width: size as i32,
                height: size as i32,
                data: icon::render_argb(size, accent, icon::needle(profile)),
            })
            .collect()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        let description = match self.status() {
            Some(status) => {
                let mut lines = vec![format!("Mode: {}", status.mode.active)];
                if status.gpu.supported() {
                    let gpu = status
                        .gpu
                        .mode
                        .or(status.gpu.effective)
                        .map_or("unknown", GpuMode::label);
                    lines.push(format!("GPU: {gpu}"));
                    if status.gpu.pending_reboot {
                        lines.push("Reboot required".into());
                    }
                }
                lines.join("\n")
            }
            None => "The daemon is not reachable".into(),
        };
        ksni::ToolTip {
            title: "asus-helper".into(),
            description,
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.toggle_panel();
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = vec![
            StandardItem {
                label: "Open asus-helper".into(),
                activate: Box::new(|tray: &mut Self| tray.show_panel()),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
        ];

        match self.status() {
            Some(status) => {
                let names: Vec<String> = status.mode.modes.iter().map(|m| m.name.clone()).collect();
                let selected = names
                    .iter()
                    .position(|name| *name == status.mode.active)
                    .unwrap_or(0);
                let options = names
                    .iter()
                    .map(|name| RadioItem {
                        label: name.clone(),
                        ..Default::default()
                    })
                    .collect();
                items.push(
                    RadioGroup {
                        selected,
                        select: Box::new(move |tray: &mut Self, index| {
                            if let Some(name) = names.get(index) {
                                tray.link.send(Request::SetMode { name: name.clone() });
                            }
                        }),
                        options,
                    }
                    .into(),
                );

                let gpu = &status.gpu;
                if gpu.supported() {
                    let current = gpu.mode.or(gpu.effective);
                    let modes: Vec<GpuMode> = GpuMode::ALL
                        .into_iter()
                        .filter(|mode| gpu.supports(*mode))
                        .collect();
                    let selected = modes
                        .iter()
                        .position(|mode| Some(*mode) == current)
                        .unwrap_or(0);
                    let options = modes
                        .iter()
                        .map(|mode| RadioItem {
                            label: mode.label().into(),
                            ..Default::default()
                        })
                        .collect();
                    let label = match (current, gpu.pending_reboot) {
                        (Some(mode), true) => format!("GPU: {} (reboot required)", mode.label()),
                        (Some(mode), false) => format!("GPU: {}", mode.label()),
                        (None, _) => "GPU".to_string(),
                    };
                    items.push(MenuItem::Separator);
                    items.push(
                        SubMenu {
                            label,
                            submenu: vec![RadioGroup {
                                selected,
                                select: Box::new(move |tray: &mut Self, index| {
                                    if let Some(mode) = modes.get(index) {
                                        tray.link.send(Request::SetGpuMode {
                                            mode: *mode,
                                            force: false,
                                        });
                                    }
                                }),
                                options,
                            }
                            .into()],
                            ..Default::default()
                        }
                        .into(),
                    );
                }
            }
            None => items.push(
                StandardItem {
                    label: "The daemon is not reachable".into(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            ),
        }

        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: "Quit tray icon".into(),
                // An open panel is a process of its own and stays.
                activate: Box::new(|_tray: &mut Self| std::process::exit(0)),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

/// Best-effort desktop notification; the tray has no window to show errors.
fn notify(title: &str, body: &str) {
    let _ = Command::new("notify-send")
        .args([
            "--app-name=asus-helper",
            "--icon=dialog-warning",
            title,
            body,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .and_then(|mut child| child.wait());
}

pub fn run(socket: PathBuf) -> anyhow::Result<()> {
    let (tx, rx) = mpsc::channel::<()>();
    let link = Link::start(
        socket.clone(),
        false,
        Arc::new(move || {
            let _ = tx.send(());
        }),
    );
    let tray = HelperTray {
        snap: link.snapshot(),
        link: link.clone(),
        socket,
        children: Vec::new(),
    };
    // The session's tray host may come up after us at login; wait for it
    // instead of giving up.
    let handle = tray
        .assume_sni_available(true)
        .spawn()
        .map_err(|e| anyhow::anyhow!("could not create the tray icon: {e}"))?;

    let mut last_notice: Option<Instant> = None;
    loop {
        // Wake up now and then to collect panels that were closed.
        let _ = rx.recv_timeout(Duration::from_secs(5));
        while rx.try_recv().is_ok() {}

        let snap = link.snapshot();
        if let Some(notice) = &snap.notice {
            if last_notice != Some(notice.at) {
                last_notice = Some(notice.at);
                if notice.kind != NoticeKind::Info {
                    notify("asus-helper", &notice.text);
                }
            }
        }
        let alive = handle.update(|tray: &mut HelperTray| {
            tray.snap = snap;
            tray.reap();
        });
        if alive.is_none() {
            anyhow::bail!("the tray service stopped");
        }
    }
}
