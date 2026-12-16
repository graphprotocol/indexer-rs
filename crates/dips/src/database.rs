// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! PostgreSQL implementation of [`RcaStore`].
//!
//! This module provides [`PsqlRcaStore`], which persists validated RCA proposals
//! to the `pending_rca_proposals` table. The indexer-agent queries this table
//! directly to find pending proposals and decide on-chain acceptance.
//!
//! # Shared Database
//!
//! indexer-rs (Rust) and indexer-agent (TypeScript) share the same PostgreSQL
//! database. This module only writes; the agent reads and updates status:
//!
//! ```text
//! indexer-rs ──INSERT──> pending_rca_proposals <──SELECT/UPDATE── indexer-agent
//! ```
//!
//! # Status Lifecycle
//!
//! 1. indexer-rs inserts with status = "pending"
//! 2. indexer-agent queries pending proposals
//! 3. Agent validates allocation availability, accepts on-chain
//! 4. Agent updates status to "accepted" or "rejected"
//! 5. Once an accepted agreement finishes, the agent marks it "completed"
//!
//! Steps 2 to 5 are the indexer-agent's side of the contract and live in that
//! separate repository; the only status this crate ever writes is "pending".
//!
//! The optional `max_new_agreements_per_24h` cap counts only "pending" and
//! "accepted" rows from the last 24 hours, so reaching "completed" or "rejected"
//! frees capacity again.
//!
//! # Idempotency
//!
//! The `store_rca` operation is idempotent: inserting the same agreement ID twice
//! succeeds both times. This handles retry scenarios where Dipper re-sends an RCA
//! after a timeout (network partition, crash after INSERT but before response, etc.).
//!
//! Without idempotency, the retry would fail with a duplicate key error, causing
//! Dipper to mark the agreement as failed even though it was successfully stored.

use std::{any::Any, time::Duration};

use async_trait::async_trait;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::{
    store::{RcaStore, StoredProposal},
    DipsError,
};

/// PostgreSQL implementation of RcaStore for RecurringCollectionAgreement.
#[derive(Debug)]
pub struct PsqlRcaStore {
    pub pool: PgPool,
}

#[async_trait]
impl RcaStore for PsqlRcaStore {
    async fn store_rca(
        &self,
        agreement_id: Uuid,
        signed_rca: Vec<u8>,
        version: u64,
    ) -> Result<(), DipsError> {
        // ON CONFLICT DO NOTHING makes this idempotent: retries with the same
        // agreement_id succeed without error, enabling safe Dipper retries.
        sqlx::query(
            "INSERT INTO pending_rca_proposals (id, signed_payload, version, status, created_at, updated_at)
             VALUES ($1, $2, $3, 'pending', NOW(), NOW())
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(agreement_id)
        .bind(signed_rca)
        .bind(version as i16)
        .execute(&self.pool)
        .await
        .map_err(|e| DipsError::UnknownError(e.into()))?;

        Ok(())
    }

    async fn lookup(&self, agreement_id: Uuid) -> Result<Option<StoredProposal>, DipsError> {
        let row =
            sqlx::query("SELECT status, signed_payload FROM pending_rca_proposals WHERE id = $1")
                .bind(agreement_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| DipsError::UnknownError(e.into()))?;

        Ok(row.map(|row| StoredProposal {
            status: row.get("status"),
            signed_payload: row.get("signed_payload"),
        }))
    }

    async fn count_since(&self, window: Duration) -> Result<u64, DipsError> {
        // Count live agreements only: 'pending' (awaiting the agent) and 'accepted'.
        // The agent records rejected and expired proposals as 'rejected' and finished
        // ones as 'completed', so neither counts. NOW() is the DB clock, so the window
        // ignores host clock skew.
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pending_rca_proposals
             WHERE status IN ('pending', 'accepted')
               AND created_at >= NOW() - ($1 * interval '1 second')",
        )
        .bind(window.as_secs() as i64)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DipsError::UnknownError(e.into()))?;

