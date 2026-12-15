// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::str::FromStr;

use bigdecimal::{
    num_bigint::{BigInt, ToBigInt},
    ToPrimitive,
};
use graph_tally_core::manager::adapters::{RavRead, RavStore};
use sqlx::{
    types::{chrono, BigDecimal},
    Row,
};
#[allow(deprecated)]
use thegraph_core::alloy::signers::Signature;
use thegraph_core::{
    alloy::{
        hex::ToHexExt,
        primitives::{Address, Bytes, FixedBytes},
    },
    CollectionId,
};

use super::{error::AdapterError, Horizon, TapAgentContext};

/// Implements a [RavRead] for [graph_tally_graph::ReceiptAggregateVoucher] in case
/// [super::NetworkVersion] is [Horizon], since RAVs for each network version are stored in a
/// different database table
#[async_trait::async_trait]
impl RavRead<graph_tally_graph::ReceiptAggregateVoucher> for TapAgentContext<Horizon> {
    type AdapterError = AdapterError;

    async fn last_rav(&self) -> Result<Option<graph_tally_graph::SignedRav>, Self::AdapterError> {
        let row = sqlx::query(
            r#"
                SELECT
                    signature,
                    collection_id,
                    payer,
                    data_service,
                    service_provider,
                    timestamp_ns,
                    value_aggregate,
                    metadata
                FROM tap_horizon_ravs
                WHERE
                    collection_id = $1::char(64)
                    AND payer = $2::char(40)
                    AND data_service = $3::char(40)
                    AND service_provider = $4::char(40)
            "#,
        )
        .bind(CollectionId::from(self.allocation_id).encode_hex())
        .bind(self.sender.encode_hex())
        .bind(self.subgraph_service_address.encode_hex())
        .bind(self.indexer_address.encode_hex())
        .fetch_optional(&self.pgpool)
        .await
        .map_err(|e| AdapterError::RavRead {
            error: e.to_string(),
        })?;

        match row {
            Some(row) => {
                #[allow(deprecated)]
                let signature_bytes: Vec<u8> =
                    row.try_get("signature")
                        .map_err(|e| AdapterError::RavRead {
                            error: format!(
                                "Error decoding signature while retrieving RAV from database: {e}"
                            ),
                        })?;
                #[allow(deprecated)]
                let signature: Signature =
                    signature_bytes
                        .as_slice()
                        .try_into()
                        .map_err(|e| AdapterError::RavRead {
                            error: format!(
                                "Error decoding signature while retrieving RAV from database: {e}"
                            ),
                        })?;
                let collection_id: String =
                    row.try_get("collection_id")
                        .map_err(|e| AdapterError::RavRead {
                            error: format!(
                            "Error decoding collection_id while retrieving RAV from database: {e}"
                        ),
                        })?;
                let collection_id = FixedBytes::<32>::from_str(&collection_id).map_err(|e| {
                    AdapterError::RavRead {
                        error: format!(
                            "Error decoding collection_id while retrieving RAV from database: {e}"
                        ),
                    }
                })?;

                let payer: String = row.try_get("payer").map_err(|e| AdapterError::RavRead {
                    error: format!(
                        "Error decoding payer while retrieving receipt from database: {e}"
                    ),
                })?;
                let payer = Address::from_str(&payer).map_err(|e| AdapterError::RavRead {
                    error: format!(
                        "Error decoding payer while retrieving receipt from database: {e}"
                    ),
                })?;

                let data_service: String =
                    row.try_get("data_service").map_err(|e| AdapterError::RavRead {
                        error: format!(
                            "Error decoding data_service while retrieving receipt from database: {e}"
                        ),
                    })?;
                let data_service = Address::from_str(&data_service).map_err(|e| {
                    AdapterError::RavRead {
                        error: format!(
                            "Error decoding data_service while retrieving receipt from database: {e}"
                        ),
                    }
                })?;

                let service_provider: String =
                    row.try_get("service_provider").map_err(|e| AdapterError::RavRead {
                        error: format!(
                            "Error decoding service_provider while retrieving receipt from database: {e}"
                        ),
                    })?;
                let service_provider = Address::from_str(&service_provider).map_err(|e| {
                    AdapterError::RavRead {
                        error: format!(
                            "Error decoding service_provider while retrieving receipt from database: {e}"
                        ),
                    }
                })?;

                let metadata: Vec<u8> =
                    row.try_get("metadata").map_err(|e| AdapterError::RavRead {
                        error: format!(
                            "Error decoding metadata while retrieving RAV from database: {e}"
                        ),
                    })?;
                let metadata = Bytes::from(metadata);

                let timestamp_ns: BigDecimal =
                    row.try_get("timestamp_ns")
                        .map_err(|e| AdapterError::RavRead {
                            error: format!(
                            "Error decoding timestamp_ns while retrieving RAV from database: {e}"
                        ),
                        })?;
                let timestamp_ns = timestamp_ns.to_u64().ok_or(AdapterError::RavRead {
                    error: "Error decoding timestamp_ns while retrieving RAV from database"
                        .to_string(),
                })?;
                let value_aggregate: BigDecimal =
                    row.try_get("value_aggregate")
                        .map_err(|e| AdapterError::RavRead {
                            error: format!(
                            "Error decoding value_aggregate while retrieving RAV from database: {e}"
                        ),
                        })?;
                let value_aggregate = value_aggregate
                    // Beware, BigDecimal::to_u128() actually uses to_u64() under the hood.
                    // So we're converting to BigInt to get a proper implementation of to_u128().
                    .to_bigint()
                    .and_then(|v| v.to_u128())
                    .ok_or(AdapterError::RavRead {
                        error: "Error decoding value_aggregate while retrieving RAV from database"
                            .to_string(),
                    })?;

                let rav = graph_tally_graph::ReceiptAggregateVoucher {
                    collectionId: collection_id,
                    timestampNs: timestamp_ns,
                    valueAggregate: value_aggregate,
                    dataService: data_service,
                    serviceProvider: service_provider,
                    payer,
                    metadata,
                };
                Ok(Some(graph_tally_graph::SignedRav {
                    message: rav,
                    signature,
                }))
            }
            None => Ok(None),
        }
    }
}

