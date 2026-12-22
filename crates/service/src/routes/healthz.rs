// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use reqwest::Url;
use serde_json::json;

use super::reply::read_reply;

#[derive(Clone)]
pub struct HealthzState {
    pub db: sqlx::PgPool,
    pub http_client: reqwest::Client,
    pub graph_node_status_url: Url,
    pub max_response_body_size: usize,
}

pub async fn healthz(State(state): State<HealthzState>) -> impl IntoResponse {
    let mut ok = true;
    let mut checks = serde_json::Map::new();

    // Database health
    match tokio::time::timeout(
        Duration::from_secs(5),
        sqlx::query("SELECT 1").execute(&state.db),
    )
    .await
    {
        Ok(Ok(_)) => {
            checks.insert("database".into(), json!({ "status": "healthy" }));
        }
        Ok(Err(err)) => {
            ok = false;
            checks.insert(
                "database".into(),
                json!({ "status": "unhealthy", "error": err.to_string() }),
            );
        }
        Err(_) => {
            ok = false;
            checks.insert(
                "database".into(),
                json!({ "status": "unhealthy", "error": "timeout" }),
            );
        }
    }

    // Graph-node health (status endpoint is GraphQL)
    let graph_node_query = json!({
        "query": "{ __typename }"
    });
    match state
        .http_client
        .post(state.graph_node_status_url.clone())
        .timeout(Duration::from_secs(5))
        .json(&graph_node_query)
        .send()
        .await
    {
        Ok(response) => {
            if !response.status().is_success() {
                ok = false;
                checks.insert(
                    "graph_node".into(),
                    json!({
                        "status": "unhealthy",
                        "error": format!("status {}", response.status())
                    }),
                );
            } else {
                let body = read_reply(response, state.max_response_body_size)
                    .await
                    .map_err(|err| err.to_string())
                    .and_then(|body| {
                        serde_json::from_slice::<serde_json::Value>(&body)
                            .map_err(|err| err.to_string())
                    });
                match body {
                    Ok(body) => {
                        if body.get("errors").is_some() {
                            ok = false;
                            checks.insert(
                                "graph_node".into(),
                                json!({ "status": "unhealthy", "error": "graphql errors returned" }),
                            );
                        } else {
                            checks.insert("graph_node".into(), json!({ "status": "healthy" }));
                        }
                    }
                    Err(err) => {
                        ok = false;
                        checks.insert(
                            "graph_node".into(),
                            json!({ "status": "unhealthy", "error": err }),
                        );
                    }
                }
            }
        }
        Err(err) => {
            ok = false;
            checks.insert(
                "graph_node".into(),
                json!({ "status": "unhealthy", "error": err.to_string() }),
            );
        }
    }

    let status = if ok { "healthy" } else { "unhealthy" };
    let http_status = if ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    (
        http_status,
        Json(json!({ "status": status, "checks": checks })),
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::{
        body::{to_bytes, Body},
        http::Request,
        routing::get,
        Router,
    };
    use serde_json::{json, Value};
    use sqlx::postgres::PgPoolOptions;
    use tower::ServiceExt;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    use super::{healthz, HealthzState};

    /// The database check fails fast against a port nothing listens on; only graph-node's is read.
    async fn graph_node_check(max_response_body_size: usize) -> Value {
        let graph_node = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/status"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": {"__typename": "Query"}})),
            )
            .mount(&graph_node)
            .await;
        let state = HealthzState {
            db: PgPoolOptions::new()
                .acquire_timeout(Duration::from_millis(100))
                .connect_lazy("postgres://postgres@127.0.0.1:1/none")
                .unwrap(),
            http_client: reqwest::Client::new(),
            graph_node_status_url: format!("{}/status", graph_node.uri()).parse().unwrap(),
            max_response_body_size,
        };
        let app = Router::new().route("/healthz", get(healthz).with_state(state));

        let request = Request::builder()
            .uri("/healthz")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        body["checks"]["graph_node"].clone()
    }

    #[tokio::test]
    async fn graph_node_reply_under_the_limit_is_healthy() {
        let check = graph_node_check(1024).await;

        assert_eq!(check["status"], "healthy", "{check}");
    }

    #[tokio::test]
    async fn graph_node_reply_over_the_limit_is_unhealthy() {
        let check = graph_node_check(10).await;

        assert_eq!(check["status"], "unhealthy", "{check}");
        assert!(
            check["error"].as_str().unwrap().contains("10 bytes"),
            "{check}"
        );
    }
}
