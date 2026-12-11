// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use anyhow::anyhow;
use graph_tally_core::receipt::checks::{Check, CheckError, CheckResult};
use indexer_allocation::Allocation;
use thegraph_core::{alloy::primitives::Address, AllocationId, CollectionId};
use tokio::sync::watch::Receiver;

use crate::tap::{AgoraQuery, CheckingReceipt, TapReceipt};

pub struct AllocationEligible {
    indexer_allocations: Receiver<HashMap<Address, Allocation>>,
}

impl AllocationEligible {
    pub fn new(indexer_allocations: Receiver<HashMap<Address, Allocation>>) -> Self {
        Self {
            indexer_allocations,
        }
    }
}
#[async_trait::async_trait]
impl Check<TapReceipt> for AllocationEligible {
    async fn check(
        &self,
        ctx: &graph_tally_core::receipt::Context,
        receipt: &CheckingReceipt,
    ) -> CheckResult {
        // This is the sole enforcement point for canonical collection_id encoding.
        // Downstream conversions (AllocationId::from, CollectionId::as_address) silently
        // discard the first 12 bytes, so without this check a non-zero prefix would pass
        // validation but produce a storage/aggregation mismatch (TRST-H-2).
        let collection_id_bytes = receipt.signed_receipt().as_ref().message.collection_id;
        if collection_id_bytes[..12] != [0u8; 12] {
            return Err(CheckError::Failed(anyhow!(
                "Invalid collection_id: first 12 bytes must be zero, got non-zero prefix"
            )));
        }

        let allocation_id = AllocationId::from(CollectionId::from(collection_id_bytes));
        let allocation_address = allocation_id.into_inner();
        let Some(allocation_deployment) = self
            .indexer_allocations
            .borrow()
            .get(&allocation_address)
            .map(|allocation| allocation.subgraph_deployment.id)
        else {
            return Err(CheckError::Failed(anyhow!(
                "Receipt allocation ID `{}` is not eligible for this indexer",
                allocation_id
            )));
        };

        // The attestation names the allocation's deployment, so a receipt for an allocation on
        // another deployment would get this response signed as that deployment's.
        let queried_deployment = ctx
            .get::<AgoraQuery>()
            .ok_or_else(|| CheckError::Failed(anyhow!("Could not find the queried deployment")))?
            .deployment_id;
        if allocation_deployment != queried_deployment {
            return Err(CheckError::Failed(anyhow!(
                "Receipt allocation ID `{allocation_id}` is on deployment \
                `{allocation_deployment}`, not the queried deployment `{queried_deployment}`"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use graph_tally_core::receipt::{checks::Check, state::Checking, Context, ReceiptWithState};
    use test_assets::{
        create_signed_receipt_v2, COLLECTION_ID_0, INDEXER_ALLOCATIONS, NETWORK_SUBGRAPH_DEPLOYMENT,
    };
    use thegraph_core::{collection_id, DeploymentId};
    use tokio::sync::watch;

    use super::*;
    use crate::tap::AgoraQuery;

    fn make_check() -> AllocationEligible {
        let allocations = watch::channel(INDEXER_ALLOCATIONS.clone()).1;
        AllocationEligible::new(allocations)
    }

    fn to_checking(receipt: TapReceipt) -> CheckingReceipt {
        ReceiptWithState::<Checking, _>::new(receipt)
    }

    fn context_for(deployment_id: DeploymentId) -> Context {
        let mut ctx = Context::new();
        ctx.insert(AgoraQuery {
            deployment_id,
            query: "{ __typename }".to_string(),
            variables: String::new(),
        });
        ctx
    }

    fn allocation_0_deployment() -> DeploymentId {
        let allocation_address = AllocationId::from(COLLECTION_ID_0).into_inner();
        INDEXER_ALLOCATIONS[&allocation_address]
            .subgraph_deployment
            .id
    }

    #[tokio::test]
    async fn test_valid_zero_padded_collection_id_passes() {
        let check = make_check();
        let receipt = create_signed_receipt_v2()
            .collection_id(COLLECTION_ID_0)
            .call()
            .await;
        let receipt = to_checking(TapReceipt(receipt));
        let result = check
            .check(&context_for(allocation_0_deployment()), &receipt)
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_allocation_on_another_deployment_rejected() {
        let check = make_check();
        let receipt = create_signed_receipt_v2()
            .collection_id(COLLECTION_ID_0)
            .call()
            .await;
        let receipt = to_checking(TapReceipt(receipt));
        assert_ne!(NETWORK_SUBGRAPH_DEPLOYMENT, allocation_0_deployment());

        let result = check
            .check(&context_for(NETWORK_SUBGRAPH_DEPLOYMENT), &receipt)
            .await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("not the queried deployment"));
    }

    #[tokio::test]
    async fn test_receipt_without_a_queried_deployment_rejected() {
        let check = make_check();
        let receipt = create_signed_receipt_v2()
            .collection_id(COLLECTION_ID_0)
            .call()
            .await;
        let receipt = to_checking(TapReceipt(receipt));
        let result = check.check(&Context::new(), &receipt).await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Could not find the queried deployment"));
    }

    #[tokio::test]
    async fn test_non_zero_prefix_collection_id_rejected() {
        let check = make_check();
        // Same trailing 20 bytes as ALLOCATION_ID_0 but with non-zero prefix
        let bad_collection_id =
            collection_id!("deadbeef0000000000000000fa44c72b753a66591f241c7dc04e8178c30e13af");
        let receipt = create_signed_receipt_v2()
            .collection_id(bad_collection_id)
            .call()
            .await;
        let receipt = to_checking(TapReceipt(receipt));
        let result = check.check(&Context::new(), &receipt).await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("first 12 bytes must be zero"));
    }

    #[tokio::test]
    async fn test_unknown_allocation_rejected() {
        let check = make_check();
        let unknown =
            collection_id!("000000000000000000000000aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let receipt = create_signed_receipt_v2()
            .collection_id(unknown)
            .call()
            .await;
        let receipt = to_checking(TapReceipt(receipt));
        let result = check.check(&Context::new(), &receipt).await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("not eligible for this indexer"));
    }
}