        Ok(count.max(0) as u64)
    }

    async fn live_payloads(&self) -> Result<Vec<(Uuid, Vec<u8>)>, DipsError> {
        sqlx::query_as(
            "SELECT id, signed_payload FROM pending_rca_proposals
             WHERE status IN ('pending', 'accepted')",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DipsError::UnknownError(e.into()))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::PROTOCOL_VERSION;

    /// Insert a proposal row with `status`, created `hours_ago` before the DB clock.
    async fn insert_at(pool: &PgPool, id: Uuid, hours_ago: i64, status: &str) {
        sqlx::query(
            "INSERT INTO pending_rca_proposals (id, signed_payload, version, status, created_at, updated_at)
             VALUES ($1, $2, 2, $4, NOW() - ($3 * interval '1 hour'), NOW())",
        )
        .bind(id)
        .bind(vec![1u8, 2, 3])
        .bind(hours_ago)
        .bind(status)
        .execute(pool)
        .await
        .unwrap();
    }

    // Needs Docker; skipped locally, runs on CI.
    #[tokio::test]
    async fn test_lookup_roundtrip() {
        // Arrange
        let test_db = test_assets::setup_shared_test_db().await;
        let store = PsqlRcaStore {
            pool: test_db.pool.clone(),
        };
        let id = Uuid::now_v7();
        let payload = vec![1u8, 2, 3, 4, 5];

        // Act + Assert: absent id resolves to None.
        assert!(store.lookup(id).await.unwrap().is_none());

        // Act + Assert: after store_rca the row is found with default status.
        store
            .store_rca(id, payload.clone(), PROTOCOL_VERSION)
            .await
            .unwrap();
        let found = store.lookup(id).await.unwrap();
        assert_eq!(
            found,
            Some(StoredProposal {
                status: "pending".to_string(),
                signed_payload: payload,
            })
        );
    }

    // Exercises the rolling-window SQL against a real Postgres (testcontainers);
    // the in-memory store can't, since it ignores the window.
    #[tokio::test]
    async fn count_since_excludes_rows_outside_the_window() {
        let test_db = test_assets::setup_shared_test_db().await;
        let store = PsqlRcaStore {
            pool: test_db.pool.clone(),
        };
        insert_at(&test_db.pool, Uuid::from_u128(1), 1, "pending").await; // inside 24h
        insert_at(&test_db.pool, Uuid::from_u128(2), 25, "pending").await; // outside 24h

        let count = store
            .count_since(Duration::from_secs(24 * 60 * 60))
            .await
            .unwrap();

        assert_eq!(count, 1, "only the row inside the window should count");
    }

    // The cap counts live agreements only; the agent records both rejected and
    // expired proposals as 'rejected', so neither should count toward the cap.
    #[tokio::test]
    async fn count_since_counts_only_pending_and_accepted() {
        let test_db = test_assets::setup_shared_test_db().await;
        let store = PsqlRcaStore {
            pool: test_db.pool.clone(),
        };
        insert_at(&test_db.pool, Uuid::from_u128(1), 1, "pending").await;
        insert_at(&test_db.pool, Uuid::from_u128(2), 1, "accepted").await;
        insert_at(&test_db.pool, Uuid::from_u128(3), 1, "rejected").await;

        let count = store
            .count_since(Duration::from_secs(24 * 60 * 60))
            .await
            .unwrap();

        assert_eq!(count, 2, "only pending and accepted rows should count");
    }

    #[tokio::test]
    async fn live_payloads_returns_only_pending_and_accepted_rows() {
        let test_db = test_assets::setup_shared_test_db().await;
        let store = PsqlRcaStore {
            pool: test_db.pool.clone(),
        };
        insert_at(&test_db.pool, Uuid::from_u128(1), 1, "pending").await;
        insert_at(&test_db.pool, Uuid::from_u128(2), 48, "accepted").await;
        insert_at(&test_db.pool, Uuid::from_u128(3), 1, "rejected").await;
        insert_at(&test_db.pool, Uuid::from_u128(4), 1, "completed").await;

        let mut ids: Vec<Uuid> = store
            .live_payloads()
            .await
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        ids.sort();

        assert_eq!(ids, vec![Uuid::from_u128(1), Uuid::from_u128(2)]);
    }
}
