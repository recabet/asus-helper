// SPDX-License-Identifier: GPL-3.0-or-later

//! Small helpers that keep hardware writes paced and input signals stable.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Enforces a minimum spacing between operations, per key.
#[derive(Debug, Default)]
pub struct RateLimiter {
    last: HashMap<String, Instant>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// How long the caller has to wait before `key` may run again.
    pub fn remaining(&self, key: &str, min_interval: Duration) -> Duration {
        self.last
            .get(key)
            .map(|t| min_interval.saturating_sub(t.elapsed()))
            .unwrap_or(Duration::ZERO)
    }

    /// Sleep until `min_interval` has passed since the previous operation on
    /// `key`, then record the new one. Nothing is dropped: rapid requests are
    /// spread out instead.
    pub fn wait(&mut self, key: &str, min_interval: Duration) {
        let remaining = self.remaining(key, min_interval);
        if !remaining.is_zero() {
            std::thread::sleep(remaining);
        }
        self.last.insert(key.to_string(), Instant::now());
    }

    /// Non-blocking variant: returns false (and records nothing) when the
    /// previous operation on `key` was too recent.
    pub fn allow(&mut self, key: &str, min_interval: Duration) -> bool {
        if self.remaining(key, min_interval).is_zero() {
            self.last.insert(key.to_string(), Instant::now());
            true
        } else {
            false
        }
    }
}

/// Reports a change of a polled signal only once the new value has been seen
/// on several consecutive samples (for example a flapping AC adapter).
#[derive(Debug, Clone)]
pub struct Debounced<T> {
    stable: Option<T>,
    candidate: Option<T>,
    seen: u32,
    needed: u32,
}

impl<T: PartialEq + Clone> Debounced<T> {
    /// `needed` consecutive identical samples confirm a change (minimum 1).
    pub fn new(needed: u32) -> Self {
        Self {
            stable: None,
            candidate: None,
            seen: 0,
            needed: needed.max(1),
        }
    }

    /// Accept a value as the stable one without reporting a change.
    pub fn reset(&mut self, value: T) {
        self.stable = Some(value);
        self.candidate = None;
        self.seen = 0;
    }

    pub fn current(&self) -> Option<&T> {
        self.stable.as_ref()
    }

    /// Feed a sample. Returns the new value when a change is confirmed.
    pub fn feed(&mut self, sample: T) -> Option<T> {
        if self.stable.as_ref() == Some(&sample) {
            self.candidate = None;
            self.seen = 0;
            return None;
        }
        if self.candidate.as_ref() == Some(&sample) {
            self.seen += 1;
        } else {
            self.candidate = Some(sample.clone());
            self.seen = 1;
        }
        if self.seen >= self.needed {
            self.reset(sample.clone());
            Some(sample)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_spaces_operations() {
        let mut rl = RateLimiter::new();
        let gap = Duration::from_millis(40);
        assert!(rl.allow("profile", gap));
        assert!(!rl.allow("profile", gap));
        // Keys are independent.
        assert!(rl.allow("kbd", gap));

        let start = Instant::now();
        rl.wait("profile", gap);
        assert!(start.elapsed() >= Duration::from_millis(30));
        // A first use never waits.
        let start = Instant::now();
        rl.wait("fresh", Duration::from_secs(5));
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn debounce_requires_consecutive_samples() {
        let mut d = Debounced::new(2);
        d.reset(true);
        assert_eq!(d.feed(true), None);
        assert_eq!(d.feed(false), None);
        // Flap back: the candidate is discarded.
        assert_eq!(d.feed(true), None);
        assert_eq!(d.feed(false), None);
        assert_eq!(d.feed(false), Some(false));
        assert_eq!(d.current(), Some(&false));
        assert_eq!(d.feed(false), None);
    }

    #[test]
    fn debounce_reports_first_value_after_confirmation() {
        let mut d: Debounced<u8> = Debounced::new(1);
        assert_eq!(d.current(), None);
        assert_eq!(d.feed(3), Some(3));
        assert_eq!(d.feed(3), None);
        assert_eq!(d.feed(4), Some(4));
    }
}
