// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use bigdecimal::num_bigint::BigInt;
use sqlx::{postgres::PgArguments, query::Query, types::BigDecimal, PgPool, Postgres};
use tap_core::{manager::adapters::ReceiptStore, receipt::WithValueAndTimestamp};
use thegraph_core::alloy::{hex::ToHexExt, sol_types::Eip712Domain};
use tokio::{
    sync::{mpsc::Receiver, oneshot::Sender as OneShotSender},
    task::JoinHandle,
    time::{timeout_at, Instant},
};
use tokio_util::sync::CancellationToken;

use super::{AdapterError, CheckingReceipt, IndexerTapContext, TapReceipt};
use crate::{
    constants::{
        TAP_RECEIPT_RETRY_MAX_DELAY, TAP_RECEIPT_RETRY_MIN_DELAY, TAP_RECEIPT_STORAGE_BATCH_SIZE,
        TAP_RECEIPT_STORE_TIMEOUT,
    },
    metrics::{
        RECEIPT_INSERT_BATCH_SIZE, RECEIPT_INSERT_SECONDS, RECEIPT_STORE_QUEUE_DEPTH,
        RECEIPT_STORE_RETRIES, RECEIPT_STORE_SECONDS,
    },
};

#[derive(Clone)]
pub struct InnerContext {
    pub pgpool: PgPool,
}

/// A receipt to store, and the request that waits for it until `deadline`.
pub struct PendingReceipt {
    receipt: DatabaseReceipt,
    deadline: Instant,
    stored: OneShotSender<()>,
}

impl InnerContext {
    /// Stores a batch and tells each waiting request once its receipt is stored. A failed
    /// write is retried with capped backoff while any request still waits; a request that
    /// stopped waiting has failed its query, so its receipt is dropped from the batch.
    ///
    /// Each attempt ends at the batch's earliest deadline, so a stuck write cannot hold
    /// the writer, or commit a receipt, after a query that waits for it has failed.
    async fn process_db_receipts(&self, mut buffer: Vec<PendingReceipt>) {
        let mut delay = TAP_RECEIPT_RETRY_MIN_DELAY;
        let mut retry = false;
        loop {
            let now = Instant::now();
            buffer.retain(|pending| !pending.stored.is_closed() && pending.deadline > now);
            let Some(deadline) = buffer.iter().map(|pending| pending.deadline).min() else {
                return;
            };
            RECEIPT_INSERT_BATCH_SIZE.observe(buffer.len() as f64);
            let timer = RECEIPT_INSERT_SECONDS.start_timer();
            let receipts: Vec<_> = buffer.iter().map(|pending| &pending.receipt.0).collect();
            let result =
                timeout_at(deadline, self.store_receipts_v2(&receipts, retry, deadline)).await;
            timer.observe_duration();
            match result {
                Ok(Ok(_)) => break,
                Ok(Err(error)) => tracing::warn!(
                    %error,
                    receipts = buffer.len(),
                    retry_in = ?delay,
                    "Failed to store receipts; retrying"
                ),
                Err(_) => tracing::warn!(
                    receipts = buffer.len(),
                    retry_in = ?delay,
                    "Timed out storing receipts; retrying"
                ),
            }
            RECEIPT_STORE_RETRIES.inc();
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(TAP_RECEIPT_RETRY_MAX_DELAY);
            retry = true;
        }
        for pending in buffer {
            let _ = pending.stored.send(());
        }
    }

    /// Inserts `receipts` and returns how many rows were inserted. The server cancels the
    /// INSERT at `deadline`. A retry skips receipts that a failed attempt stored anyway
    /// (its commit succeeded but the reply was lost).
    async fn store_receipts_v2(
        &self,
        receipts: &[&DbReceiptV2],
        retry: bool,
        deadline: Instant,
    ) -> Result<u64, sqlx::Error> {
        let sql = insert_sql(retry);
        let mut tx = self.pgpool.begin().await?;
        let timeout_ms = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .max(1);
        // SET LOCAL statement_timeout, as a function so the value can be bound.
        sqlx::query("SELECT set_config('statement_timeout', $1, true)")
            .bind(format!("{timeout_ms}ms"))
            .execute(&mut *tx)
            .await?;
        let inserted = insert_query(&sql, receipts.iter().copied())
            .execute(&mut *tx)
            .await?
            .rows_affected();
        tx.commit().await?;
        Ok(inserted)
    }
}

