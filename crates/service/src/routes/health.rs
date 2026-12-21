// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use axum::{
    extract::{Path, State},
    response::{IntoResponse, Response as AxumResponse},
    Json,
};
use graphql_client::GraphQLQuery;
use indexer_query::{health_query, HealthQuery};
use reqwest::StatusCode;
use serde_json::json;
use thiserror::Error;

use super::reply::read_reply;
use crate::service::GraphNodeState;

#[derive(Debug, Error)]
pub enum CheckHealthError {
    #[error("Failed to send request")]
    RequestFailed,
    #[error("Failed to decode response")]
    BadResponse,
    #[error("Deployment not found")]
    DeploymentNotFound,
    #[error("Invalid health status found")]
    InvalidHealthStatus,
}

impl IntoResponse for CheckHealthError {
    fn into_response(self) -> AxumResponse {
        let status = match &self {
            CheckHealthError::DeploymentNotFound => StatusCode::NOT_FOUND,
            CheckHealthError::InvalidHealthStatus | CheckHealthError::BadResponse => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
            CheckHealthError::RequestFailed => StatusCode::BAD_GATEWAY,
        };
        let body = serde_json::json!({
            "errors": [self.to_string()],
        });
        (status, Json(body)).into_response()
    }
}

pub async fn health(
    Path(deployment_id): Path<String>,
    State(graph_node): State<GraphNodeState>,
) -> Result<impl IntoResponse, CheckHealthError> {
    let req_body = HealthQuery::build_query(health_query::Variables {
        ids: vec![deployment_id],
    });

    let response = graph_node
        .graph_node_client
        .post(graph_node.graph_node_status_url.clone())
        .json(&req_body)
        .send()
        .await
        .map_err(|_| CheckHealthError::RequestFailed)?;

    let body = read_reply(response, graph_node.max_response_body_size)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "Failed to read graph-node's reply to a health query");
            CheckHealthError::BadResponse
        })?;
    let graphql_response: graphql_client::Response<health_query::ResponseData> =
        serde_json::from_slice(&body).map_err(|_| CheckHealthError::BadResponse)?;

    let data = match (graphql_response.data, graphql_response.errors) {
        (Some(data), None) => data,
        _ => return Err(CheckHealthError::BadResponse),
    };

    let Some(status) = data.indexing_statuses.first() else {
        return Err(CheckHealthError::DeploymentNotFound);
    };
    let health_response = match status.health {
        health_query::Health::healthy => json!({ "health": status.health }),
        health_query::Health::unhealthy => {
            let errors: Vec<&String> = status
                .non_fatal_errors
                .iter()
                .map(|msg| &msg.message)
                .collect();
            json!({ "health": status.health, "nonFatalErrors": errors })
        }
        health_query::Health::failed => {
            json!({ "health": status.health, "fatalError": status.fatal_error.as_ref().map_or("null", |msg| &msg.message) })
        }
        health_query::Health::Other(_) => return Err(CheckHealthError::InvalidHealthStatus),
    };
    Ok(Json(health_response))
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
        routing::get,
        Router,
    };
    use serde_json::json;
    use tower::ServiceExt;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    use super::health;
    use crate::service::GraphNodeState;

    async fn graph_node_reporting_a_healthy_deployment() -> MockServer {
        let graph_node = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/status"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": {
                    "indexingStatuses": [
                        {"health": "healthy", "fatalError": null, "nonFatalErrors": []}
                    ]
                }
            })))
            .mount(&graph_node)
            .await;
        graph_node
    }

    async fn ask_for_health(
        graph_node: &MockServer,
        max_response_body_size: usize,
    ) -> (StatusCode, String) {
        let state = GraphNodeState {
            graph_node_client: reqwest::Client::new(),
            graph_node_status_url: format!("{}/status", graph_node.uri()).parse().unwrap(),
            graph_node_query_base_url: graph_node.uri().parse().unwrap(),
            max_response_body_size,
        };
        let app = Router::new().route(
            "/subgraph/health/{deployment_id}",
            get(health).with_state(state),
        );
        let request = Request::builder()
            .uri("/subgraph/health/QmU7zqJyHSyUP3yFii8sBtHT8FaJn2WmUnRvwjAUTjwMBP")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn reply_under_the_limit_is_reported() {
        let graph_node = graph_node_reporting_a_healthy_deployment().await;

        let (status, body) = ask_for_health(&graph_node, 1024).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, r#"{"health":"healthy"}"#);
    }

    #[tokio::test]
    async fn reply_over_the_limit_is_refused() {
        let graph_node = graph_node_reporting_a_healthy_deployment().await;

        let (status, body) = ask_for_health(&graph_node, 10).await;

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    }
}
