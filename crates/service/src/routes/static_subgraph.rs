// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use axum::{body::Bytes, extract::State, response::IntoResponse};
use indexer_monitor::{SubgraphClient, SubgraphQueryError};
use reqwest::StatusCode;

use super::reply::{read_reply_text, ReplyError};
use crate::error::StatusCodeExt;

pub async fn static_subgraph_request_handler(
    State((subgraph_client, max_response_body_size)): State<(&'static SubgraphClient, usize)>,
    body: Bytes,
) -> Result<impl IntoResponse, StaticSubgraphError> {
    let response = subgraph_client.query_raw(body).await?;
    let status = response.status();
    let headers = response.headers().to_owned();
    let body = read_reply_text(response, max_response_body_size)
        .await
        .inspect_err(|e| {
            tracing::warn!(error = %e, "Failed to read response body");
        })?;

    Ok((status, headers, body))
}

#[derive(Debug, thiserror::Error)]
pub enum StaticSubgraphError {
    #[error("Failed to query subgraph")]
    SubgraphQuery(#[from] SubgraphQueryError),

    #[error("Failed to parse subgraph response")]
    ResponseParse(#[from] ReplyError),
}

impl StatusCodeExt for StaticSubgraphError {
    fn status_code(&self) -> StatusCode {
        match self {
            StaticSubgraphError::SubgraphQuery(_) => StatusCode::SERVICE_UNAVAILABLE,
            StaticSubgraphError::ResponseParse(_) => StatusCode::BAD_GATEWAY,
        }
    }
}

crate::impl_service_error_response!(StaticSubgraphError, "StaticSubgraphError");

#[cfg(test)]
mod tests {
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
        routing::post,
        Router,
    };
    use indexer_monitor::{DeploymentDetails, SubgraphClient};
    use tower::ServiceExt;
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    use super::static_subgraph_request_handler;

    async fn subgraph_replying(reply: &str) -> MockServer {
        let subgraph = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(reply, "application/json"))
            .mount(&subgraph)
            .await;
        subgraph
    }

    async fn network_route(subgraph: &MockServer, max_response_body_size: usize) -> Router {
        let client: &'static SubgraphClient = Box::leak(Box::new(
            SubgraphClient::new(
                reqwest::Client::new(),
                None,
                DeploymentDetails::for_query_url(&subgraph.uri()).unwrap(),
            )
            .await,
        ));
        Router::new().route(
            "/network",
            post(static_subgraph_request_handler).with_state((client, max_response_body_size)),
        )
    }

    async fn send_query(app: Router) -> (StatusCode, String) {
        let request = Request::builder()
            .method("POST")
            .uri("/network")
            .body(Body::from(r#"{"query":"{ graphNetwork(id: 1) { id } }"}"#))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn reply_at_the_limit_is_passed_on_unchanged() {
        let reply = r#"{"data":{"graphNetwork":{"id":"1"}}}"#;
        let subgraph = subgraph_replying(reply).await;
        let app = network_route(&subgraph, reply.len()).await;

        let (status, body) = send_query(app).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, reply);
    }

    #[tokio::test]
    async fn reply_over_the_limit_is_refused() {
        let subgraph = subgraph_replying(r#"{"data":{"graphNetwork":{"id":"1"}}}"#).await;
        let app = network_route(&subgraph, 10).await;

        let (status, _) = send_query(app).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }
}