/// The receipt INSERT. On a retry it skips receipts already stored. A stored duplicate
/// has the same `timestamp_ns`, which keys the probe to that column's index.
fn insert_sql(retry: bool) -> String {
    let skip_stored = if retry {
        "WHERE NOT EXISTS (SELECT 1 FROM tap_horizon_receipts t \
         WHERE t.timestamp_ns = r.timestamp_ns \
         AND t.collection_id = r.collection_id AND t.signature = r.signature)"
    } else {
        ""
    };
    format!(
        r#"INSERT INTO tap_horizon_receipts (
            signer_address,
            signature,
            collection_id,
            payer,
            data_service,
            service_provider,
            timestamp_ns,
            nonce,
            value
        ) SELECT * FROM UNNEST(
            $1::CHAR(40)[],
            $2::BYTEA[],
            $3::CHAR(64)[],
            $4::CHAR(40)[],
            $5::CHAR(40)[],
            $6::CHAR(40)[],
            $7::NUMERIC(20)[],
            $8::NUMERIC(20)[],
            $9::NUMERIC(40)[]
        ) AS r (signer_address, signature, collection_id, payer, data_service,
                service_provider, timestamp_ns, nonce, value)
        {skip_stored}"#
    )
}

/// Binds `receipts` to `sql`, column by column.
fn insert_query<'q, 'r: 'q>(
    sql: &'q str,
    receipts: impl ExactSizeIterator<Item = &'r DbReceiptV2>,
) -> Query<'q, Postgres, PgArguments> {
    let receipts_len = receipts.len();
    let mut signers = Vec::with_capacity(receipts_len);
    let mut signatures = Vec::with_capacity(receipts_len);
    let mut collection_ids = Vec::with_capacity(receipts_len);
    let mut payers = Vec::with_capacity(receipts_len);
    let mut data_services = Vec::with_capacity(receipts_len);
    let mut service_providers = Vec::with_capacity(receipts_len);
    let mut timestamps = Vec::with_capacity(receipts_len);
    let mut nonces = Vec::with_capacity(receipts_len);
    let mut values = Vec::with_capacity(receipts_len);

    for receipt in receipts {
        signers.push(receipt.signer_address.as_str());
        signatures.push(receipt.signature.as_slice());
        collection_ids.push(receipt.collection_id.as_str());
        payers.push(receipt.payer.as_str());
        data_services.push(receipt.data_service.as_str());
        service_providers.push(receipt.service_provider.as_str());
        timestamps.push(&receipt.timestamp_ns);
        nonces.push(&receipt.nonce);
        values.push(&receipt.value);
    }
    sqlx::query(sql)
        .bind(signers)
        .bind(signatures)
        .bind(collection_ids)
        .bind(payers)
        .bind(data_services)
        .bind(service_providers)
        .bind(timestamps)
        .bind(nonces)
        .bind(values)
}

impl IndexerTapContext {
    pub fn spawn_store_receipt_task(
        inner_context: InnerContext,
        mut receiver: Receiver<PendingReceipt>,
        cancelation_token: CancellationToken,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let mut buffer = Vec::with_capacity(TAP_RECEIPT_STORAGE_BATCH_SIZE);
                tokio::select! {
                    biased;
                    _ = receiver.recv_many(&mut buffer, TAP_RECEIPT_STORAGE_BATCH_SIZE) => {
                        RECEIPT_STORE_QUEUE_DEPTH.set(receiver.len() as i64);
                        inner_context.process_db_receipts(buffer).await;
                    }
                    _ = cancelation_token.cancelled() => { break },
                }
            }
        })
    }
}

#[async_trait::async_trait]
impl ReceiptStore<TapReceipt> for IndexerTapContext {
    type AdapterError = AdapterError;

