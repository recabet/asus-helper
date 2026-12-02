// SPDX-License-Identifier: GPL-3.0-or-later

//! dGPU telemetry polling.
//!
//! `nvidia-smi` is the only source for GPU temperature and power. Two rules
//! keep it from costing battery life:
//!
//! * it is never run while the GPU is runtime-suspended (that would wake it);
//! * while the GPU is awake, polling happens in bursts with pauses in
//!   between, so that our own queries cannot keep an otherwise idle GPU from
//!   going back to sleep.
//!
//! Polling only happens while a client is actually asking for sensor data.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use asus_helper_core::gpu::{self, Dgpu, GpuTelemetry};
use asus_helper_core::SysFs;

/// Spacing of queries inside a burst.
const QUERY_INTERVAL: Duration = Duration::from_secs(2);
/// Length of a polling burst.
const BURST: Duration = Duration::from_secs(20);
/// Quiet time after a burst in which the GPU may fall asleep.
const PAUSE: Duration = Duration::from_secs(12);
/// A reading older than this is no longer reported.
const MAX_AGE: Duration = Duration::from_secs(18);
/// Interest expires this long after the last sensor request.
const INTEREST: Duration = Duration::from_secs(4);
const POLL_STEP: Duration = Duration::from_millis(500);

#[derive(Default)]
struct Inner {
    latest: Option<(Instant, GpuTelemetry)>,
    requested: Option<Instant>,
}

/// Latest reading, shared between the poller and the daemon.
#[derive(Default)]
pub struct TelemetryCache {
    inner: Mutex<Inner>,
}

impl TelemetryCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Note that a client wants GPU readings.
    pub fn request(&self) {
        self.lock().requested = Some(Instant::now());
    }

    fn wanted(&self) -> bool {
        self.lock()
            .requested
            .is_some_and(|t| t.elapsed() < INTEREST)
    }

    /// The most recent reading, if still fresh.
    pub fn latest(&self) -> Option<GpuTelemetry> {
        self.lock()
            .latest
            .filter(|(at, _)| at.elapsed() < MAX_AGE)
            .map(|(_, t)| t)
    }

    /// Record a reading (`None` clears it, e.g. when the GPU went to sleep).
    pub fn store(&self, reading: Option<GpuTelemetry>) {
        self.lock().latest = reading.map(|t| (Instant::now(), t));
    }
}

/// Decides when the poller may query. Kept separate from the thread so the
/// duty cycle can be tested without waiting.
#[derive(Debug, Default)]
pub struct DutyCycle {
    burst_start: Option<Instant>,
    last_query: Option<Instant>,
    pause_until: Option<Instant>,
}

impl DutyCycle {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Whether a query should be issued at `now`.
    pub fn should_query(&mut self, now: Instant) -> bool {
        if let Some(until) = self.pause_until {
            if now < until {
                return false;
            }
            self.pause_until = None;
            self.burst_start = None;
        }
        let start = *self.burst_start.get_or_insert(now);
        if now.duration_since(start) > BURST {
            self.pause_until = Some(now + PAUSE);
            return false;
        }
        if self
            .last_query
            .is_some_and(|t| now.duration_since(t) < QUERY_INTERVAL)
        {
            return false;
        }
        self.last_query = Some(now);
        true
    }
}

/// Start the background poller.
pub fn spawn_poller(
    fs: SysFs,
    cache: Arc<TelemetryCache>,
    stop: Arc<AtomicBool>,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("gpu-telemetry".into())
        .spawn(move || {
            let mut duty = DutyCycle::default();
            let mut dgpu: Option<Dgpu> = None;
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(POLL_STEP);
                if !cache.wanted() {
                    duty.reset();
                    continue;
                }
                if dgpu
                    .as_ref()
                    .is_none_or(|d| d.runtime_status(&fs).is_none())
                {
                    dgpu = Dgpu::discover(&fs);
                }
                let Some(device) = dgpu.as_ref().filter(|d| d.is_active(&fs)) else {
                    cache.store(None);
                    duty.reset();
                    continue;
                };
                if duty.should_query(Instant::now()) {
                    if let Some(reading) = gpu::query_telemetry(&fs, device) {
                        cache.store(Some(reading));
                    }
                }
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duty_cycle_bursts_then_pauses() {
        let mut duty = DutyCycle::default();
        let t0 = Instant::now();
        assert!(duty.should_query(t0));
        // Too soon after the previous query.
        assert!(!duty.should_query(t0 + Duration::from_millis(500)));
        assert!(duty.should_query(t0 + Duration::from_secs(2)));
        assert!(duty.should_query(t0 + Duration::from_secs(19)));
        // Burst over: pause begins.
        assert!(!duty.should_query(t0 + Duration::from_secs(21)));
        assert!(!duty.should_query(t0 + Duration::from_secs(30)));
        // After the pause a new burst starts.
        assert!(duty.should_query(t0 + Duration::from_secs(34)));
        assert!(duty.should_query(t0 + Duration::from_secs(36)));
    }

    #[test]
    fn cache_expires_interest_and_readings() {
        let cache = TelemetryCache::default();
        assert!(!cache.wanted());
        assert_eq!(cache.latest(), None);
        cache.request();
        assert!(cache.wanted());
        let reading = GpuTelemetry {
            temp_c: Some(60.0),
            power_w: Some(35.0),
            util_percent: Some(12.0),
        };
        cache.store(Some(reading));
        assert_eq!(cache.latest(), Some(reading));
        cache.store(None);
        assert_eq!(cache.latest(), None);
    }
}
