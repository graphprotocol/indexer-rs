// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! This is a module that reimplements eventuals using
//! tokio::watch module and fixing some problems that eventuals
//! usually carry like initializing things without initializing
//! its values

pub mod notifications;

use std::{future::Future, time::Duration};

use tokio::{
    select,
    sync::watch::{self, Ref},
    task::JoinHandle,
    time::{self, sleep},
};

/// Maximum number of attempts made by [`new_watcher_with_initial_retry`]
/// to fetch the initial value.
const INITIAL_FETCH_MAX_ATTEMPTS: u32 = 10;
/// Delay before the first retry of the initial fetch. It doubles after
/// every failed attempt, up to [`INITIAL_FETCH_MAX_BACKOFF`].
const INITIAL_FETCH_BASE_BACKOFF: Duration = Duration::from_secs(1);
const INITIAL_FETCH_MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Creates a new watcher that auto initializes it with initial_value
/// and updates it given an interval
///
/// If the initial fetch fails, the error is returned immediately.
/// See [`new_watcher_with_initial_retry`] for a variant that retries it.
pub async fn new_watcher<T, F, Fut>(
    interval: Duration,
    function: F,
) -> anyhow::Result<watch::Receiver<T>>
where
    F: Fn() -> Fut + Send + 'static,
    T: Sync + Send + 'static,
    Fut: Future<Output = anyhow::Result<T>> + Send,
{
    let initial_value = function().await?;
    Ok(spawn_watcher(interval, function, initial_value))
}

/// Like [`new_watcher`], but retries the initial fetch with capped
/// exponential backoff instead of failing on the first error.
///
/// Use this for watchers created at startup whose source can be briefly
/// unavailable, such as the network subgraph. Without it, a short outage
/// during a restart turns into a crash loop. The error of the last attempt
/// is returned after [`INITIAL_FETCH_MAX_ATTEMPTS`] failed attempts, so a
/// persistent failure (for example a misconfigured URL) still stops startup.
pub async fn new_watcher_with_initial_retry<T, F, Fut>(
    interval: Duration,
    function: F,
) -> anyhow::Result<watch::Receiver<T>>
where
    F: Fn() -> Fut + Send + 'static,
    T: Sync + Send + 'static,
    Fut: Future<Output = anyhow::Result<T>> + Send,
{
    let mut backoff = INITIAL_FETCH_BASE_BACKOFF;
    let mut attempt = 1;
    let initial_value = loop {
        match function().await {
            Ok(value) => break value,
            Err(err) if attempt >= INITIAL_FETCH_MAX_ATTEMPTS => {
                return Err(err.context(format!(
                    "Failed to initialize watcher after {attempt} attempts"
                )));
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    attempt,
                    max_attempts = INITIAL_FETCH_MAX_ATTEMPTS,
                    retry_in = ?backoff,
                    "There was an error while initializing watcher, retrying"
                );
                sleep(backoff).await;
                backoff = (backoff * 2).min(INITIAL_FETCH_MAX_BACKOFF);
                attempt += 1;
            }
        }
    };
    Ok(spawn_watcher(interval, function, initial_value))
}

/// Spawns the task that keeps the watcher updated, starting from
/// `initial_value`.
fn spawn_watcher<T, F, Fut>(interval: Duration, function: F, initial_value: T) -> watch::Receiver<T>
where
    F: Fn() -> Fut + Send + 'static,
    T: Sync + Send + 'static,
    Fut: Future<Output = anyhow::Result<T>> + Send,
{
    let (tx, rx) = watch::channel(initial_value);

    tokio::spawn(async move {
        let mut time_interval = time::interval(interval);
        time_interval.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        loop {
            time_interval.tick().await;
            let result = function().await;
            match result {
                Ok(value) => {
                    if tx.send(value).is_err() {
                        tracing::debug!("Watcher channel closed, stopping watcher task");
                        break;
                    }
                }
                Err(err) => {
                    // TODO mark it as delayed
                    tracing::warn!(error = %err, "There was an error while updating watcher");
                    // Sleep for a bit before we retry
                    sleep(interval.div_f32(2.0)).await;
                }
            }
        }
    });
    rx
}