    async fn store_receipt(&self, receipt: CheckingReceipt) -> Result<u64, Self::AdapterError> {
        let receipt = DatabaseReceipt::from_receipt(receipt, &self.domain_separator_v2)?;
        let start = Instant::now();
        let deadline = start + TAP_RECEIPT_STORE_TIMEOUT;
        let (stored, stored_rx) = tokio::sync::oneshot::channel();
        // Fail the query unless its receipt is stored by the deadline; the writer then drops it.
        let result = timeout_at(deadline, async {
            let pending = PendingReceipt {
                receipt,
                deadline,
                stored,
            };
            self.receipt_producer.send(pending).await.map_err(|e| {
                tracing::error!(error = %e, "Failed to queue receipt for storage");
                AdapterError::ChannelSend
            })?;
            RECEIPT_STORE_QUEUE_DEPTH.set(
                (self.receipt_producer.max_capacity() - self.receipt_producer.capacity()) as i64,
            );
            stored_rx.await.map_err(AdapterError::ChannelRecv)
        })
        .await
        .unwrap_or(Err(AdapterError::StoreTimeout));

        let outcome = match &result {
            Ok(()) => "ok",
            Err(AdapterError::StoreTimeout) => "timeout",
            Err(_) => "error",
        };
        RECEIPT_STORE_SECONDS
            .with_label_values(&[outcome])
            .observe(start.elapsed().as_secs_f64());

        // We don't need receipt_ids
        result.map(|()| 0)
    }
}

pub struct DatabaseReceipt(pub DbReceiptV2);

impl DatabaseReceipt {
    fn from_receipt(
        receipt: CheckingReceipt,
        separator: &Eip712Domain,
    ) -> Result<Self, AdapterError> {
        Ok(Self(DbReceiptV2::from_receipt(
            receipt.signed_receipt().as_ref(),
            separator,
        )?))
    }
}

pub struct DbReceiptV2 {
    signer_address: String,
    signature: Vec<u8>,
    collection_id: String,
    payer: String,
    data_service: String,
    service_provider: String,
    timestamp_ns: BigDecimal,
    nonce: BigDecimal,
    value: BigDecimal,
}

