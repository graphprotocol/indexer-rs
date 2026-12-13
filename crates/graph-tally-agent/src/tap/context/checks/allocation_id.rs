// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use anyhow::{anyhow, Context};
use graph_tally_core::receipt::checks::{Check, CheckError, CheckResult};
use indexer_monitor::SubgraphClient;
use indexer_query::payments_escrow_transactions_redeem;
use indexer_watcher::{new_watcher, new_watcher_with_initial_retry_until};
use thegraph_core::{
    alloy::{hex::ToHexExt, primitives::Address},
    CollectionId,
};
use tokio::{sync::watch::Receiver, time::Instant};

use crate::tap::{CheckingReceipt, TapReceipt};

/// AllocationId check
///
/// Verifies if the allocation is already redeemed.
pub struct AllocationId {
    tap_allocation_redeemed: Receiver<bool>,
    allocation_id: Address,
    collection_id: CollectionId,
}

impl AllocationId {
    /// Creates a new allocation id check
    ///
    /// With a `startup_deadline`, a failed first network subgraph lookup is retried until then.
    pub async fn new(
        indexer_address: Address,
        escrow_polling_interval: Duration,
        sender_id: Address,
        allocation_id: Address,
        collection_id: CollectionId,
        network_subgraph: &'static SubgraphClient,
        startup_deadline: Option<Instant>,
    ) -> anyhow::Result<Self> {
        let tap_allocation_redeemed = tap_allocation_redeemed_watcher(
            collection_id,
            sender_id,
            indexer_address,
            network_subgraph,
            escrow_polling_interval,
            startup_deadline,
        )
        .await
        .context("Failed to initialize tap_allocation_redeemed_watcher")?;

        Ok(Self {
            tap_allocation_redeemed,
            allocation_id,
            collection_id,
        })
    }
}

#[async_trait::async_trait]
impl Check<TapReceipt> for AllocationId {
    async fn check(
        &self,
        _: &graph_tally_core::receipt::Context,
        receipt: &CheckingReceipt,
    ) -> CheckResult {
        let collection_id = receipt.signed_receipt().collection_id();
        if self.collection_id != collection_id {
            return Err(CheckError::Failed(anyhow!(
                "Receipt collection_id different from expected: collection_id: {:?}, expected_collection_id: {}",
                collection_id,
                self.collection_id
            )));
        }
        let allocation_id = self.collection_id.as_address();

        tracing::debug!(
            allocation_id = %allocation_id,
            expected_allocation_id = %self.allocation_id,
            "Checking allocation_id",
        );
        if allocation_id != self.allocation_id {
            return Err(CheckError::Failed(anyhow!("Receipt allocation_id different from expected: allocation_id: {:?}, expected_allocation_id: {}", allocation_id, self.allocation_id)));
        };

        // Check that the allocation ID is not redeemed yet for this consumer
        match *self.tap_allocation_redeemed.borrow() {
            false => Ok(()),
            true => Err(CheckError::Failed(anyhow!(
                "Allocation {:?} already redeemed",
                self.collection_id.encode_hex()
            ))),
        }
    }
}

async fn tap_allocation_redeemed_watcher(
    collection_id: CollectionId,
    sender_address: Address,
    indexer_address: Address,
    network_subgraph: &'static SubgraphClient,
    escrow_polling_interval: Duration,
    startup_deadline: Option<Instant>,
) -> anyhow::Result<Receiver<bool>> {
    let fetch = move || async move {
        query_network_redeem_transactions(
            collection_id,
            sender_address,
            indexer_address,
            network_subgraph,
        )
        .await
    };
    match startup_deadline {
        Some(deadline) => {
            new_watcher_with_initial_retry_until(escrow_polling_interval, deadline, fetch).await
        }
        None => new_watcher(escrow_polling_interval, fetch).await,
    }
}

