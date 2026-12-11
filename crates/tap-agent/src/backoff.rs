// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! # backoff
//!
//! This module is used to provide a helper that keep tracks of exponential backoff information in a
//! non-blocking way. This is important since Actors process one message at a time, and a sleep in
//! the middle would affect performance.
//!
//! This way we just mark something as "in backoff" and just check that information before sending
//! the request.
//!
//! This module is also used by [crate::tracker].

use std::time::{Duration, Instant};

/// Backoff information based on [Instant]
#[derive(Debug, Clone)]
pub struct BackoffInfo {
    failed_count: u32,
    failed_backoff_time: Instant,
}

impl BackoffInfo {
    /// Callback representing a successful request
    ///
    /// This resets the failed_count
    pub fn ok(&mut self) {
        self.failed_count = 0;
    }

    /// Callback representing a failed request
    ///
    /// This sets the backoff time to min(100ms * 2 ^ retries, 60s)
    pub fn fail(&mut self) {
        self.failed_backoff_time = Instant::now()
            + exponential(
                Duration::from_millis(100),
                self.failed_count,
                Duration::from_secs(60),
            );
        self.failed_count = self.failed_count.saturating_add(1);
    }

    /// Returns if backoff is in process
    pub fn in_backoff(&self) -> bool {
        let now = Instant::now();
        now < self.failed_backoff_time
    }
}

/// `min(cap, base * 2 ^ failures)`, without overflow. `2u32.pow` wraps to 0 from 32 failures on
/// in release builds, which would end the backoff altogether.
fn exponential(base: Duration, failures: u32, cap: Duration) -> Duration {
    2u32.checked_pow(failures)
        .map_or(cap, |factor| base.saturating_mul(factor).min(cap))
}

impl Default for BackoffInfo {
    fn default() -> Self {
        Self {
            failed_count: 0,
            failed_backoff_time: Instant::now(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::BackoffInfo;

    /// However many requests fail in a row, the backoff stays at its 60 s cap.
    #[test]
    fn backoff_stays_capped_after_many_failures() {
        let mut backoff = BackoffInfo::default();
        for _ in 0..100 {
            backoff.fail();
        }
        let remaining = backoff.failed_backoff_time - Instant::now();
        assert!(remaining > Duration::from_secs(59), "{remaining:?}");
        assert!(remaining <= Duration::from_secs(60), "{remaining:?}");
    }
}
