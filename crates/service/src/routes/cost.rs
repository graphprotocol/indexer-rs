// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::{str::FromStr, sync::LazyLock};

use async_graphql::{Context, EmptyMutation, EmptySubscription, Object, Schema, SimpleObject};
use prometheus::{register_counter, register_histogram, Counter, Histogram};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use thegraph_core::DeploymentId;

use crate::database::cost_model::{self, CostModel};

// No deployment label: the caller picks the deployment, so a label per deployment would let any
// caller add metric series, and memory, without end.
pub static COST_MODEL_METRIC: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(
        "indexer_cost_model_seconds",
        "Histogram metric for single cost model query",
    )
    .unwrap()
});
pub static COST_MODEL_FAILED: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "indexer_cost_model_failed_total",
        "Total failed Cost Model query",
    )
    .unwrap()
});
pub static COST_MODEL_INVALID: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "indexer_cost_model_invalid_total",
        "Cost model queries with invalid deployment id",
    )
    .unwrap()
});
pub static COST_MODEL_BATCH_METRIC: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(
        "indexer_cost_model_batch_seconds",
        "Histogram metric for batch cost model query",
    )
    .unwrap()
});
pub static COST_MODEL_BATCH_SIZE: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(
        "indexer_cost_model_batch_size",
        "This shows the size of deployment ids cost model batch queries got",
    )
    .unwrap()
});
pub static COST_MODEL_BATCH_FAILED: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "indexer_cost_model_batch_failed_total",
        "Total failed batch cost model queries",
    )
    .unwrap()
});
pub static COST_MODEL_BATCH_INVALID: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "indexer_cost_model_batch_invalid_total",
        "Batch cost model queries with invalid deployment ids",
    )
    .unwrap()
});
pub static COST_MODEL_BATCH_LIMIT_EXCEEDED: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "indexer_cost_model_batch_limit_exceeded_total",
        "Batch cost model queries rejected for exceeding size limit",
    )
    .unwrap()
});

#[derive(Clone, Debug, Serialize, Deserialize, SimpleObject)]
pub struct GraphQlCostModel {
    pub deployment: String,
    pub model: Option<String>,
    pub variables: Option<Value>,
}

impl From<CostModel> for GraphQlCostModel {
    fn from(model: CostModel) -> Self {
        Self {
            deployment: model.deployment.to_string(),
            model: model.model,
            variables: model.variables,
        }
    }
}

pub struct Query {
    max_batch_size: usize,
}

impl Query {
    pub fn new(max_batch_size: usize) -> Self {
        Self { max_batch_size }
    }
}

#[Object]
impl Query {
    async fn cost_model(
        &self,
        ctx: &Context<'_>,
        deployment: String,
    ) -> Result<Option<GraphQlCostModel>, anyhow::Error> {
        let deployment_id =
            DeploymentId::from_str(&deployment).inspect_err(|_| COST_MODEL_INVALID.inc())?;

        let _timer = COST_MODEL_METRIC.start_timer();
        self._cost_model(ctx, deployment_id)
            .await
            .inspect_err(|_| COST_MODEL_FAILED.inc())
    }

    async fn cost_models(
        &self,
        ctx: &Context<'_>,
        deployments: Vec<String>,
    ) -> Result<Vec<GraphQlCostModel>, anyhow::Error> {
        if deployments.len() > self.max_batch_size {
            COST_MODEL_BATCH_LIMIT_EXCEEDED.inc();
            return Err(anyhow::anyhow!(
                "Batch size {} exceeds maximum allowed ({})",
                deployments.len(),
                self.max_batch_size
            ));
        }

        let deployment_ids = deployments
            .into_iter()
            .map(|s| DeploymentId::from_str(&s))
            .collect::<Result<Vec<DeploymentId>, _>>()
            .inspect_err(|_| COST_MODEL_BATCH_INVALID.inc())?;

        let _metric = COST_MODEL_BATCH_METRIC.start_timer();

        COST_MODEL_BATCH_SIZE.observe(deployment_ids.len() as f64);

        self._cost_models(ctx, deployment_ids)
            .await
            .inspect_err(|_| COST_MODEL_BATCH_FAILED.inc())
    }
}

impl Query {
    async fn _cost_models(
        &self,
        ctx: &Context<'_>,
        deployment_ids: Vec<DeploymentId>,
    ) -> Result<Vec<GraphQlCostModel>, anyhow::Error> {
        let pool = &ctx.data_unchecked::<PgPool>();
        let cost_models = cost_model::cost_models(pool, &deployment_ids).await?;
        Ok(cost_models.into_iter().map(|m| m.into()).collect())
    }

    async fn _cost_model(
        &self,
        ctx: &Context<'_>,
        deployment_id: DeploymentId,
    ) -> Result<Option<GraphQlCostModel>, anyhow::Error> {
        let pool = &ctx.data_unchecked::<PgPool>();
        Ok(cost_model::cost_model(pool, &deployment_id)
            .await
            .map(|model_opt| model_opt.map(GraphQlCostModel::from))?)
    }
}

pub type CostSchema = Schema<Query, EmptyMutation, EmptySubscription>;

pub async fn build_schema(data: PgPool, max_batch_size: usize) -> CostSchema {
    Schema::build(Query::new(max_batch_size), EmptyMutation, EmptySubscription)
        .data(data)
        .finish()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sqlx::postgres::PgPoolOptions;
    use thegraph_core::alloy::primitives::B256;

    use super::*;

    fn series(name: &str) -> usize {
        prometheus::gather()
            .iter()
            .find(|family| family.name() == name)
            .map_or(0, |family| family.get_metric().len())
    }

    /// Callers choose the deployment, so a series per deployment let them grow memory without end.
    #[tokio::test]
    async fn cost_model_metrics_keep_1_series_whatever_the_deployment() {
        // Arrange: a database that refuses connections, so every query fails quickly.
        let pool = PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(100))
            .connect_lazy("postgres://127.0.0.1:1/none")
            .unwrap();
        let schema = build_schema(pool, 200).await;

        // Act
        for byte in [1, 2] {
            let deployment = DeploymentId::new(B256::repeat_byte(byte));
            let query = format!(r#"{{ costModel(deployment: "{deployment}") {{ model }} }}"#);
            schema.execute(query).await;
        }

        // Assert
        assert_eq!(series("indexer_cost_model_seconds"), 1);
        assert_eq!(series("indexer_cost_model_failed_total"), 1);
    }
}
