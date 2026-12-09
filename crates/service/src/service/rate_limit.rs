// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! Per-IP rate limits that forget an IP once it stops sending. Each limiter keeps a small record
//! per IP, and without a cleanup every IP it has seen stays in memory until the service restarts.

use std::{sync::Arc, time::Duration};

use governor::middleware::NoOpMiddleware;
use tower_governor::{governor::GovernorConfigBuilder, key_extractor::KeyExtractor, GovernorLayer};

/// How often each limiter forgets the IPs that have stopped sending.
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

/// Allows 1 request per `replenish` per IP, after a burst of `burst`. Must be called inside a
/// Tokio runtime, which runs the cleanup every minute until the last copy of the layer is dropped.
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
    pruned_every(name, replenish, burst, key_extractor, PRUNE_INTERVAL)
}

fn pruned_every<K>(
    name: &'static str,
    replenish: Duration,
    burst: u32,
    key_extractor: K,
    every: Duration,
) -> GovernorLayer<K, NoOpMiddleware>
where
    K: KeyExtractor,
    K::Key: Send + Sync + 'static,
{
    let config = Arc::new(
        GovernorConfigBuilder::default()
            .per_millisecond(replenish.as_millis() as u64)
            .burst_size(burst)
            .key_extractor(key_extractor)
            .finish()
            .expect("per-IP rate limit config invariants"),
    );
    // A weak handle, so the cleanup ends once every copy of the layer is gone.
    let limiter = Arc::downgrade(config.limiter());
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
            // Give memory back after a flood, not after every small change.
            if after <= before / 2 && after < before {
                limiter.shrink_to_fit();
            }
            tracing::debug!(
                limiter = name,
                before,
                after,
                "forgot idle IPs in a rate limiter"
            );
        }
    });
    GovernorLayer { config }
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
        let layer = pruned_every(
            "test",
            Duration::from_millis(100),
            10,
            PeerIpKeyExtractor,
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
}
