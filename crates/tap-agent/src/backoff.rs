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

use rand::Rng;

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

    /// Callback representing a failed request whose retries should not line up with other
    /// clients' retries
    ///
    /// Outside a backoff, this starts one of a uniformly random time in
    /// `[0, min(base * 2 ^ retries, cap)]` ("full jitter"), and of at least `at_least`.
    /// During a backoff, the failure belongs to the same episode: it neither shortens the
    /// backoff nor counts as another retry, and only extends it to `at_least`.
    /// Returns the time left in the backoff.
    pub fn fail_jittered(
        &mut self,
        base: Duration,
        cap: Duration,
        at_least: Option<Duration>,
    ) -> Duration {
        let now = Instant::now();
        let at_least = at_least.unwrap_or_default();
        if now < self.failed_backoff_time {
            self.failed_backoff_time = self.failed_backoff_time.max(now + at_least);
        } else {
            let delay = exponential(base, self.failed_count, cap)
                .mul_f64(rand::rng().random::<f64>())
                .max(at_least);
            self.failed_backoff_time = now + delay;
            self.failed_count = self.failed_count.saturating_add(1);
        }
        self.failed_backoff_time - now
    }

    /// Callback representing a successful request that also ends a running backoff
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Returns if backoff is in process
    pub fn in_backoff(&self) -> bool {
        let now = Instant::now();
        now < self.failed_backoff_time
    }

    /// Returns the time left in the backoff
    pub fn remaining(&self) -> Duration {
        self.failed_backoff_time
            .saturating_duration_since(Instant::now())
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

    /// Ends the running backoff, as if its time had passed.
    fn expire(backoff: &mut BackoffInfo) {
        backoff.failed_backoff_time = Instant::now();
    }

    const BASE: Duration = Duration::from_secs(1);
    const CAP: Duration = Duration::from_secs(60);

    #[test]
    fn jittered_backoff_stays_within_its_ceiling() {
        let mut backoff = BackoffInfo::default();
        for episodes in 0..40u32 {
            let delay = backoff.fail_jittered(BASE, CAP, None);
            let ceiling = BASE.saturating_mul(2u32.saturating_pow(episodes)).min(CAP);
            assert!(delay <= ceiling, "{episodes}: {delay:?} > {ceiling:?}");
            expire(&mut backoff);
        }
    }

    #[test]
    fn jittered_backoff_spreads_retries() {
        let mut delays: Vec<_> = (0..100)
            .map(|_| {
                let mut backoff = BackoffInfo::default();
                for _ in 0..10 {
                    backoff.fail_jittered(BASE, CAP, None);
                    expire(&mut backoff);
                }
                backoff.fail_jittered(BASE, CAP, None)
            })
            .collect();
        delays.sort();
        delays.dedup();
        assert!(delays.len() > 90, "{} distinct delays", delays.len());
    }

    /// A failure during a backoff does not replace it: the server's minimum stays.
    #[test]
    fn a_later_failure_keeps_the_running_backoff() {
        for _ in 0..200 {
            let mut backoff = BackoffInfo::default();
            backoff.fail_jittered(BASE, CAP, Some(Duration::from_secs(5)));
            let left = backoff.fail_jittered(BASE, CAP, None);
            assert!(left > Duration::from_millis(4900), "{left:?}");
            assert!(backoff.remaining() > Duration::from_millis(4900));
        }
    }

    /// Failures of several requests in flight during one backoff count as one retry.
    #[test]
    fn simultaneous_failures_escalate_once() {
        for _ in 0..200 {
            let mut backoff = BackoffInfo::default();
            backoff.fail_jittered(BASE, CAP, Some(Duration::from_millis(100)));
            for _ in 0..3 {
                backoff.fail_jittered(BASE, CAP, None);
            }
            assert_eq!(backoff.failed_count, 1);
            expire(&mut backoff);
            let next = backoff.fail_jittered(BASE, CAP, None);
            assert!(next <= 2 * BASE, "{next:?}");
        }
    }

    #[test]
    fn jittered_backoff_honours_the_minimum_and_resets() {
        let mut backoff = BackoffInfo::default();
        let delay = backoff.fail_jittered(BASE, CAP, Some(Duration::from_secs(45)));
        assert!(delay >= Duration::from_secs(45), "{delay:?}");
        assert!(backoff.in_backoff());

        backoff.reset();
        assert!(!backoff.in_backoff());
        assert_eq!(backoff.remaining(), Duration::ZERO);
        let first = backoff.fail_jittered(BASE, CAP, None);
        assert!(first <= BASE, "{first:?}");
    }
}