/// Implements a [RavStore] for [graph_tally_graph::ReceiptAggregateVoucher] in case
/// [super::NetworkVersion] is [Horizon], since RAVs for each network version are stored in a
/// different database table
#[async_trait::async_trait]
impl RavStore<graph_tally_graph::ReceiptAggregateVoucher> for TapAgentContext<Horizon> {
    type AdapterError = AdapterError;

    async fn update_last_rav(
        &self,
        rav: graph_tally_graph::SignedRav,
    ) -> Result<(), Self::AdapterError> {
        let signature_bytes: Vec<u8> = rav.signature.as_bytes().to_vec();

        let payer = rav.message.payer.encode_hex();
        let data_service = rav.message.dataService.encode_hex();
        let service_provider = rav.message.serviceProvider.encode_hex();
        let collection_id = rav.message.collectionId.encode_hex();
        let store_error = |e: sqlx::Error| AdapterError::RavStore {
            error: e.to_string(),
        };
        let mut transaction = self.pgpool.begin().await.map_err(store_error)?;

        // A RAV that indexer-agent has marked final is never replaced, since it would not collect
        // the rest.
        let result = sqlx::query(
            r#"
                INSERT INTO tap_horizon_ravs (
                    payer,
                    data_service,
                    service_provider,
                    metadata,
                    signature,
                    collection_id,
                    timestamp_ns,
                    value_aggregate,
                    created_at,
                    updated_at
                )
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9)
                ON CONFLICT (payer, data_service, service_provider, collection_id)
                DO UPDATE SET
                    signature = $5,
                    timestamp_ns = $7,
                    value_aggregate = $8,
                    updated_at = $9,
                    metadata = $4
                WHERE NOT tap_horizon_ravs.final
            "#,
        )
        .bind(&payer)
        .bind(&data_service)
        .bind(&service_provider)
        .bind(rav.message.metadata.as_ref())
        .bind(signature_bytes)
        .bind(&collection_id)
        .bind(BigDecimal::from(rav.message.timestampNs))
        .bind(BigDecimal::from(BigInt::from(rav.message.valueAggregate)))
        .bind(chrono::Utc::now())
        .execute(&mut *transaction)
        .await
        .map_err(store_error)?;
        if result.rows_affected() == 0 {
            return Err(AdapterError::FinalRavSettled);
        }

