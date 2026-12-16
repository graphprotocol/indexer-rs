// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use anyhow::anyhow;
use graph_tally_core::receipt::checks::{Check, CheckError, CheckResult};
use thegraph_core::{alloy::primitives::Address, CollectionId};

use crate::tap::{CheckingReceipt, TapReceipt};

/// Verifies that a receipt is addressed to this allocation, and rejects every receipt once
/// indexer-agent has settled the allocation's final RAV. Replay protection is left to
/// `graph_tally_core`, the sender's aggregator and `GraphTallyCollector`, which pays only the rest.
pub struct AllocationId {
    allocation_id: Address,
    collection_id: CollectionId,
    /// Set by [crate::agent::sender_allocation::SenderAllocation] when it finds the final RAV
    /// settled by indexer-agent, either as it closes the allocation or when storing a RAV fails.
    final_rav_settled: Arc<AtomicBool>,
}

impl AllocationId {
    /// Creates a new allocation id check
    pub fn new(
        allocation_id: Address,
        collection_id: CollectionId,
        final_rav_settled: Arc<AtomicBool>,
    ) -> Self {
        Self {
            allocation_id,
            collection_id,
            final_rav_settled,
        }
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

        if self.final_rav_settled.load(Ordering::Acquire) {
            return Err(CheckError::Failed(anyhow!(
                "Allocation {} already redeemed: indexer-agent has settled its final RAV",
                self.collection_id
            )));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{atomic::AtomicBool, Arc};

    use graph_tally_core::receipt::{checks::Check, Context};
    use test_assets::{ALLOCATION_ID_0, ALLOCATION_ID_1, COLLECTION_ID_0, TAP_SIGNER as SIGNER};
    use thegraph_core::CollectionId;

    use crate::test::create_received_receipt_v2;

    fn allocation_id_check(final_rav_settled: bool) -> super::AllocationId {
        super::AllocationId::new(
            ALLOCATION_ID_0,
            COLLECTION_ID_0,
            Arc::new(AtomicBool::new(final_rav_settled)),
        )
    }

    #[tokio::test]
    async fn test_receipt_for_this_allocation_is_accepted() {
        let check = allocation_id_check(false);
        let receipt = create_received_receipt_v2(&ALLOCATION_ID_0, &SIGNER.0, 1, 1, 1);

        let result = check.check(&Context::new(), &receipt).await;

        assert!(
            result.is_ok(),
            "expected a receipt for this allocation to be accepted, got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_receipt_for_another_allocation_is_rejected() {
        let check = allocation_id_check(false);
        let receipt = create_received_receipt_v2(&ALLOCATION_ID_1, &SIGNER.0, 1, 1, 1);

        let result = check.check(&Context::new(), &receipt).await;

        assert!(
            result.is_err(),
            "expected a receipt carrying another allocation's collection_id to be rejected"
        );
    }

    #[tokio::test]
    async fn test_receipt_is_accepted_regardless_of_timestamp() {
        // Anti-replay is enforced by graph_tally_core's min_timestamp, the sender's aggregator and the
        // collector contract -- never by this check. An old receipt is not this check's problem.
        let check = allocation_id_check(false);
        let receipt = create_received_receipt_v2(&ALLOCATION_ID_0, &SIGNER.0, 1, 0, 1);

        let result = check.check(&Context::new(), &receipt).await;

        assert!(
            result.is_ok(),
            "expected timestamp to be irrelevant to the allocation id check, got {result:?}"
        );
    }

    #[tokio::test]
    async fn test_receipt_is_rejected_once_final_rav_is_settled() {
        let check = allocation_id_check(true);
        let receipt = create_received_receipt_v2(&ALLOCATION_ID_0, &SIGNER.0, 1, 1, 1);

        let result = check.check(&Context::new(), &receipt).await;

        let error = result.expect_err("a receipt after the final RAV was settled must fail");
        assert!(
            error.to_string().contains("already redeemed"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_collection_id_0_matches_allocation_id_0() {
        // The two tests above only mean anything if these agree.
        assert_eq!(COLLECTION_ID_0, CollectionId::from(ALLOCATION_ID_0));
    }
}
