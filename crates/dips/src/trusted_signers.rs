// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! Trust gate for incoming agreement proposals: require the recovered EIP-712
//! signer to hold the on-chain `AGREEMENT_MANAGER_ROLE` (read from the
//! indexing-payments-subgraph), gating on the signer, never the spoofable payer.

use async_trait::async_trait;
use thegraph_core::alloy::primitives::Address;

use crate::DipsError;

/// Source of truth for which signers may send agreement proposals.
#[async_trait]
pub trait TrustedSignerSource: std::fmt::Debug + Send + Sync {
    /// Confirm `signer` may send agreement proposals. `Ok` = trusted;
    /// `SenderNotTrusted` = not a role holder as of the last successful read; any other
    /// error means the check failed and the caller should treat it as transient and retry.
    async fn verify_trusted(&self, signer: Address) -> Result<(), DipsError>;
}

/// A fixed set of trusted signers. Used in tests and as a simple in-memory
/// source; production uses [`SubgraphTrustedSigners`].
#[derive(Debug, Clone, Default)]
pub struct StaticTrustedSigners(pub std::collections::HashSet<Address>);

#[async_trait]
impl TrustedSignerSource for StaticTrustedSigners {
    async fn verify_trusted(&self, signer: Address) -> Result<(), DipsError> {
        if self.0.contains(&signer) {
            Ok(())
        } else {
            Err(DipsError::SenderNotTrusted { signer })
        }
    }
}

#[cfg(feature = "db")]
pub use subgraph::SubgraphTrustedSigners;

#[cfg(feature = "db")]
mod subgraph {
    use std::{
        collections::HashSet,
        sync::{Arc, RwLock},
        time::Duration,
    };

    use async_trait::async_trait;
    use indexer_monitor::SubgraphClient;
    use indexer_query::agreement_manager_roles::{self, AgreementManagerRolesQuery};
    use thegraph_core::alloy::primitives::{keccak256, Address};
    use tokio::time::Instant;

    use super::TrustedSignerSource;
    use crate::DipsError;

    /// Page size for the holder query. The manager set is tiny in practice, so one
    /// page almost always suffices; the fetch still pages so a larger set can't be
    /// silently truncated.
    const ROLE_PAGE_SIZE: i64 = 1000;

    /// Waits between retries of a failed refresh.
    const REFRESH_BACKOFFS: [Duration; 4] = [
        Duration::from_secs(10),
        Duration::from_secs(30),
        Duration::from_secs(60),
        Duration::from_secs(120),
    ];

    #[derive(Default)]
    struct RoleCache {
        holders: HashSet<Address>,
        /// When the holder set was last fetched successfully.
        last_success: Option<Instant>,
        /// Whether the latest fetch failed, so a grant since `last_success` may be missing.
        last_fetch_failed: bool,
    }

    /// Caches the AGREEMENT_MANAGER_ROLE holder set, refreshed on a timer only, so no
    /// sender can make the service query the subgraph. A newly granted signer is trusted
    /// from the next refresh. Through an outage the set is used for a bounded window.
    pub struct SubgraphTrustedSigners {
        subgraph: &'static SubgraphClient,
        cache: Arc<RwLock<RoleCache>>,
        /// Oldest a successful fetch may be before a cache hit stops being
        /// trusted: the bounded fail-open window. Set to the refresh interval
        /// plus a grace period so a healthy deploy never trips it.
        max_stale: Duration,
        /// Largest gap between the subgraph head and wall-clock that is still
        /// trusted; past it the data is treated as unreliable. 0 disables it.
        max_chain_lag: Duration,
        /// Holder-query page size. Production uses [`ROLE_PAGE_SIZE`]; tests set a
        /// small value to exercise pagination.
        page_size: i64,
        /// [`REFRESH_BACKOFFS`] in production; tests shorten them.
        backoffs: &'static [Duration],
    }