        // A RAV that grows is no longer fully collected, so its collection stamp goes. Only a RAV
        // with a stamp is touched, since clearing one notifies indexer-service.
        sqlx::query(
            r#"
                UPDATE tap_horizon_ravs
                SET redeemed_at = NULL
                WHERE payer = $1
                    AND data_service = $2
                    AND service_provider = $3
                    AND collection_id = $4
                    AND redeemed_at IS NOT NULL
            "#,
        )
        .bind(&payer)
        .bind(&data_service)
        .bind(&service_provider)
        .bind(&collection_id)
        .execute(&mut *transaction)
        .await
        .map_err(store_error)?;
        transaction.commit().await.map_err(store_error)?;
        Ok(())
    }
}

#[cfg(test)]
mod test {

    use graph_tally_core::signed_message::Eip712SignedMessage;
    use indexer_monitor::EscrowAccounts;
    use rstest::rstest;
    use test_assets::TAP_SIGNER as SIGNER;
    use tokio::sync::watch;

    use super::*;
    use crate::{
        tap::context::NetworkVersion,
        test::{CreateRav, ALLOCATION_ID_0, SUBGRAPH_SERVICE_ADDRESS},
    };

    #[derive(Debug)]
    struct TestableRav<T: NetworkVersion>(Eip712SignedMessage<T::Rav>);

    impl<T: NetworkVersion> Eq for TestableRav<T> {}

    impl<T: NetworkVersion> PartialEq for TestableRav<T> {
        fn eq(&self, other: &Self) -> bool {
            self.0.message == other.0.message
                && self.0.signature.as_bytes() == other.0.signature.as_bytes()
        }
    }

    const TIMESTAMP_NS: u64 = u64::MAX - 10;
    const VALUE_AGGREGATE: u128 = u128::MAX;

    struct TestContextWithContainer<T> {
        context: TapAgentContext<T>,
        _test_db: test_assets::TestDatabase,
    }

    impl<T> std::ops::Deref for TestContextWithContainer<T> {
        type Target = TapAgentContext<T>;
        fn deref(&self) -> &Self::Target {
            &self.context
        }
    }

    async fn horizon_adapter_with_testcontainers() -> TestContextWithContainer<Horizon> {
        let test_db = test_assets::setup_shared_test_db().await;
        let escrow_accounts = watch::channel(EscrowAccounts::default()).1;
        let context = TapAgentContext::builder()
            .pgpool(test_db.pool.clone())
            .escrow_accounts(escrow_accounts.clone())
            .escrow_accounts_strict(escrow_accounts)
            .subgraph_service_address(SUBGRAPH_SERVICE_ADDRESS)
            .build();
        TestContextWithContainer {
            context,
            _test_db: test_db,
        }
    }

    /// Insert a single receipt and retrieve it from the database using the adapter.
    /// The point here it to test the deserialization of large numbers.
    #[rstest]
    #[case(horizon_adapter_with_testcontainers())]
    #[tokio::test]
    async fn update_and_retrieve_rav<T>(
        #[case]
        #[future(awt)]
        context: TestContextWithContainer<T>,
    ) where
        T: CreateRav + std::fmt::Debug,
        TapAgentContext<T>: RavRead<T::Rav> + RavStore<T::Rav>,
    {
        // Insert a rav
        let mut new_rav = T::create_rav(
            ALLOCATION_ID_0,
            SIGNER.0.clone(),
            TIMESTAMP_NS,
            VALUE_AGGREGATE,
        );
        context.update_last_rav(new_rav.clone()).await.unwrap();

        // Should trigger a retrieve_last_rav So eventually the last rav should be the one
        // we inserted
        let last_rav = context.last_rav().await.unwrap().unwrap();

        assert_eq!(TestableRav::<T>(new_rav.clone()), TestableRav(last_rav));

        // Update the RAV 3 times in quick succession
        for i in 0..3 {
            new_rav = T::create_rav(
                ALLOCATION_ID_0,
                SIGNER.0.clone(),
                TIMESTAMP_NS + i,
                VALUE_AGGREGATE - (i as u128),
            );
            context.update_last_rav(new_rav.clone()).await.unwrap();
        }

        // Check that the last rav is the last one we inserted
        let last_rav = context.last_rav().await.unwrap();
        assert_eq!(TestableRav::<T>(new_rav), TestableRav(last_rav.unwrap()));
    }

