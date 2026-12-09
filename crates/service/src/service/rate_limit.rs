// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! Per-IP rate limits that forget an IP once it stops sending. Each limiter keeps a small record
//! per IP, and without a cleanup every IP it has seen stays in memory until the service restarts.

use std::{
    hash::Hash,
    sync::{Arc, Weak},
    time::Duration,
};

use axum::{body::Body, http::Response};
use governor::{
    clock::DefaultClock, middleware::NoOpMiddleware, state::keyed::DefaultKeyedStateStore,
    RateLimiter,
};
use tokio::task::JoinHandle;
use tower_governor::{
    errors::GovernorError, governor::GovernorConfigBuilder, key_extractor::KeyExtractor,
    GovernorLayer,
};

/// How often each limiter forgets the IPs that have stopped sending. A record can go about 1 s
/// after an IP's last request, so a short interval keeps the map small when IPs are made up.
const PRUNE_INTERVAL: Duration = Duration::from_secs(10);

type Limiter<Key> = RateLimiter<Key, DefaultKeyedStateStore<Key>, DefaultClock, NoOpMiddleware>;

/// Builds the response to a request that a per-IP limit refused.
pub(crate) type Refusal = fn(GovernorError) -> Response<Body>;

/// Allows 1 request per `replenish` per IP, after a burst of `burst`. Must be called inside a
/// Tokio runtime, which runs the cleanup until the last copy of the layer is dropped.
pub(crate) fn per_ip_rate_limit<K>(
    name: &'static str,
    replenish: Duration,
    burst: u32,
    key_extractor: K,
) -> GovernorLayer<K, NoOpMiddleware>
where
    K: KeyExtractor,
    K::Key: Send + Sync + 'static,
{
    pruned_every(name, replenish, burst, key_extractor, None, PRUNE_INTERVAL).0
}

/// Like [`per_ip_rate_limit`], but answers a refused request with `refusal` instead of the
/// default plain HTTP 429.
pub(crate) fn per_ip_rate_limit_refusing_with<K>(
    name: &'static str,
    replenish: Duration,
    burst: u32,
    key_extractor: K,
    refusal: Refusal,
) -> GovernorLayer<K, NoOpMiddleware>
where
    K: KeyExtractor,
    K::Key: Send + Sync + 'static,
{
    pruned_every(
        name,
        replenish,
        burst,
        key_extractor,
        Some(refusal),
        PRUNE_INTERVAL,
    )
    .0
}

fn pruned_every<K>(
    name: &'static str,
    replenish: Duration,
    burst: u32,
    key_extractor: K,
    refusal: Option<Refusal>,
    every: Duration,
) -> (GovernorLayer<K, NoOpMiddleware>, JoinHandle<()>)
where
    K: KeyExtractor,
    K::Key: Send + Sync + 'static,
{
    let mut builder = GovernorConfigBuilder::default().key_extractor(key_extractor);
    builder.period(replenish).burst_size(burst);
    if let Some(refusal) = refusal {
        builder.error_handler(refusal);
    }
    let config = Arc::new(
        builder
            .finish()
            .expect("per-IP rate limit needs a non-zero replenish period and burst"),
    );
    let cleanup = spawn_cleanup(Arc::downgrade(config.limiter()), every, name);
    (GovernorLayer { config }, cleanup)
}

/// Holds only a weak handle, so the task ends once every copy of the layer is gone.
fn spawn_cleanup<Key>(
    limiter: Weak<Limiter<Key>>,
    every: Duration,
    name: &'static str,
) -> JoinHandle<()>
where
    Key: Clone + Hash + Eq + Send + Sync + 'static,
{
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Some(limiter) = limiter.upgrade() else {
                return;
            };
            let before = limiter.len();
            limiter.retain_recent();
            let after = limiter.len();
            if after < before {
                // Give memory back after a flood, not after every small change.
                if after <= before / 2 {
                    limiter.shrink_to_fit();
                }
                tracing::debug!(
                    limiter = name,
                    before,
                    after,
                    "forgot idle IPs in a rate limiter"
                );
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use tower_governor::key_extractor::PeerIpKeyExtractor;

    use super::*;

    /// An IP that stops sending must not keep a record in the limiter until the service restarts.
    #[tokio::test]
    async fn test_per_ip_rate_limit_forgets_idle_ips() {
        // Arrange
        let (layer, _cleanup) = pruned_every(
            "test",
            Duration::from_millis(100),
            10,
            PeerIpKeyExtractor,
            None,
            Duration::from_millis(50),
        );
        let limiter = layer.config.limiter();
        for last in 1..=3u8 {
            assert!(limiter.check_key(&IpAddr::from([10, 0, 0, last])).is_ok());
        }
        assert_eq!(limiter.len(), 3);

        // Act: the limiter keeps its own clock, so this waits in real time.
        let emptied = tokio::time::timeout(Duration::from_secs(5), async {
            while !limiter.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;

        // Assert
        assert!(
            emptied.is_ok(),
            "{} idle IPs were still held after 5 s",
            limiter.len()
        );
    }

    /// The cleanup must end with the layer, so a rebuilt router or DIPs server leaves no task.
    #[tokio::test]
    async fn test_per_ip_rate_limit_cleanup_ends_with_the_layer() {
        // Arrange
        let (layer, cleanup) = pruned_every(
            "test",
            Duration::from_millis(100),
            10,
            PeerIpKeyExtractor,
            None,
            Duration::from_millis(50),
        );

        // Act
        drop(layer);

        // Assert
        let ended = tokio::time::timeout(Duration::from_secs(5), cleanup).await;
        assert!(
            matches!(ended, Ok(Ok(()))),
            "cleanup still running after 5 s"
        );
    }
}