impl DbReceiptV2 {
    fn from_receipt(
        receipt: &tap_graph::v2::SignedReceipt,
        separator: &Eip712Domain,
    ) -> Result<Self, AdapterError> {
        let collection_id =
            thegraph_core::CollectionId::from(receipt.message.collection_id).encode_hex();

        let payer = receipt.message.payer.encode_hex();
        let data_service = receipt.message.data_service.encode_hex();
        let service_provider = receipt.message.service_provider.encode_hex();
        let signature = receipt.signature.as_bytes().to_vec();

        let signer_address = receipt
            .recover_signer(separator)
            .map_err(|e| {
                tracing::error!(error = %e, "Failed to recover V2 receipt signer");
                AdapterError::SignerRecovery(e)
            })?
            .encode_hex();

        let timestamp_ns = BigDecimal::from(receipt.timestamp_ns());
        let nonce = BigDecimal::from(receipt.message.nonce);
        let value = BigDecimal::from(BigInt::from(receipt.value()));
        Ok(Self {
            collection_id,
            payer,
            data_service,
            service_provider,
            nonce,
            signature,
            signer_address,
            timestamp_ns,
            value,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Duration};

    use futures::future::{join_all, BoxFuture};
    use sqlx::{
        migrate::{MigrationSource, Migrator},
        types::BigDecimal,
        PgPool, Row,
    };
    use tap_core::{manager::adapters::ReceiptStore, receipt::ReceiptWithState};
    use test_assets::{create_signed_receipt_v2, TAP_EIP712_DOMAIN_V2};
    use tokio::time::Instant;

    use crate::{
        constants::TAP_RECEIPT_STORE_TIMEOUT,
        metrics::RECEIPT_STORE_RETRIES,
        tap::{
            receipt_store::{insert_query, insert_sql, DbReceiptV2, InnerContext},
            AdapterError, CheckingReceipt, IndexerTapContext, TapReceipt,
        },
    };

    fn deadline() -> Instant {
        Instant::now() + TAP_RECEIPT_STORE_TIMEOUT
    }

    async fn create_v2() -> DbReceiptV2 {
        let v2 = create_signed_receipt_v2().call().await;
        DbReceiptV2::from_receipt(&v2, &TAP_EIP712_DOMAIN_V2).unwrap()
    }

    async fn checking_receipt(nonce: u64) -> CheckingReceipt {
        let receipt = create_signed_receipt_v2().nonce(nonce).call().await;
        ReceiptWithState::new(TapReceipt(receipt))
    }

    /// Makes receipt writes fail (`false`) or succeed again (`true`).
    async fn accept_writes(pool: &PgPool, accept: bool) {
        let (from, to) = if accept {
            ("receipts_away", "tap_horizon_receipts")
        } else {
            ("tap_horizon_receipts", "receipts_away")
        };
        sqlx::query(&format!("ALTER TABLE {from} RENAME TO {to}"))
            .execute(pool)
            .await
            .unwrap();
    }

    async fn stored_nonces(pool: &PgPool) -> Vec<BigDecimal> {
        sqlx::query_scalar("SELECT nonce FROM tap_horizon_receipts ORDER BY nonce")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    mod when_all_migrations_are_run {
        use super::*;

        #[tokio::test]
        async fn receipts_are_stored_once_the_database_accepts_writes() {
            let pool = test_assets::setup_shared_test_db().await.pool;
            let context = IndexerTapContext::new(pool.clone(), TAP_EIP712_DOMAIN_V2.clone()).await;
            let retries = RECEIPT_STORE_RETRIES.get();
            accept_writes(&pool, false).await;

            let receipts = join_all((1..=3).map(checking_receipt)).await;
            let (stored, ()) = tokio::join!(
                join_all(receipts.into_iter().map(|r| context.store_receipt(r))),
                async {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    accept_writes(&pool, true).await;
                }
            );

            assert!(stored.iter().all(Result::is_ok), "{stored:?}");
            assert!(RECEIPT_STORE_RETRIES.get() > retries);
            assert_eq!(stored_nonces(&pool).await, [1, 2, 3].map(BigDecimal::from));
        }

        #[tokio::test]
        async fn queries_fail_when_their_receipt_is_not_stored_in_time() {
            let pool = test_assets::setup_shared_test_db().await.pool;
            let context = IndexerTapContext::new(pool.clone(), TAP_EIP712_DOMAIN_V2.clone()).await;
            accept_writes(&pool, false).await;

            let result = context.store_receipt(checking_receipt(1).await).await;
            assert!(
                matches!(result, Err(AdapterError::StoreTimeout)),
                "{result:?}"
            );

            // The writer drops the receipt of a failed query instead of storing it later.
            // (Only a commit already in flight at the deadline can still store it.)
            accept_writes(&pool, true).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert!(stored_nonces(&pool).await.is_empty());
        }

        #[tokio::test]
        async fn stuck_writes_are_cancelled_at_the_deadline() {
            let pool = test_assets::setup_shared_test_db().await.pool;
            let context = IndexerTapContext::new(pool.clone(), TAP_EIP712_DOMAIN_V2.clone()).await;
            let mut lock = pool.begin().await.unwrap();
            sqlx::query("LOCK TABLE tap_horizon_receipts")
                .execute(&mut *lock)
                .await
                .unwrap();

            let result = context.store_receipt(checking_receipt(1).await).await;
            assert!(
                matches!(result, Err(AdapterError::StoreTimeout)),
                "{result:?}"
            );

            // The INSERT that waited for the lock was cancelled, not left to commit.
            lock.commit().await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(stored_nonces(&pool).await.is_empty());
            // And the writer is free for the next receipt.
            context
                .store_receipt(checking_receipt(2).await)
                .await
                .unwrap();
            assert_eq!(stored_nonces(&pool).await, [BigDecimal::from(2)]);
        }

        #[tokio::test]
        async fn retries_skip_receipts_already_stored() {
            let pool = test_assets::setup_shared_test_db().await.pool;
            let context = InnerContext {
                pgpool: pool.clone(),
            };
            let receipt = create_v2().await;
            let receipts = [&receipt];

            assert_eq!(
                context
                    .store_receipts_v2(&receipts, false, deadline())
                    .await
                    .unwrap(),
                1
            );
            // A large collection, so that only an index on `timestamp_ns` keeps the
            // retry's probe for stored receipts off a scan of the whole table.
            sqlx::raw_sql(
                "ALTER TABLE tap_horizon_receipts DISABLE TRIGGER receipt_update;
                 INSERT INTO tap_horizon_receipts (signer_address, signature, collection_id,
                     payer, data_service, service_provider, timestamp_ns, nonce, value)
                 SELECT signer_address, decode(md5(i::text), 'hex'), collection_id, payer,
                     data_service, service_provider, timestamp_ns + i, nonce, value
                 FROM tap_horizon_receipts, generate_series(1, 100000) i;
                 ALTER TABLE tap_horizon_receipts ENABLE TRIGGER receipt_update;
                 ANALYZE tap_horizon_receipts;",
            )
            .execute(&pool)
            .await
            .unwrap();

            // The first attempt committed but its reply was lost.
            assert_eq!(
                context
                    .store_receipts_v2(&receipts, true, deadline())
                    .await
                    .unwrap(),
                0
            );
            let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM tap_horizon_receipts")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(stored, 100_001);

            let explain = format!("EXPLAIN {}", insert_sql(true));
            let plan: Vec<String> = insert_query(&explain, receipts.into_iter())
                .fetch_all(&pool)
                .await
                .unwrap()
                .iter()
                .map(|row| row.get(0))
                .collect();
            assert!(
                !plan.iter().any(|line| line.contains("Seq Scan")),
                "{plan:#?}"
            );
        }
    }

    mod when_horizon_migrations_are_ignored {
        use super::*;

        #[tokio::test]
        async fn test_cases_with_v2_receipts_fails_to_process() {
            // Create a database without horizon migrations by running a custom migrator
            // that excludes horizon-related migrations
            let migrator = create_migrator();
            let test_db = test_assets::setup_test_db_with_migrator(migrator).await;

            let context = InnerContext {
                pgpool: test_db.pool,
            };

            let db_error = context
                .store_receipts_v2(&[&create_v2().await], false, deadline())
                .await
                .unwrap_err();

            assert!(
                db_error.to_string().contains("tap_horizon_receipts"),
                "Expected error about missing tap_horizon_receipts table, got: {}",
                db_error
            );
        }

        pub fn create_migrator() -> Migrator {
            futures::executor::block_on(Migrator::new(MigrationRunner::new(
                "../../migrations",
                ["horizon"],
            )))
            .unwrap()
        }

        #[derive(Debug)]
        pub struct MigrationRunner {
            migration_path: PathBuf,
            ignored_migrations: Vec<String>,
        }

        impl MigrationRunner {
            /// Construct a new MigrationRunner that does not apply the given migrations.
            ///
            /// `ignored_migrations` is any iterable of strings that describes which
            /// migrations to be ignored.
            pub fn new<I>(path: impl Into<PathBuf>, ignored_migrations: I) -> Self
            where
                I: IntoIterator,
                I::Item: Into<String>,
            {
                Self {
                    migration_path: path.into(),
                    ignored_migrations: ignored_migrations.into_iter().map(Into::into).collect(),
                }
            }
        }

        impl MigrationSource<'static> for MigrationRunner {
            fn resolve(
                self,
            ) -> BoxFuture<'static, Result<Vec<sqlx::migrate::Migration>, sqlx::error::BoxDynError>>
            {
                Box::pin(async move {
                    let canonical = self.migration_path.canonicalize()?;
                    let migrations_with_paths =
                        sqlx::migrate::resolve_blocking(&canonical).unwrap();

                    let migrations_with_paths = migrations_with_paths
                        .into_iter()
                        .filter(|(_, p)| {
                            let path = p.to_str().unwrap();
                            self.ignored_migrations
                                .iter()
                                .any(|ignored| !path.contains(ignored))
                        })
                        .collect::<Vec<_>>();

                    Ok(migrations_with_paths.into_iter().map(|(m, _p)| m).collect())
                })
            }
        }
    }
}
