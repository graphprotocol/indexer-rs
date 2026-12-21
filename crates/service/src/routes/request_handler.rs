// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use axum::{
    extract::{Path, State},
    http::{HeaderValue, Response},
    response::IntoResponse,
};
use reqwest::header::CONTENT_TYPE;
use thegraph_core::DeploymentId;

use crate::{error::SubgraphServiceError, middleware::AttestationInput, service::GraphNodeState};

const GRAPH_ATTESTABLE: &str = "graph-attestable";
const GRAPH_INDEXED: &str = "graph-indexed";

/// Forwards a paid query to graph-node and returns its reply, refusing one over the size limit.
/// The reply goes out as 200 OK whatever graph-node's status, since the gateway expects 200 with
/// the body wrapped by the attestation middleware; `static_subgraph_request_handler` keeps it.
pub async fn request_handler(
    Path(deployment): Path<DeploymentId>,
    State((state, max_response_body_size)): State<(GraphNodeState, usize)>,
    req: String,
) -> Result<impl IntoResponse, SubgraphServiceError> {
    tracing::trace!(deployment = %deployment, "Handling request for deployment");

    let deployment_url = state
        .graph_node_query_base_url
        .join(&format!("subgraphs/id/{deployment}"))
        .map_err(|_| SubgraphServiceError::InvalidDeployment(deployment))?;

    let response = state
        .graph_node_client
        .post(deployment_url)
        .body(req.clone())
        .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
        .send()
        .await
        .map_err(SubgraphServiceError::QueryForwardingError)?;

    let attestable = response
        .headers()
        .get(GRAPH_ATTESTABLE)
        .is_some_and(|value| value.to_str().map(|value| value == "true").unwrap_or(false));

    let graph_indexed = response.headers().get(GRAPH_INDEXED).cloned();
    let body = read_reply(response, max_response_body_size).await?;
    let attestation_input = if attestable {
        AttestationInput::Attestable { req }
    } else {
        AttestationInput::NotAttestable
    };

    let mut response = Response::new(body);
    response.extensions_mut().insert(attestation_input);

    if let Some(graph_indexed) = graph_indexed {
        response.headers_mut().append(GRAPH_INDEXED, graph_indexed);
    }

    Ok(response)
}

async fn read_reply(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<String, SubgraphServiceError> {
    let expected_length = response.content_length().unwrap_or(0);
    if expected_length > limit as u64 {
        return Err(SubgraphServiceError::ResponseTooLarge(limit));
    }
    let mut body = Vec::with_capacity(expected_length as usize);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(SubgraphServiceError::QueryForwardingError)?
    {
        if body.len() + chunk.len() > limit {
            return Err(SubgraphServiceError::ResponseTooLarge(limit));
        }
        body.extend_from_slice(&chunk);
    }
    // Invalid UTF-8 is replaced rather than refused, as reqwest's `text()` did before.
    Ok(String::from_utf8(body)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()))
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{to_bytes, Body, Bytes},
        http::{Request, StatusCode},
        routing::post,
        Router,
    };
    use reqwest::Url;
    use test_assets::NETWORK_SUBGRAPH_DEPLOYMENT;
    use tower::ServiceExt;
    use wiremock::{
        matchers::{method, path},
        Mock, MockServer, ResponseTemplate,
    };

    use super::request_handler;
    use crate::service::GraphNodeState;

    const QUERY: &str = r#"{"query":"{ _meta { block { number } } }"}"#;

    fn paid_query_router(graph_node_url: Url, max_response_body_size: usize) -> Router {
        let state = GraphNodeState {
            graph_node_client: reqwest::Client::new(),
            graph_node_status_url: graph_node_url.join("/status").unwrap(),
            graph_node_query_base_url: graph_node_url,
        };
        Router::new()
            .route("/subgraphs/id/{id}", post(request_handler))
            .with_state((state, max_response_body_size))
    }

    async fn graph_node_replying(reply: &str) -> MockServer {
        let graph_node = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/subgraphs/id/{NETWORK_SUBGRAPH_DEPLOYMENT}")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(reply, "application/json"))
            .mount(&graph_node)
            .await;
        graph_node
    }

    async fn send_query(app: Router) -> (StatusCode, String) {
        let request = Request::builder()
            .method("POST")
            .uri(format!("/subgraphs/id/{NETWORK_SUBGRAPH_DEPLOYMENT}"))
            .body(Body::from(QUERY))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn reply_at_the_limit_is_passed_on_unchanged() {
        let reply = r#"{"data":{"_meta":{"block":{"number":1}}}}"#;
        let graph_node = graph_node_replying(reply).await;
        let app = paid_query_router(graph_node.uri().parse().unwrap(), reply.len());

        let (status, body) = send_query(app).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, reply);
    }

    #[tokio::test]
    async fn reply_over_the_limit_is_refused() {
        let graph_node = graph_node_replying(&"x".repeat(100)).await;
        let app = paid_query_router(graph_node.uri().parse().unwrap(), 10);

        let (status, body) = send_query(app).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(body.contains("10 bytes"), "{body}");
    }

    /// A reply sent in chunks gives no length up front, so the limit must hold while reading.
    #[tokio::test]
    async fn chunked_reply_over_the_limit_is_refused() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let graph_node = Router::new().route(
            "/subgraphs/id/{id}",
            post(|| async {
                let chunks = (0..10).map(|_| Ok::<_, std::io::Error>(Bytes::from("x".repeat(10))));
                Body::from_stream(futures::stream::iter(chunks))
            }),
        );
        tokio::spawn(async move { axum::serve(listener, graph_node).await.unwrap() });
        let app = paid_query_router(format!("http://{address}").parse().unwrap(), 10);

        let (status, body) = send_query(app).await;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(body.contains("10 bytes"), "{body}");
    }
}
