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

use std::{
    future::Future,
    time::{Duration, Instant},
};

/// Startup tries each database step this many times before it gives up, waiting 1s, 2s, 4s and 8s.
pub(crate) const STARTUP_ATTEMPTS: u32 = 5;
pub(crate) const STARTUP_FIRST_RETRY_DELAY: Duration = Duration::from_secs(1);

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
    /// This sets the backoff time to max(100ms * 2 ^ retries, 60s)
    pub fn fail(&mut self) {
        // backoff = max(100ms * 2 ^ retries, 60s)
        self.failed_backoff_time = Instant::now()
            + (Duration::from_millis(100) * 2u32.pow(self.failed_count))
                .min(Duration::from_secs(60));
        self.failed_count += 1;
    }

    /// Returns if backoff is in process
    pub fn in_backoff(&self) -> bool {
        let now = Instant::now();
        now < self.failed_backoff_time
    }
}

impl Default for BackoffInfo {
    fn default() -> Self {
        Self {
            failed_count: 0,
            failed_backoff_time: Instant::now(),
        }
    }
}

/// Runs `step` until it succeeds, up to `attempts` times, doubling the wait between tries.
pub(crate) async fn retry_with_backoff<T, F, Fut>(
    step_name: &str,
    attempts: u32,
    first_delay: Duration,
    mut step: F,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    let mut attempt = 1;
    let mut delay = first_delay;
    loop {
        let error = match step().await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if attempt >= attempts {
            tracing::error!(
                step = step_name,
                attempt,
                error = format!("{error:#}"),
                "Startup step failed, giving up"
            );
            return Err(error.context(format!("failed to {step_name} after {attempt} attempts")));
        }
        tracing::warn!(
            step = step_name,
            attempt,
            retry_in = ?delay,
            error = format!("{error:#}"),
            "Startup step failed, retrying"
        );
        tokio::time::sleep(delay).await;
        delay *= 2;
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::retry_with_backoff;

    #[tokio::test(start_paused = true)]
    async fn test_retry_with_backoff_doubles_the_wait_then_gives_up() {
        let start = tokio::time::Instant::now();
        let mut attempt_times = Vec::new();

        let result: anyhow::Result<()> =
            retry_with_backoff("run a failing step", 5, Duration::from_secs(1), || {
                attempt_times.push(start.elapsed());
                async { Err(anyhow::anyhow!("step failed")) }
            })
            .await;

        let error = format!("{:#}", result.unwrap_err());
        assert_eq!(
            error,
            "failed to run a failing step after 5 attempts: step failed"
        );
        let waits_in_secs: Vec<u64> = attempt_times.iter().map(|time| time.as_secs()).collect();
        assert_eq!(waits_in_secs, vec![0, 1, 3, 7, 15]);
    }

    #[tokio::test(start_paused = true)]
    async fn test_retry_with_backoff_returns_the_first_success() {
        let mut attempts = 0;

        let result = retry_with_backoff("run a flaky step", 5, Duration::from_secs(1), || {
            attempts += 1;
            let attempt = attempts;
            async move {
                if attempt < 3 {
                    Err(anyhow::anyhow!("step failed"))
                } else {
                    Ok(attempt)
                }
            }
        })
        .await;

        assert_eq!(result.unwrap(), 3);
    }
}