async fn query_network_redeem_transactions(
    collection_id: CollectionId,
    sender_address: Address,
    indexer_address: Address,
    network_subgraph: &'static SubgraphClient,
) -> anyhow::Result<bool> {
    // Horizon network subgraph stores allocationId as the 20-byte address derived
    // from the 32-byte collection_id (rightmost 20 bytes).
    let allocation_ids = vec![collection_id.as_address().encode_hex()];
    let data = network_subgraph
        .query::<payments_escrow_transactions_redeem::PaymentsEscrowTransactionsRedeemQuery, _>(
            payments_escrow_transactions_redeem::Variables {
                payer: sender_address.encode_hex(),
                receiver: indexer_address.encode_hex(),
                allocation_ids: Some(allocation_ids),
            },
        )
        .await?;

    Ok(!data.payments_escrow_transactions.is_empty())
}

#[cfg(test)]
mod tests {
    use indexer_monitor::{DeploymentDetails, SubgraphClient};
    use serde_json::json;
    use thegraph_core::{alloy::hex::ToHexExt, CollectionId};
    use wiremock::{matchers::body_string_contains, Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn test_network_redeem_transactions_true_when_present() {
        let mock_server: MockServer = MockServer::start().await;
        let sender_address = "0x21fed3c4340f67dbf2b78c670ebd1940668ca03e";
        let indexer_address = "0x54d7db28ce0d0e2e87764cd09298f9e4e913e567";
        let collection_id = CollectionId::from(
            sender_address
                .parse::<thegraph_core::alloy::primitives::Address>()
                .unwrap(),
        );

        mock_server
            .register(
                Mock::given(body_string_contains("paymentsEscrowTransactions"))
                    .and(body_string_contains(collection_id.as_address().encode_hex()))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                        "data": {
                            "paymentsEscrowTransactions": [
                                { "id": "0x01", "allocationId": collection_id.as_address().encode_hex(), "timestamp": "1" }
                            ]
                        }
                    }))),
            )
            .await;

        let network_subgraph = Box::leak(Box::new(
            SubgraphClient::new(
                reqwest::Client::new(),
                None,
                DeploymentDetails::for_query_url(&mock_server.uri()).unwrap(),
            )
            .await,
        ));

        let result = super::query_network_redeem_transactions(
            collection_id,
            sender_address.parse().unwrap(),
            indexer_address.parse().unwrap(),
            network_subgraph,
        )
        .await
        .unwrap();

        assert!(result);
    }

    #[tokio::test]
    async fn test_network_redeem_transactions_false_when_empty() {
        let mock_server: MockServer = MockServer::start().await;
        let sender_address = "0x21fed3c4340f67dbf2b78c670ebd1940668ca03e";
        let indexer_address = "0x54d7db28ce0d0e2e87764cd09298f9e4e913e567";
        let collection_id = CollectionId::from(
            sender_address
                .parse::<thegraph_core::alloy::primitives::Address>()
                .unwrap(),
        );

        mock_server
            .register(
                Mock::given(body_string_contains("paymentsEscrowTransactions")).respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({ "data": { "paymentsEscrowTransactions": [] } })),
                ),
            )
            .await;

        let network_subgraph = Box::leak(Box::new(
            SubgraphClient::new(
                reqwest::Client::new(),
                None,
                DeploymentDetails::for_query_url(&mock_server.uri()).unwrap(),
            )
            .await,
        ));

        let result = super::query_network_redeem_transactions(
            collection_id,
            sender_address.parse().unwrap(),
            indexer_address.parse().unwrap(),
            network_subgraph,
        )
        .await
        .unwrap();

        assert!(!result);
    }

    /// A network subgraph whose first answer to the redeem lookup is a gateway timeout page.
    async fn subgraph_failing_first_lookup() -> (MockServer, &'static SubgraphClient) {
        let mock_server = MockServer::start().await;
        mock_server
            .register(
                Mock::given(body_string_contains("paymentsEscrowTransactions"))
                    .respond_with(
                        ResponseTemplate::new(504)
                            .set_body_string("<html>504 Gateway Time-out</html>"),
                    )
                    .up_to_n_times(1)
                    .with_priority(1),
            )
            .await;
        mock_server
            .register(
                Mock::given(body_string_contains("paymentsEscrowTransactions")).respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({ "data": { "paymentsEscrowTransactions": [] } })),
                ),
            )
            .await;
        let network_subgraph = Box::leak(Box::new(
            SubgraphClient::new(
                reqwest::Client::new(),
                None,
                DeploymentDetails::for_query_url(&mock_server.uri()).unwrap(),
            )
            .await,
        ));
        (mock_server, network_subgraph)
    }

    #[tokio::test]
    async fn test_redeemed_watcher_retries_a_failed_first_lookup_while_starting() {
        // A sender's account starts only if every allocation's watcher starts, so without the
        // retry 1 failed lookup, such as a timeout while the subgraph restarts, denied the sender.
        let (mock_server, network_subgraph) = subgraph_failing_first_lookup().await;
        let sender_address = "0x21fed3c4340f67dbf2b78c670ebd1940668ca03e";
        let indexer_address = "0x54d7db28ce0d0e2e87764cd09298f9e4e913e567";
        let collection_id = CollectionId::from(
            sender_address
                .parse::<thegraph_core::alloy::primitives::Address>()
                .unwrap(),
        );

        let redeemed = super::tap_allocation_redeemed_watcher(
            collection_id,
            sender_address.parse().unwrap(),
            indexer_address.parse().unwrap(),
            network_subgraph,
            std::time::Duration::from_secs(60),
            Some(tokio::time::Instant::now() + std::time::Duration::from_secs(30)),
        )
        .await
        .expect("the watcher should retry the failed first lookup");

        assert!(!*redeemed.borrow());
        assert_eq!(mock_server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn test_redeemed_watcher_fails_fast_for_an_allocation_added_later() {
        // Allocations added while the agent runs are created inside the sender account's
        // message handler, which must not wait out a retry.
        let (mock_server, network_subgraph) = subgraph_failing_first_lookup().await;
        let sender_address = "0x21fed3c4340f67dbf2b78c670ebd1940668ca03e";
        let indexer_address = "0x54d7db28ce0d0e2e87764cd09298f9e4e913e567";
        let collection_id = CollectionId::from(
            sender_address
                .parse::<thegraph_core::alloy::primitives::Address>()
                .unwrap(),
        );

        let result = super::tap_allocation_redeemed_watcher(
            collection_id,
            sender_address.parse().unwrap(),
            indexer_address.parse().unwrap(),
            network_subgraph,
            std::time::Duration::from_secs(60),
            None,
        )
        .await;

        assert!(result.is_err());
        assert_eq!(mock_server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_network_redeem_transactions_error_when_subgraph_fails() {
        let mock_server: MockServer = MockServer::start().await;
        let sender_address = "0x21fed3c4340f67dbf2b78c670ebd1940668ca03e";
        let indexer_address = "0x54d7db28ce0d0e2e87764cd09298f9e4e913e567";
        let collection_id = CollectionId::from(
            sender_address
                .parse::<thegraph_core::alloy::primitives::Address>()
                .unwrap(),
        );

        mock_server
            .register(
                Mock::given(body_string_contains("paymentsEscrowTransactions")).respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({ "errors": [{ "message": "boom" }] })),
                ),
            )
            .await;

        let network_subgraph = Box::leak(Box::new(
            SubgraphClient::new(
                reqwest::Client::new(),
                None,
                DeploymentDetails::for_query_url(&mock_server.uri()).unwrap(),
            )
            .await,
        ));

        let result = super::query_network_redeem_transactions(
            collection_id,
            sender_address.parse().unwrap(),
            indexer_address.parse().unwrap(),
            network_subgraph,
        )
        .await;

        assert!(result.is_err());
    }
}
