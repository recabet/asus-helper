// SPDX-License-Identifier: GPL-3.0-or-later

//! Suspend/resume notifications from systemd-logind.
//!
//! logind emits `PrepareForSleep(true)` before the machine sleeps and
//! `PrepareForSleep(false)` after it wakes up. The firmware forgets custom
//! limits and fan curves across a suspend, so the daemon re-applies its
//! state on the latter.

use std::time::Duration;

use tracing::{debug, info, warn};
use zbus::blocking::{Connection, Proxy};

/// Time given to the hardware after wake-up before state is re-applied.
const RESUME_DELAY: Duration = Duration::from_millis(1500);
/// Pause before reconnecting when the bus is unavailable.
const RETRY_DELAY: Duration = Duration::from_secs(30);

/// Watch for resume on a background thread and call `on_resume` each time.
pub fn spawn_resume_watcher<F>(on_resume: F) -> std::io::Result<()>
where
    F: Fn() + Send + 'static,
{
    std::thread::Builder::new()
        .name("sleep-watch".into())
        .spawn(move || {
            let mut warned = false;
            loop {
                match watch(&on_resume) {
                    Ok(()) => debug!("logind signal stream ended; reconnecting"),
                    Err(e) if !warned => {
                        warn!("cannot watch logind for suspend/resume ({e}); will keep trying");
                        warned = true;
                    }
                    Err(e) => debug!("logind still unavailable: {e}"),
                }
                std::thread::sleep(RETRY_DELAY);
            }
        })?;
    Ok(())
}

fn watch(on_resume: &dyn Fn()) -> zbus::Result<()> {
    let connection = Connection::system()?;
    let manager = Proxy::new(
        &connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )?;
    let signals = manager.receive_signal("PrepareForSleep")?;
    info!("watching logind for suspend/resume");
    for message in signals {
        let going_to_sleep: bool = message.body().deserialize()?;
        if going_to_sleep {
            debug!("system is going to sleep");
        } else {
            std::thread::sleep(RESUME_DELAY);
            on_resume();
        }
    }
    Ok(())
}
