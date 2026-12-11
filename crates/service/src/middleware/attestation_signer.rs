// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::collections::HashMap;

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use indexer_attestation::AttestationSigner;
use thegraph_core::{alloy::primitives::Address, AllocationId, DeploymentId};
use tokio::sync::watch;

#[derive(Clone)]
pub struct AttestationState {
    pub attestation_signers: watch::Receiver<HashMap<Address, AttestationSigner>>,
}

/// Injects the attestation signer, using the AllocationId and DeploymentId extensions.
/// Injects none when the allocation is on another deployment than the one queried.
pub async fn signer_middleware(
    State(state): State<AttestationState>,
    mut request: Request,
    next: Next,
) -> Response {
    let queried_deployment = request.extensions().get::<DeploymentId>().copied();
    if let Some(allocation_id) = request.extensions().get::<AllocationId>() {
        let allocation_id = *allocation_id;
        let allocation_address = allocation_id.into_inner();
        let signer = state
            .attestation_signers
            .borrow()
            .get(&allocation_address)
            .cloned();
        match signer {
            Some(signer) if Some(*signer.deployment()) == queried_deployment => {
                request.extensions_mut().insert(signer);
            }
            Some(signer) => {
                tracing::warn!(
                    %allocation_id,
                    allocation_deployment = %signer.deployment(),
                    queried_deployment = ?queried_deployment,
                    "Not attesting: the allocation is not on the queried deployment",
                );
            }
            None => {
                // Just log this case which is silently passed through next middleware
                tracing::warn!(%allocation_id, "No attestation signer found for allocation",);
            }
        }
    }

    next.run(request).await
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request, middleware::from_fn_with_state, routing::get, Router};
    use indexer_attestation::AttestationSigner;
    use indexer_monitor::attestation_signers;
    use reqwest::StatusCode;
    use test_assets::{
        DISPUTE_MANAGER_ADDRESS, INDEXER_ALLOCATIONS, INDEXER_MNEMONIC, NETWORK_SUBGRAPH_DEPLOYMENT,
    };
    use thegraph_core::AllocationId;
    use tokio::sync::{mpsc::channel, watch};
    use tower::Service;

    use crate::middleware::{signer_middleware, AttestationState};

    #[tokio::test]
    async fn test_attestation_signer_middleware() {
        let allocations = (*INDEXER_ALLOCATIONS).clone();

        let allocation = **allocations.keys().collect::<Vec<_>>().first().unwrap();
        let deployment = allocations[&allocation].subgraph_deployment.id;
        assert_ne!(deployment, NETWORK_SUBGRAPH_DEPLOYMENT);

        let (_, allocations_rx) = watch::channel(allocations);
        let (_, dispute_manager_rx) = watch::channel(DISPUTE_MANAGER_ADDRESS);
        let attestation_signers = attestation_signers(
            allocations_rx,
            vec![INDEXER_MNEMONIC.clone()],
            1,
            dispute_manager_rx,
        );

        let expected_signer = attestation_signers
            .borrow()
            .get(&allocation)
            .unwrap()
            .clone();

        let state = AttestationState {
            attestation_signers,
        };

        let middleware = from_fn_with_state(state, signer_middleware);

        let (tx, mut rx) = channel(1);

        let handle = move |request: Request<Body>| async move {
            tx.send(request).await.unwrap();
            Body::empty()
        };

        let mut app = Router::new().route("/", get(handle)).layer(middleware);

        // with allocation
        let res = app
            .call(
                Request::builder()
                    .uri("/")
                    .extension(AllocationId::from(allocation))
                    .extension(deployment)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let req = rx.recv().await.unwrap();
        let signer = req.extensions().get::<AttestationSigner>().unwrap();
        assert_eq!(*signer, expected_signer);

        // with an allocation on another deployment than the one queried
        let res = app
            .call(
                Request::builder()
                    .uri("/")
                    .extension(AllocationId::from(allocation))
                    .extension(NETWORK_SUBGRAPH_DEPLOYMENT)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let req = rx.recv().await.unwrap();
        assert!(req.extensions().get::<AttestationSigner>().is_none());

        // without allocation
        let res = app
            .call(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);

        let req = rx.recv().await.unwrap();
        assert!(req.extensions().get::<AttestationSigner>().is_none());
    }
}