/// Join two watch::Receiver
pub fn join_and_map_watcher<T1, T2, T3, F>(
    mut receiver_1: watch::Receiver<T1>,
    mut receiver_2: watch::Receiver<T2>,
    map_function: F,
) -> watch::Receiver<T3>
where
    T1: Clone + Send + Sync + 'static,
    T2: Clone + Send + Sync + 'static,
    T3: Send + Sync + 'static,
    F: Fn((T1, T2)) -> T3 + Send + 'static,
{
    let initial_value = map_function((receiver_1.borrow().clone(), receiver_2.borrow().clone()));
    let (tx, rx) = watch::channel(initial_value);

    tokio::spawn(async move {
        loop {
            select! {
                Ok(())= receiver_1.changed() =>{},
                Ok(())= receiver_2.changed() =>{},
                else=>{
                    tracing::debug!("Watcher source receiver dropped, stopping combined watcher task");
                    break;
                }
            }

            let current_val_1 = receiver_1.borrow().clone();
            let current_val_2 = receiver_2.borrow().clone();
            let mapped_value = map_function((current_val_1, current_val_2));
            if tx.send(mapped_value).is_err() {
                tracing::debug!("Watcher channel closed, stopping combined watcher task");
                break;
            }
        }
    });
    rx
}

// Replacement for pipe_async function in eventuals
// Listen to the changes in a receiver and runs parametric function
pub fn watch_pipe<T, F, Fut>(rx: watch::Receiver<T>, function: F) -> JoinHandle<()>
where
    T: Clone + Send + Sync + 'static,
    F: Fn(Ref<'_, T>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let mut rx = rx;
        let value = rx.borrow();
        function(value).await;
        loop {
            let res = rx.changed().await;
            match res {
                Ok(_) => {
                    let value = rx.borrow();
                    function(value).await;
                }
                Err(err) => {
                    tracing::error!("There was an error piping the watcher results: {err}");
                    break;
                }
            };
        }
    })
}

// Maps all outputs of Receiver into a new watcher
pub fn map_watcher<T1, T2, F>(
    mut receiver: watch::Receiver<T1>,
    map_function: F,
) -> watch::Receiver<T2>
where
    T1: Clone + Send + Sync + 'static,
    T2: Send + Sync + 'static,
    F: Fn(T1) -> T2 + Send + 'static,
{
    let initial_value = map_function(receiver.borrow().clone());
    let (tx, rx) = watch::channel(initial_value);

    tokio::spawn(async move {
        loop {
            select! {
                Ok(())= receiver.changed() =>{},
                else=>{
                    tracing::debug!("Watcher source receiver dropped, stopping mapped watcher task");
                    break;
                }
            }

            let current_val = receiver.borrow().clone();
            let mapped_value = map_function(current_val);
            if tx.send(mapped_value).is_err() {
                tracing::debug!("Watcher channel closed, stopping mapped watcher task");
                break;
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    };

    use super::*;

    /// Returns a closure that fails `failures` times, then returns `value`,
    /// plus a counter of how many times it was called.
    fn failing_then_ok(
        failures: u32,
        value: u32,
    ) -> (
        impl Fn() -> std::future::Ready<anyhow::Result<u32>> + Send + 'static,
        Arc<AtomicU32>,
    ) {
        let calls = Arc::new(AtomicU32::new(0));
        let counter = calls.clone();
        let function = move || {
            let call = counter.fetch_add(1, Ordering::SeqCst);
            std::future::ready(if call < failures {
                Err(anyhow::anyhow!("network subgraph unavailable"))
            } else {
                Ok(value)
            })
        };
        (function, calls)
    }

    #[tokio::test(start_paused = true)]
    async fn initial_retry_recovers_from_transient_errors() {
        let (function, calls) = failing_then_ok(2, 42);

        let rx = new_watcher_with_initial_retry(Duration::from_secs(60), function)
            .await
            .expect("watcher should initialize once the source recovers");

        assert_eq!(*rx.borrow(), 42);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn initial_retry_gives_up_after_max_attempts() {
        let (function, calls) = failing_then_ok(u32::MAX, 0);

        let err = new_watcher_with_initial_retry(Duration::from_secs(60), function)
            .await
            .expect_err("watcher should give up when the source never recovers");

        assert_eq!(calls.load(Ordering::SeqCst), INITIAL_FETCH_MAX_ATTEMPTS);
        assert!(format!("{err:#}").contains("network subgraph unavailable"));
    }

    #[tokio::test]
    async fn new_watcher_fails_fast_on_initial_error() {
        let (function, calls) = failing_then_ok(1, 42);

        new_watcher(Duration::from_secs(60), function)
            .await
            .expect_err("new_watcher should return the initial error");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