    #[tokio::test]
    async fn update_refuses_to_replace_a_final_rav() {
        let context = horizon_adapter_with_testcontainers().await;
        let settled = Horizon::create_rav(ALLOCATION_ID_0, SIGNER.0.clone(), 1, 10);
        context.update_last_rav(settled).await.unwrap();
        sqlx::query("UPDATE tap_horizon_ravs SET last = true, final = true, redeemed_at = NOW()")
            .execute(&context.pgpool)
            .await
            .unwrap();

        let bigger = Horizon::create_rav(ALLOCATION_ID_0, SIGNER.0.clone(), 2, 15);
        let result = context.update_last_rav(bigger).await;

        assert!(result.is_err(), "a final RAV must not be replaced");
        let last_rav = context.last_rav().await.unwrap().unwrap();
        assert_eq!(last_rav.message.valueAggregate, 10);
    }

    #[tokio::test]
    async fn update_clears_redeemed_at_when_a_collected_rav_grows() {
        let context = horizon_adapter_with_testcontainers().await;
        let collected = Horizon::create_rav(ALLOCATION_ID_0, SIGNER.0.clone(), 1, 10);
        context.update_last_rav(collected).await.unwrap();
        sqlx::query("UPDATE tap_horizon_ravs SET last = true, redeemed_at = NOW()")
            .execute(&context.pgpool)
            .await
            .unwrap();

        let bigger = Horizon::create_rav(ALLOCATION_ID_0, SIGNER.0.clone(), 2, 15);
        context.update_last_rav(bigger).await.unwrap();

        let redeemed: bool =
            sqlx::query_scalar("SELECT redeemed_at IS NOT NULL FROM tap_horizon_ravs")
                .fetch_one(&context.pgpool)
                .await
                .unwrap();
        assert!(!redeemed, "a RAV that grew is no longer fully collected");
    }

    #[tokio::test]
    async fn update_notifies_indexer_service_only_when_it_clears_a_stamp() {
        let context = horizon_adapter_with_testcontainers().await;
        let channel = "tap_horizon_rav_redeemed_notification";
        let mut listener = sqlx::postgres::PgListener::connect_with(&context.pgpool)
            .await
            .unwrap();
        listener.listen(channel).await.unwrap();
        let rav = |timestamp: u64, value: u128| {
            Horizon::create_rav(ALLOCATION_ID_0, SIGNER.0.clone(), timestamp, value)
        };
        context.update_last_rav(rav(1, 10)).await.unwrap();
        listener.recv().await.unwrap();

        // Notices arrive in commit order, so a marker sent next shows the update sent none.
        context.update_last_rav(rav(2, 15)).await.unwrap();
        sqlx::query("SELECT pg_notify($1, 'marker')")
            .bind(channel)
            .execute(&context.pgpool)
            .await
            .unwrap();
        assert_eq!(listener.recv().await.unwrap().payload(), "marker");

        // Clearing a stamp still sends one, so indexer-service stops treating the RAV as redeemed.
        sqlx::query("UPDATE tap_horizon_ravs SET last = true, redeemed_at = NOW()")
            .execute(&context.pgpool)
            .await
            .unwrap();
        listener.recv().await.unwrap();
        context.update_last_rav(rav(3, 20)).await.unwrap();
        let notice = listener.recv().await.unwrap();
        assert!(
            notice.payload().contains(r#""redeemed": false"#),
            "{}",
            notice.payload()
        );
    }
}