    impl std::fmt::Debug for SubgraphTrustedSigners {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("SubgraphTrustedSigners")
                .field("max_stale", &self.max_stale)
                .field("max_chain_lag", &self.max_chain_lag)
                .finish_non_exhaustive()
        }
    }

    impl SubgraphTrustedSigners {
        /// Construct the source without fetching or starting the refresh task.
        fn new(
            subgraph: &'static SubgraphClient,
            max_stale: Duration,
            max_chain_lag: Duration,
        ) -> Arc<Self> {
            Self::new_with_page_size(subgraph, max_stale, max_chain_lag, ROLE_PAGE_SIZE)
        }

        fn new_with_page_size(
            subgraph: &'static SubgraphClient,
            max_stale: Duration,
            max_chain_lag: Duration,
            page_size: i64,
        ) -> Arc<Self> {
            Arc::new(Self {
                subgraph,
                cache: Arc::new(RwLock::new(RoleCache::default())),
                max_stale,
                max_chain_lag,
                page_size,
                backoffs: &REFRESH_BACKOFFS,
            })
        }

        /// Build the source, seed it once (best-effort), and start the periodic
        /// refresh. A failed initial fetch is logged, not fatal: proposals are
        /// rejected as transient until the first successful fetch.
        pub async fn spawn(
            subgraph: &'static SubgraphClient,
            refresh_interval: Duration,
            failopen_grace: Duration,
            max_chain_lag: Duration,
        ) -> Arc<Self> {
            let this = Self::new(subgraph, refresh_interval + failopen_grace, max_chain_lag);

            let seeded = match this.refresh().await {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "initial agreement-manager role fetch failed; DIPs proposals \
                         will be rejected as transient until it succeeds"
                    );
                    false
                }
            };

            let bg = this.clone();
            tokio::spawn(async move {
                // Proposals are only checked against a fetched set, so don't leave a
                // failed first fetch until the first scheduled refresh.
                if !seeded {
                    bg.refresh_with_retry(refresh_interval).await;
                }
                let mut tick = tokio::time::interval(refresh_interval);
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                tick.tick().await; // the immediate first tick; the set was just fetched
                loop {
                    tick.tick().await;
                    bg.refresh_with_retry(refresh_interval).await;
                }
            });

            this
        }

        /// Refresh, retrying a failed fetch on a short backoff. It stops retrying only
        /// while the cached set will still be usable at the next scheduled refresh,
        /// `next_refresh_in` from now; otherwise proposals would be refused meanwhile.
        async fn refresh_with_retry(&self, next_refresh_in: Duration) {
            let mut attempt = 0;
            loop {
                let Err(e) = self.refresh().await else {
                    return;
                };
                let lasts_until_next = self
                    .cache
                    .read()
                    .unwrap()
                    .last_success
                    .is_some_and(|t| t.elapsed() + next_refresh_in < self.max_stale);
                if attempt >= self.backoffs.len() && lasts_until_next {
                    tracing::warn!(
                        error = %e,
                        "agreement-manager role refresh still failing; \
                         waiting for the next scheduled refresh"
                    );
                    return;
                }
                // Without a usable set every proposal is turned away, so keep trying at
                // the longest backoff instead of waiting for the next scheduled refresh.
                let backoff = self.backoffs[attempt.min(self.backoffs.len() - 1)];
                tracing::warn!(
                    error = %e,
                    ?backoff,
                    "agreement-manager role refresh failed; retrying"
                );
                tokio::time::sleep(backoff).await;
                attempt += 1;
            }
        }

        fn is_fresh(&self, last_success: Option<Instant>) -> bool {
            last_success.is_some_and(|t| t.elapsed() < self.max_stale)
        }

        /// Fetch the whole holder set and swap it into the cache. A failed fetch
        /// leaves the last good set in place. Only startup and the refresh task
        /// call this, one after the other, so fetches never overlap.
        async fn refresh(&self) -> Result<(), DipsError> {
            match self.fetch_holders().await {
                Ok(holders) => {
                    let now_unix = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    let mut cache = self.cache.write().unwrap();
                    cache.holders = holders;
                    cache.last_success = Some(Instant::now());
                    cache.last_fetch_failed = false;
                    crate::metrics::ROLE_SET_SIZE.set(cache.holders.len() as i64);
                    crate::metrics::ROLE_LAST_REFRESH_TIMESTAMP.set(now_unix);
                    Ok(())
                }
                Err(e) => {
                    self.cache.write().unwrap().last_fetch_failed = true;
                    Err(DipsError::TrustVerificationUnavailable(e.to_string()))
                }
            }
        }

        async fn fetch_holders(&self) -> anyhow::Result<HashSet<Address>> {
            // Derive the role id from its name so it can never drift from the
            // on-chain AGREEMENT_MANAGER_ROLE constant.
            let role = format!("0x{:x}", keccak256(b"AGREEMENT_MANAGER_ROLE"));

            let mut holders = HashSet::new();
            let mut last = String::new();
            let mut block_hash: Option<String> = None;
            let mut head_timestamp: Option<i64> = None;
            let mut first_page = true;

            loop {
                let data = self
                    .subgraph
                    .query::<AgreementManagerRolesQuery, _>(agreement_manager_roles::Variables {
                        role: role.clone(),
                        first: self.page_size,
                        last: last.clone(),
                        block: block_hash.clone().map(|hash| {
                            agreement_manager_roles::Block_height {
                                hash: Some(hash),
                                number: None,
                                number_gte: None,
                            }
                        }),
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("role-holder query failed: {e}"))?;

                // The first page fixes the head timestamp (for the staleness guard)
                // and the block that later pages pin to for a consistent read.
                if first_page {
                    first_page = false;
                    if let Some(meta) = data.meta.as_ref() {
                        head_timestamp = meta.block.timestamp;
                        block_hash = meta.block.hash.clone();
                    }
                }

                let page_len = data.role_assignments.len();
                for row in data.role_assignments {
                    last = row.id;
                    let account = row.account.parse::<Address>().map_err(|e| {
                        anyhow::anyhow!("invalid role-holder account {:?}: {e}", row.account)
                    })?;
                    holders.insert(account);
                }
                if (page_len as i64) < self.page_size {
                    break;
                }
            }

            // A badly-lagging subgraph may be missing recent grants or revokes,
            // so treat it as unreliable rather than trusting a stale role set.
            let max_lag = self.max_chain_lag.as_secs() as i64;
            if max_lag > 0 {
                let timestamp = head_timestamp.ok_or_else(|| {
                    anyhow::anyhow!(
                        "indexing-payments subgraph returned no block timestamp; \
                         cannot verify agreement-manager role freshness"
                    )
                })?;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|e| anyhow::anyhow!("system time before unix epoch: {e}"))?
                    .as_secs() as i64;
                let lag = now - timestamp;
                if lag > max_lag {
                    return Err(anyhow::anyhow!(
                        "indexing-payments subgraph is {lag}s behind wall-clock (max {max_lag}s); \
                         treating agreement-manager role data as unreliable"
                    ));
                }
            }

            if holders.is_empty() {
                tracing::warn!(
                    "agreement-manager role set is empty; all DIPs proposals will be \
                     rejected as untrusted"
                );
            }
            Ok(holders)
        }
    }

    #[async_trait]
    impl TrustedSignerSource for SubgraphTrustedSigners {
        async fn verify_trusted(&self, signer: Address) -> Result<(), DipsError> {
            let cache = self.cache.read().unwrap();
            // Never fetched, or the last good fetch is past the fail-open window:
            // answer "retry later" rather than refuse, since this isn't a real "no".
            if !self.is_fresh(cache.last_success) {
                return Err(DipsError::TrustVerificationUnavailable(
                    "no agreement-manager role set fetched within the fail-open window".to_string(),
                ));
            }
            match (cache.holders.contains(&signer), cache.last_fetch_failed) {
                (true, false) => Ok(()),
                (true, true) => {
                    tracing::warn!(
                        %signer,
                        "agreement-manager role refresh is failing; admitting known \
                         signer from cached set within fail-open window"
                    );
                    Ok(())
                }
                (false, false) => Err(DipsError::SenderNotTrusted { signer }),
                (false, true) => Err(DipsError::TrustVerificationUnavailable(
                    "agreement-manager role set could not be re-read, and the signer is not \
                     in the last good copy"
                        .to_string(),
                )),
            }
        }
    }

    #[cfg(test)]
    mod test {
        use std::time::Duration;

        use indexer_monitor::{DeploymentDetails, SubgraphClient};
        use serde_json::json;
        use thegraph_core::alloy::primitives::{address, Address};
        use wiremock::{
            matchers::{body_partial_json, method},
            Mock, MockServer, ResponseTemplate,
        };

        use super::*;

        const HOLDER: Address = address!("f39fd6e51aad88f6f4ce6ab8827279cfffb92266");
        const STRANGER: Address = address!("0000000000000000000000000000000000000099");

        fn now_secs() -> i64 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
        }

        /// A graphql_client response body for the role query: one `roleAssignments`
        /// row per account (with a synthetic id cursor) plus the `_meta` head.
        fn holders_body(accounts: &[Address], timestamp: i64) -> serde_json::Value {
            roles_page(accounts, 1, timestamp)
        }

        /// Like [`holders_body`] but with id cursors starting at `first_id`, so a
        /// test can stitch several pages together (ids must strictly increase).
        fn roles_page(accounts: &[Address], first_id: usize, timestamp: i64) -> serde_json::Value {
            json!({
                "data": {
                    "meta": { "block": { "number": 1, "hash": null, "timestamp": timestamp } },
                    "roleAssignments": accounts
                        .iter()
                        .enumerate()
                        .map(|(i, a)| json!({
                            "id": format!("0x{:064x}", first_id + i),
                            "account": a,
                        }))
                        .collect::<Vec<_>>(),
                }
            })
        }

        async fn leak_client(server: &MockServer) -> &'static SubgraphClient {
            Box::leak(Box::new(
                SubgraphClient::new(
                    reqwest::Client::new(),
                    None,
                    DeploymentDetails::for_query_url(&server.uri()).unwrap(),
                )
                .await,
            ))
        }

        async fn client_always(
            template: ResponseTemplate,
        ) -> (&'static SubgraphClient, MockServer) {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(template)
                .mount(&server)
                .await;
            let client = leak_client(&server).await;
            (client, server)
        }

        #[tokio::test]
        async fn known_signer_passes() {
            let (client, _server) = client_always(
                ResponseTemplate::new(200).set_body_json(holders_body(&[HOLDER], now_secs())),
            )
            .await;
            let src = SubgraphTrustedSigners::new(client, Duration::from_secs(60), Duration::ZERO);
            src.refresh().await.unwrap();

            assert!(src.verify_trusted(HOLDER).await.is_ok());
        }

        #[tokio::test]
        async fn unknown_signer_rejected_after_refresh() {
            let (client, _server) = client_always(
                ResponseTemplate::new(200).set_body_json(holders_body(&[HOLDER], now_secs())),
            )
            .await;
            let src = SubgraphTrustedSigners::new(client, Duration::from_secs(60), Duration::ZERO);
            src.refresh().await.unwrap();

            assert!(matches!(
                src.verify_trusted(STRANGER).await,
                Err(DipsError::SenderNotTrusted { .. })
            ));
        }

        #[tokio::test]
        async fn empty_role_set_rejects() {
            let (client, _server) = client_always(
                ResponseTemplate::new(200).set_body_json(holders_body(&[], now_secs())),
            )
            .await;
            let src = SubgraphTrustedSigners::new(client, Duration::from_secs(60), Duration::ZERO);
            src.refresh().await.unwrap();

            assert!(matches!(
                src.verify_trusted(HOLDER).await,
                Err(DipsError::SenderNotTrusted { .. })
            ));
        }

        #[tokio::test]
        async fn unreachable_subgraph_is_transient() {
            let (client, _server) = client_always(ResponseTemplate::new(500)).await;
            let src = SubgraphTrustedSigners::new(client, Duration::from_secs(60), Duration::ZERO);
            assert!(src.refresh().await.is_err());

            assert!(matches!(
                src.verify_trusted(HOLDER).await,
                Err(DipsError::TrustVerificationUnavailable(_))
            ));
        }

        #[tokio::test]
        async fn stale_subgraph_head_is_transient() {
            // Head far behind wall-clock with a 60s tolerance: treated as unreliable.
            let (client, _server) =
                client_always(ResponseTemplate::new(200).set_body_json(holders_body(&[HOLDER], 1)))
                    .await;
            let src = SubgraphTrustedSigners::new(
                client,
                Duration::from_secs(60),
                Duration::from_secs(60),
            );
            assert!(src.refresh().await.is_err());

            assert!(matches!(
                src.verify_trusted(HOLDER).await,
                Err(DipsError::TrustVerificationUnavailable(_))
            ));
        }

        #[tokio::test]
        async fn known_signer_fails_closed_past_window() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(holders_body(&[HOLDER], now_secs())),
                )
                .mount(&server)
                .await;
            let client = leak_client(&server).await;

            // Tiny window so the cache ages out within the test. Chain-lag check off.
            let src =
                SubgraphTrustedSigners::new(client, Duration::from_millis(400), Duration::ZERO);
            src.refresh().await.unwrap();
            assert!(
                src.verify_trusted(HOLDER).await.is_ok(),
                "a known holder passes from cache while the window is fresh"
            );

            // The subgraph goes down and the cache ages past the window.
            server.reset().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;
            tokio::time::sleep(Duration::from_millis(600)).await;
            assert!(src.refresh().await.is_err());

            assert!(
                matches!(
                    src.verify_trusted(HOLDER).await,
                    Err(DipsError::TrustVerificationUnavailable(_))
                ),
                "past the window with the subgraph down, even a known holder fails closed"
            );
        }

        #[tokio::test]
        async fn paginates_through_all_holders() {
            // Page size 2 against three holders forces a second page: page 1 is
            // full (ids 1-2), page 2 partial (id 3), selected by the id_gt cursor
            // carried in the request body. All three must end up trusted.
            const A: Address = address!("0000000000000000000000000000000000000001");
            const B: Address = address!("0000000000000000000000000000000000000002");
            const C: Address = address!("0000000000000000000000000000000000000003");

            let server = MockServer::start().await;
            // First page: empty cursor.
            Mock::given(method("POST"))
                .and(body_partial_json(json!({ "variables": { "last": "" } })))
                .respond_with(ResponseTemplate::new(200).set_body_json(roles_page(
                    &[A, B],
                    1,
                    now_secs(),
                )))
                .mount(&server)
                .await;
            // Second page: cursor is page 1's last id.
            let page1_last = format!("0x{:064x}", 2);
            Mock::given(method("POST"))
                .and(body_partial_json(
                    json!({ "variables": { "last": page1_last } }),
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(roles_page(
                    &[C],
                    3,
                    now_secs(),
                )))
                .mount(&server)
                .await;
            let client = leak_client(&server).await;

            let src = SubgraphTrustedSigners::new_with_page_size(
                client,
                Duration::from_secs(60),
                Duration::ZERO,
                2,
            );
            src.refresh().await.unwrap();

            for holder in [A, B, C] {
                assert!(
                    src.verify_trusted(holder).await.is_ok(),
                    "holder {holder} from a later page should be trusted"
                );
            }
        }

        #[tokio::test]
        async fn known_holder_served_from_cache_during_outage() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(holders_body(&[HOLDER], now_secs())),
                )
                .mount(&server)
                .await;
            let client = leak_client(&server).await;
            let src = SubgraphTrustedSigners::new(client, Duration::from_secs(60), Duration::ZERO);
            src.refresh().await.unwrap();

            // The subgraph goes down; within the window the last good set still answers.
            server.reset().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;
            assert!(src.refresh().await.is_err());
            assert!(
                src.verify_trusted(HOLDER).await.is_ok(),
                "a known holder is admitted from cache while the subgraph is down"
            );
            // A grant since the last good read may be missing, so this is "retry later".
            assert!(matches!(
                src.verify_trusted(STRANGER).await,
                Err(DipsError::TrustVerificationUnavailable(_))
            ));
        }

        #[tokio::test]
        async fn fresh_head_within_lag_tolerance_passes() {
            let (client, _server) = client_always(
                ResponseTemplate::new(200).set_body_json(holders_body(&[HOLDER], now_secs())),
            )
            .await;
            // Non-zero lag tolerance with a head at ~now: lag is inside tolerance,
            // so the success side of the chain-lag guard trusts the fetch.
            let src = SubgraphTrustedSigners::new(
                client,
                Duration::from_secs(60),
                Duration::from_secs(1800),
            );
            src.refresh().await.unwrap();
            assert!(src.verify_trusted(HOLDER).await.is_ok());
        }

        #[tokio::test]
        async fn unknown_signers_never_query_the_subgraph() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(holders_body(&[HOLDER], now_secs())),
                )
                .mount(&server)
                .await;
            let client = leak_client(&server).await;
            let src =
                SubgraphTrustedSigners::new(client, Duration::from_secs(3600), Duration::ZERO);
            src.refresh().await.unwrap();
            tokio::time::pause();

            // Distinct unknown signers spread over minutes, and a repeat of 1 of them, are
            // all refused from the fetched list.
            for b in [0xa0u8, 0xa1, 0xa2, 0xa0] {
                tokio::time::advance(Duration::from_secs(60)).await;
                assert!(matches!(
                    src.verify_trusted(Address::repeat_byte(b)).await,
                    Err(DipsError::SenderNotTrusted { .. })
                ));
            }

            assert_eq!(
                server.received_requests().await.unwrap().len(),
                1,
                "only the explicit refresh may query the subgraph"
            );
        }

        #[tokio::test]
        async fn failed_first_fetch_is_retried_without_waiting_for_the_interval() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(holders_body(&[HOLDER], now_secs())),
                )
                .mount(&server)
                .await;
            let client = leak_client(&server).await;
            // 1 hour between scheduled refreshes, so only a prompt retry can pass in time.
            let src = SubgraphTrustedSigners::spawn(
                client,
                Duration::from_secs(3600),
                Duration::from_secs(60),
                Duration::ZERO,
            )
            .await;
            assert!(matches!(
                src.verify_trusted(HOLDER).await,
                Err(DipsError::TrustVerificationUnavailable(_))
            ));

            let deadline = Instant::now() + Duration::from_secs(5);
            while src.verify_trusted(HOLDER).await.is_err() {
                assert!(
                    Instant::now() < deadline,
                    "the failed first fetch was not retried"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        #[tokio::test]
        async fn refresh_keeps_retrying_while_no_set_is_usable() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .up_to_n_times(6)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(holders_body(&[HOLDER], now_secs())),
                )
                .mount(&server)
                .await;
            let client = leak_client(&server).await;
            let mut src =
                SubgraphTrustedSigners::new(client, Duration::from_secs(60), Duration::ZERO);
            const FAST: [Duration; 4] = [Duration::from_millis(10); 4];
            Arc::get_mut(&mut src).unwrap().backoffs = &FAST;

            // Past the 4 backoffs, with nothing usable cached, it must not give up.
            src.refresh_with_retry(Duration::from_secs(30)).await;

            assert!(src.verify_trusted(HOLDER).await.is_ok());
            assert_eq!(server.received_requests().await.unwrap().len(), 7);
        }

        #[tokio::test]
        async fn refresh_keeps_retrying_while_the_set_would_lapse_before_the_next_one() {
            let server = MockServer::start().await;
            let ok =
                || ResponseTemplate::new(200).set_body_json(holders_body(&[HOLDER], now_secs()));
            Mock::given(method("POST"))
                .respond_with(ok())
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .up_to_n_times(6)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(ok())
                .mount(&server)
                .await;
            let client = leak_client(&server).await;
            let mut src =
                SubgraphTrustedSigners::new(client, Duration::from_secs(60), Duration::ZERO);
            const FAST: [Duration; 4] = [Duration::from_millis(10); 4];
            Arc::get_mut(&mut src).unwrap().backoffs = &FAST;
            src.refresh().await.unwrap();

            // Usable now, but the next scheduled refresh is after the 60s window closes.
            src.refresh_with_retry(Duration::from_secs(120)).await;

            assert_eq!(server.received_requests().await.unwrap().len(), 8);
        }

        #[tokio::test]
        async fn granted_signer_is_trusted_from_the_next_refresh() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(holders_body(&[HOLDER], now_secs())),
                )
                .up_to_n_times(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(holders_body(&[HOLDER, STRANGER], now_secs())),
                )
                .mount(&server)
                .await;
            let client = leak_client(&server).await;
            let src = SubgraphTrustedSigners::new(client, Duration::from_secs(60), Duration::ZERO);
            src.refresh().await.unwrap();
            assert!(matches!(
                src.verify_trusted(STRANGER).await,
                Err(DipsError::SenderNotTrusted { .. })
            ));

            src.refresh().await.unwrap();

            assert!(src.verify_trusted(STRANGER).await.is_ok());
        }
    }
}
