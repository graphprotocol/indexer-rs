// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use sqlx::PgPool;

/// Warns about cost models left in the database. They no longer set a price, so an indexer that
/// relied on one learns to set `service.min_query_fee` instead.
pub async fn warn_about_unused_cost_models(pool: PgPool) {
    match count_cost_models(&pool).await {
        Ok(0) => {}
        Ok(count) => tracing::warn!(
            count,
            "Cost models in the database no longer set a price. Set service.min_query_fee in the \
            config instead"
        ),
        Err(error) => tracing::warn!(%error, "Could not count cost models in the database"),
    }
}

async fn count_cost_models(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(r#"SELECT COUNT(*) FROM "CostModels" WHERE model IS NOT NULL"#)
        .fetch_one(pool)
        .await
}

#[cfg(test)]
mod tests {
    use super::count_cost_models;

    #[tokio::test]
    async fn counts_the_cost_models_left_in_the_database() {
        let test_db = test_assets::setup_shared_test_db().await;
        sqlx::query(r#"INSERT INTO "CostModels" (deployment, model) VALUES ('global', 'default => 0.0001;')"#)
            .execute(&test_db.pool)
            .await
            .unwrap();
        assert_eq!(count_cost_models(&test_db.pool).await.unwrap(), 1);
    }
}
