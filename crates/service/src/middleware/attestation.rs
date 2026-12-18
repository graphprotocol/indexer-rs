// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::string::FromUtf8Error;

use axum::{
    body::to_bytes,
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use indexer_attestation::AttestationSigner;
use reqwest::StatusCode;
use serde::Serialize;
use thegraph_core::attestation::Attestation;

use crate::error::StatusCodeExt;

#[derive(Clone)]
pub enum AttestationInput {
    Attestable { req: String },
    NotAttestable,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub struct IndexerResponsePayload {
    #[serde(rename = "graphQLResponse")]
    graphql_response: String,
    attestation: Option<Attestation>,
}

/// Wraps the handler's reply in `IndexerResponsePayload`, with an attestation when the reply is
/// attestable and a signer is set. The status is always 200 OK, since the gateway reads the
/// attestation only from a successful response; GraphQL errors travel in `graphQLResponse`.
pub async fn attestation_middleware(
    State(max_response_body_size): State<usize>,
    request: Request,
    next: Next,
) -> Result<Response, AttestationError> {
    let signer = request.extensions().get::<AttestationSigner>().cloned();

    let (parts, graphql_response) = next.run(request).await.into_parts();
    let attestation_response = parts.extensions.get::<AttestationInput>();
    let bytes = to_bytes(graphql_response, max_response_body_size).await?;
    let res = String::from_utf8(bytes.into())?;

    let attestation = match (signer, attestation_response) {
        (Some(signer), Some(AttestationInput::Attestable { req })) => {
            Some(signer.create_attestation(req, &res))
        }
        (None, Some(AttestationInput::Attestable { .. })) => {
            // keep this branch separated just to log the missing signer condition
            tracing::warn!("Attestation requested but no signer found");
            None
        }
        _ => None,
    };

    let response = serde_json::to_string(&IndexerResponsePayload {
        graphql_response: res,
        attestation,
    })?;

    let mut response = Response::new(response.into());
    *response.headers_mut() = parts.headers;
    Ok(response)
}

#[derive(thiserror::Error, Debug)]
pub enum AttestationError {
    #[error("There was an AxumError: {0}")]
    Axum(#[from] axum::Error),

    #[error("There was an error converting the response to UTF-8 string: {0}")]
    FromUtf8(#[from] FromUtf8Error),

    #[error("there was an error while serializing the response: {0}")]
    Serialization(#[from] serde_json::Error),
}

impl StatusCodeExt for AttestationError {
    fn status_code(&self) -> StatusCode {
        match self {
            AttestationError::Axum(_)
            | AttestationError::FromUtf8(_)
            | AttestationError::Serialization(_) => StatusCode::BAD_GATEWAY,
        }
    }
}

crate::impl_service_error_response!(AttestationError, "AttestationError");

#[cfg(test)]
mod attestation_tests {
    use axum::{
        body::{to_bytes, Body},
        http::{Request, Response},
        middleware::from_fn_with_state,
        routing::{get, MethodRouter},
        Router,
    };
    use indexer_allocation::Allocation;
    use indexer_attestation::AttestationSigner;
    use reqwest::StatusCode;
    use test_assets::{INDEXER_ALLOCATIONS, INDEXER_MNEMONIC};
    use thegraph_core::alloy::primitives::Address;
    use tower::ServiceExt;

    use crate::middleware::{
        attestation::IndexerResponsePayload, attestation_middleware, AttestationInput,
    };

    const REQUEST: &str = "request";
    const RESPONSE: &str = "response";
    const MAX_RESPONSE_BODY_SIZE: usize = 1024;

    fn app_with_limit(route: MethodRouter, max_response_body_size: usize) -> Router {
        Router::new().route("/", route).layer(from_fn_with_state(
            max_response_body_size,
            attestation_middleware,
        ))
    }

    fn allocation_signer() -> (Allocation, AttestationSigner) {
        let allocation = INDEXER_ALLOCATIONS
            .values()
            .collect::<Vec<_>>()
            .pop()
            .unwrap()
            .clone();
        let signer =
            AttestationSigner::new(&INDEXER_MNEMONIC.to_string(), &allocation, 1, Address::ZERO)
                .unwrap();
        (allocation, signer)
    }

    async fn payload_from_response(res: Response<Body>) -> IndexerResponsePayload {
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();

        serde_json::from_slice(&bytes).unwrap()
    }

    async fn send_request(app: Router, signer: Option<AttestationSigner>) -> Response<Body> {
        let mut request = Request::builder().uri("/");

        if let Some(signer) = signer {
            request = request.extension(signer);
        }

        app.oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn test_create_attestation() {
        let (allocation, signer) = allocation_signer();

        let handle = move |_: Request<Body>| async move {
            let mut res = Response::new(RESPONSE.to_string());
            res.extensions_mut().insert(AttestationInput::Attestable {
                req: REQUEST.to_string(),
            });
            res
        };

        let app = app_with_limit(get(handle), MAX_RESPONSE_BODY_SIZE);

        // with signer
        let res = send_request(app, Some(signer.clone())).await;
        assert_eq!(res.status(), StatusCode::OK);

        let response = payload_from_response(res).await;
        assert_eq!(response.graphql_response, RESPONSE.to_string());

        let attestation = response.attestation.unwrap();
        assert!(signer
            .verify(&attestation, REQUEST, RESPONSE, &allocation.id)
            .is_ok());
    }

    #[tokio::test]
    async fn test_non_assignable() {
        let (_, signer) = allocation_signer();
        let handle = move |_: Request<Body>| async move { Response::new(RESPONSE.to_string()) };

        let app = app_with_limit(get(handle), MAX_RESPONSE_BODY_SIZE);

        let res = send_request(app, Some(signer.clone())).await;
        assert_eq!(res.status(), StatusCode::OK);

        let response = payload_from_response(res).await;
        assert_eq!(response.graphql_response, RESPONSE.to_string());
        assert!(response.attestation.is_none());
    }

    #[tokio::test]
    async fn test_no_signer() {
        let handle = move |_: Request<Body>| async move {
            Response::new(RESPONSE.to_string());
        };

        let app = app_with_limit(get(handle), MAX_RESPONSE_BODY_SIZE);

        let res = send_request(app, None).await;
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_reply_over_the_limit_is_refused() {
        let (_, signer) = allocation_signer();
        let handle = move |_: Request<Body>| async move { Response::new(RESPONSE.to_string()) };

        let app = app_with_limit(get(handle), RESPONSE.len() - 1);

        let res = send_request(app, Some(signer)).await;
        assert_eq!(res.status(), StatusCode::BAD_GATEWAY);
    }
}
