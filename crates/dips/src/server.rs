// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! gRPC server for DIPS RCA proposals.
//!
//! This module implements the `IndexerDipsService` gRPC interface that receives
//! RecurringCollectionAgreement (RCA) proposals from the Dipper service.
//!
//! # Request Flow
//!
//! ```text
//! Dipper ──gRPC──> DipsServer::submit_agreement_proposal()
//!                        │
//!                        ├─ Request envelope version (must be 2)  ─┐ answered with
//!                        ├─ Size validation (non-empty, max 10KB) ─┘ InvalidArgument
//!                        │
//!                        ├─ validate_and_create_rca() runs the checks the crate docs list
//!                        │
//!                        └─> Store in pending_rca_proposals table
//!                                    │
//!                                    └─> Return Accept/Reject
//! ```
//!
//! The ordered list of validation steps lives in the crate-level docs. This
//! module only adds the gRPC envelope handling around it.
//!
//! The signer is checked here: the EIP-712 signature recovers the signer's
//! address, which must hold the agreement-manager role or be the agreement's own
//! `payer` holding enough escrow for this indexer. A payer short of that escrow is
//! rejected with `RejectReason::InsufficientEscrow`, and any other address with
//! `RejectReason::SenderNotTrusted`, before the rest of the agreement is validated. The role set is re-read on a
//! timer. If no recent read succeeded, or the latest one failed and the signer is
//! not in the last good copy, the proposal is rejected with
//! `RejectReason::IndexerUnavailable` instead, telling the sender to retry rather
//! than to try another indexer.
//!
//! # Response Behavior
//!
//! Returns `Accept` if the RCA passes all validation and is stored successfully,
//! and `Reject` if a check on the decoded agreement fails. This enables the
//! Dipper to reassign the indexing request to another indexer on rejection.
//!
//! The first 2 steps are the exception. A request whose envelope version is not
//! 2, or whose payload is empty or over 10KB, is answered with a gRPC
//! `InvalidArgument` status rather than a rejection, so the Dipper sees a
//! malformed call rather than an indexer declining the work.
//!
//! A proposal over the overall proposal limit is answered with a gRPC
//! `ResourceExhausted` status, which the Dipper retries, rather than a rejection.
//!
//! # Cancellation
//!
//! Cancellation is handled entirely on-chain via the RecurringCollector contract;
//! there is no gRPC method for it. Dipper calls `cancelIndexingAgreementByPayer`
//! directly and indexer-agents observe `IndexingAgreementCanceled` events through
//! the indexing-payments subgraph.

use std::{collections::BTreeMap, fmt, sync::Arc};

use async_trait::async_trait;
use thegraph_core::alloy::{primitives::Address, sol_types::Eip712Domain};
use tonic::{Request, Response, Status};

use crate::{
    escrow::{EscrowFloor, EscrowSource},
    inflight::{InflightCounter, InflightGuard},
    ipfs::IpfsFetcher,
    price::PriceCalculator,
    proto::indexer::graphprotocol::indexer::dips::{
        indexer_dips_service_server::IndexerDipsService,
        submit_agreement_proposal_response::Outcome, Accepted, RejectReason, Rejected,
        SubmitAgreementProposalRequest, SubmitAgreementProposalResponse,
    },
    store::RcaStore,
    trusted_signers::TrustedSignerSource,
    DipsError,
};

/// Context for DIPS server with all validation dependencies: the trusted-signer
/// source, the proposal store, the IPFS fetcher and the price calculator, which
/// also holds the `supported_networks` list. A network is accepted only if it is
/// in that list AND has a configured price. See the crate-level docs for the
/// order the checks run in.
#[derive(Debug, Clone)]
pub struct DipsServerContext {
    /// RCA store (seconds-based RCA)
    pub rca_store: Arc<dyn RcaStore>,
    /// IPFS client for fetching subgraph manifests
    pub ipfs_fetcher: Arc<dyn IpfsFetcher>,
    /// Price calculator for validating minimum prices
    pub price_calculator: Arc<PriceCalculator>,
    /// Network registry, read only to resolve a chain ID for log context.
    pub registry: Arc<graph_networks_registry::NetworksRegistry>,
    /// Chain IDs for networks the registry doesn't cover, also log context only.
    pub additional_networks: Arc<BTreeMap<String, String>>,
    /// EIP-712 domain for recovering the RCA signer (RecurringCollector).
    pub rca_domain: Eip712Domain,
    /// Authorises the recovered signer against the on-chain agreement-manager role.
    pub trusted_signers: Arc<dyn TrustedSignerSource>,
    /// Max live DIPs agreements (pending or accepted) per rolling 24h window. None disables the cap.
    pub max_new_agreements_per_24h: Option<u64>,
    /// Proposals a second the indexer starts working on, shared by every connection.
    pub proposal_limiter: Arc<ProposalLimiter>,
    /// Escrow under the RecurringCollector, for a payer proposing without the manager role.
    pub escrow_source: Arc<dyn EscrowSource>,
    /// How much of that escrow such a payer must hold.
    pub escrow_floor: EscrowFloor,
}

/// The overall limit on proposals the indexer starts working on. `validate_and_create_rca` only
/// checks it once a proposal is from an admitted sender (an agreement manager, or a payer with
/// enough escrow), addressed to this indexer and still open, so other senders cannot use it up.
pub struct ProposalLimiter(governor::DefaultDirectRateLimiter);

impl ProposalLimiter {
    pub fn new(quota: governor::Quota) -> Self {
        Self(governor::RateLimiter::direct(quota))
    }

    /// Takes 1 proposal's place in the limit, or returns false when none is left.
    pub(crate) fn admit(&self) -> bool {
        self.0.check().is_ok()
    }

    /// A limit no test reaches, for tests about something else.
    #[cfg(test)]
    pub(crate) fn unlimited() -> Arc<Self> {
        Arc::new(Self::new(governor::Quota::per_second(
            std::num::NonZeroU32::MAX,
        )))
    }
}

impl fmt::Debug for ProposalLimiter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProposalLimiter").finish_non_exhaustive()
    }
}

/// DIPS server implementing RCA protocol.
///
/// Validates RecurringCollectionAgreement proposals before storage, in the order
/// the crate-level docs set out, and returns Accept/Reject so the Dipper can
/// reassign the request to another indexer on rejection.
#[derive(Debug)]
pub struct DipsServer {
    pub ctx: Arc<DipsServerContext>,
    pub expected_payee: Address,
    /// Shared counter incremented for every request that enters the handler.
    /// The IPFS client reads it to decide whether to use the full retry
    /// budget or fall back to a single attempt under load.
    pub inflight: InflightCounter,
}

/// Classify a DipsError as the reason for the rejection. The match is exhaustive
/// so any future error variant must be classified here.
fn reject_reason_from_error(err: &DipsError) -> RejectReason {
    match err {
        DipsError::TokensPerSecondTooLow { .. }
        | DipsError::TokensPerEntityPerSecondTooLow { .. } => RejectReason::PriceTooLow,
        DipsError::DeadlineExpired { .. } => RejectReason::DeadlineExpired,
        DipsError::AgreementExpired { .. } => RejectReason::AgreementExpired,
        DipsError::UnsupportedNetwork(_) => RejectReason::UnsupportedNetwork,
        DipsError::SubgraphManifestUnavailable(_) => RejectReason::SubgraphManifestUnavailable,
        DipsError::InvalidSignature(_) => RejectReason::InvalidSignature,
        DipsError::UnexpectedServiceProvider { .. } => RejectReason::UnexpectedServiceProvider,
        DipsError::UnsupportedMetadataVersion(_) => RejectReason::UnsupportedMetadataVersion,
        DipsError::ManifestTooLarge { .. } | DipsError::TooManyLinkedFiles { .. } => {
            RejectReason::ManifestTooLarge
        }
        DipsError::CapacityExceeded { .. } => RejectReason::CapacityExceeded,
        // A re-sent proposal that conflicts or was already rejected: re-reject
        // without re-running the pipeline.
        DipsError::ReplayRejected { .. } | DipsError::ReplayConflict { .. } => {
            RejectReason::ReplayDetected
        }
        // Malformed proposals with no dedicated reason map to the catch-all; the
        // detail carries the specifics.
        DipsError::AbiDecoding(_)
        | DipsError::InvalidSubgraphManifest(_)
        | DipsError::InvalidRca(_) => RejectReason::Unspecified,
        DipsError::SenderNotTrusted { .. } => RejectReason::SenderNotTrusted,
        DipsError::InsufficientEscrow { .. } => RejectReason::InsufficientEscrow,
        // A store failure or an unverifiable role set means a valid proposal the
        // indexer couldn't act on: tell dipper it's transient so it retries.
        DipsError::TrustVerificationUnavailable(_) | DipsError::UnknownError(_) => {
            RejectReason::IndexerUnavailable
        }
        // The handler answers this with a status instead, which the sender also retries.
        DipsError::ProposalLimitReached => RejectReason::IndexerUnavailable,
    }
}

/// Human-readable detail sent to the caller. A store failure wraps a raw database
/// error that could leak schema internals, so it gets a generic message instead.
fn reject_detail_from_error(err: &DipsError) -> String {
    match err {
        DipsError::UnknownError(_) => "internal error while storing the proposal".to_string(),
        other => other.to_string(),
    }
}

/// Rejections any caller can cause, before the signer is known to be trusted. They are logged at
/// debug so a flood does not flood the logs, and still counted. A trusted sender's malformed terms
/// also give `AbiDecoding`, but its outer decode is the same error.
fn rejection_any_caller_can_cause(err: &DipsError) -> bool {
    matches!(
        err,
        DipsError::SenderNotTrusted { .. }
            | DipsError::InsufficientEscrow { .. }
            | DipsError::InvalidSignature(_)
            | DipsError::AbiDecoding(_)
    )
}

/// Coarse `outcome` label for the proposal metric: an untrusted signer, a
/// transient failure the sender should retry, or some other validation rejection.
fn outcome_label(err: &DipsError) -> &'static str {
    match err {
        DipsError::SenderNotTrusted { .. } | DipsError::InsufficientEscrow { .. } => "untrusted",
        DipsError::TrustVerificationUnavailable(_) | DipsError::UnknownError(_) => "transient",
        _ => "rejected",
    }
}

#[async_trait]
impl IndexerDipsService for DipsServer {
    /// Submit an RCA proposal.
    ///
    /// Runs the checks listed in the crate-level docs, in that order, starting
    /// with the request envelope and the trusted-signer check.
    ///
    /// On-chain offer existence is NOT checked: the offer doesn't exist yet
    /// at proposal time. The contract enforces it at `acceptIndexingAgreement`.
    async fn submit_agreement_proposal(
        &self,
        request: Request<SubmitAgreementProposalRequest>,
    ) -> Result<Response<SubmitAgreementProposalResponse>, Status> {
        let _guard = InflightGuard::new(self.inflight.clone());

        let SubmitAgreementProposalRequest {
            version,
            signed_rca,
        } = request.into_inner();

        // Only accept version 2
        if version != 2 {
            return Err(Status::invalid_argument(format!(
                "Unsupported version {}. Only version 2 (RecurringCollectionAgreement) is supported.",
                version
            )));
        }

        // Basic sanity checks
        if signed_rca.is_empty() {
            return Err(Status::invalid_argument("signed_rca cannot be empty"));
        }

        if signed_rca.len() > 10_000 {
            return Err(Status::invalid_argument(
                "signed_rca exceeds maximum size of 10KB",
            ));
        }

        // Validate and store RCA
        let deployment_id = crate::try_extract_deployment_id(&signed_rca);
        match crate::validate_and_create_rca(self.ctx.clone(), &self.expected_payee, signed_rca)
            .await
        {
            Ok(agreement_id) => {
                crate::metrics::PROPOSAL_OUTCOMES
                    .with_label_values(&["accepted"])
                    .inc();
                tracing::info!(
                    %agreement_id,
                    deployment_id = deployment_id.as_deref().unwrap_or("unknown"),
                    "RCA accepted"
                );
                Ok(Response::new(SubmitAgreementProposalResponse {
                    outcome: Some(Outcome::Accepted(Accepted {})),
                }))
            }
            Err(DipsError::ProposalLimitReached) => {
                // A status rather than a rejection, so the sender retries. Expected under load,
                // so counted rather than logged as a warning.
                crate::metrics::DIPS_REQUESTS_REFUSED
                    .with_label_values(&["global"])
                    .inc();
                tracing::debug!("DIPs proposal refused at the overall proposal limit");
                Err(Status::resource_exhausted(
                    DipsError::ProposalLimitReached.to_string(),
                ))
            }
            Err(e) => {
                let reject_reason = reject_reason_from_error(&e);
                crate::metrics::PROPOSAL_OUTCOMES
                    .with_label_values(&[outcome_label(&e)])
                    .inc();
                let deployment_id = deployment_id.as_deref().unwrap_or("unknown");
                if rejection_any_caller_can_cause(&e) {
                    tracing::debug!(error = %e, reason = ?reject_reason, deployment_id, "RCA proposal rejected");
                } else {
                    tracing::info!(error = %e, reason = ?reject_reason, deployment_id, "RCA proposal rejected");
                }
                Ok(Response::new(SubmitAgreementProposalResponse {
                    outcome: Some(Outcome::Rejected(Rejected {
                        reason: reject_reason.into(),
                        detail: reject_detail_from_error(&e),
                    })),
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::{ipfs::MockIpfsFetcher, price::PriceCalculator, store::InMemoryRcaStore};

    fn empty_counter() -> InflightCounter {
        Arc::new(AtomicUsize::new(0))
    }

    impl DipsServerContext {
        pub fn for_testing() -> Arc<Self> {
            use std::collections::{BTreeMap, HashSet};

            use thegraph_core::alloy::primitives::U256;

            use crate::{
                escrow::{EscrowFloor, StaticEscrow},
                trusted_signers::StaticTrustedSigners,
            };

            Arc::new(Self {
                rca_store: Arc::new(InMemoryRcaStore::default()),
                ipfs_fetcher: Arc::new(MockIpfsFetcher::default()),
                price_calculator: Arc::new(PriceCalculator::new(
                    HashSet::from(["mainnet".to_string()]),
                    BTreeMap::from([("mainnet".to_string(), U256::from(200))]),
                    U256::from(100),
                )),
                registry: Arc::new(crate::registry::test_registry()),
                additional_networks: Arc::new(BTreeMap::new()),
                rca_domain: crate::rca_eip712_domain(1337, Address::repeat_byte(0xCC)),
                trusted_signers: Arc::new(StaticTrustedSigners::default()),
                max_new_agreements_per_24h: None,
                proposal_limiter: ProposalLimiter::unlimited(),
                escrow_source: Arc::new(StaticEscrow::default()),
                escrow_floor: EscrowFloor::NONE,
            })
        }
    }

    #[tokio::test]
    async fn test_empty_rejected() {
        // Arrange
        let ctx = DipsServerContext::for_testing();
        let server = DipsServer {
            ctx,
            expected_payee: Address::ZERO,
            inflight: empty_counter(),
        };
        let request = Request::new(SubmitAgreementProposalRequest {
            version: 2,
            signed_rca: vec![],
        });

        // Act
        let err = server.submit_agreement_proposal(request).await.unwrap_err();

        // Assert
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("cannot be empty"));
    }

    #[tokio::test]
    async fn test_oversized_rejected() {
        // Arrange
        let ctx = DipsServerContext::for_testing();
        let server = DipsServer {
            ctx,
            expected_payee: Address::ZERO,
            inflight: empty_counter(),
        };
        let large_payload = vec![0u8; 10_001];
        let request = Request::new(SubmitAgreementProposalRequest {
            version: 2,
            signed_rca: large_payload,
        });

        // Act
        let err = server.submit_agreement_proposal(request).await.unwrap_err();

        // Assert
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("exceeds maximum size"));
    }

    #[tokio::test]
    async fn test_unsupported_version_rejected() {
        // Arrange
        let ctx = DipsServerContext::for_testing();
        let server = DipsServer {
            ctx,
            expected_payee: Address::ZERO,
            inflight: empty_counter(),
        };
        let request = Request::new(SubmitAgreementProposalRequest {
            version: 1,
            signed_rca: vec![1, 2, 3],
        });

        // Act
        let err = server.submit_agreement_proposal(request).await.unwrap_err();

        // Assert
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert!(err.message().contains("Unsupported version"));
        assert!(err.message().contains("version 2"));
    }

    // =========================================================================
    // Tests for reject_reason_from_error
    // =========================================================================

    #[test]
    fn test_reject_reason_tokens_per_second_too_low() {
        // Arrange
        use thegraph_core::alloy::primitives::U256;
        let err = DipsError::TokensPerSecondTooLow {
            network: "mainnet".to_string(),
            minimum: U256::from(100),
            offered: U256::from(50),
        };

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert
        assert_eq!(reason, RejectReason::PriceTooLow);
    }

    #[test]
    fn test_reject_reason_tokens_per_entity_per_second_too_low() {
        // Arrange
        use thegraph_core::alloy::primitives::U256;
        let err = DipsError::TokensPerEntityPerSecondTooLow {
            minimum: U256::from(100),
            offered: U256::from(10),
        };

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert
        assert_eq!(reason, RejectReason::PriceTooLow);
    }

    #[test]
    fn test_reject_reason_unsupported_network() {
        // Arrange
        let err = DipsError::UnsupportedNetwork("unknown-network".to_string());

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert
        assert_eq!(reason, RejectReason::UnsupportedNetwork);
    }

    #[test]
    fn test_reject_reason_deadline_expired() {
        // Arrange
        let err = DipsError::DeadlineExpired {
            deadline: 1000,
            now: 2000,
        };

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert
        assert_eq!(reason, RejectReason::DeadlineExpired);
    }

    #[test]
    fn test_reject_reason_agreement_expired() {
        // Arrange
        let err = DipsError::AgreementExpired {
            ends_at: 1000,
            now: 2000,
        };

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert
        assert_eq!(reason, RejectReason::AgreementExpired);
    }

    #[test]
    fn test_reject_reason_subgraph_manifest_unavailable() {
        // Arrange
        let err = DipsError::SubgraphManifestUnavailable("QmTest".to_string());

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert
        assert_eq!(reason, RejectReason::SubgraphManifestUnavailable);
    }

    #[test]
    fn test_reject_reason_invalid_signature() {
        // Arrange
        let err = DipsError::InvalidSignature("bad signature".to_string());

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert
        assert_eq!(reason, RejectReason::InvalidSignature);
    }

    #[test]
    fn test_reject_reason_unexpected_service_provider() {
        // Arrange
        let err = DipsError::UnexpectedServiceProvider {
            expected: Address::repeat_byte(0x01),
            actual: Address::repeat_byte(0x02),
        };

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert
        assert_eq!(reason, RejectReason::UnexpectedServiceProvider);
    }

    #[test]
    fn test_reject_reason_unsupported_metadata_version() {
        // Arrange
        let err = DipsError::UnsupportedMetadataVersion(99);

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert
        assert_eq!(reason, RejectReason::UnsupportedMetadataVersion);
    }

    #[test]
    fn test_reject_reason_malformed_proposals_map_to_unspecified() {
        // Arrange: malformed inputs share the UNSPECIFIED catch-all; detail carries the specifics.
        let abi = DipsError::AbiDecoding("invalid bytes".to_string());
        let manifest = DipsError::InvalidSubgraphManifest("QmTest".to_string());
        let rca = DipsError::InvalidRca("bad rca".to_string());

        // Act + Assert
        assert_eq!(
            super::reject_reason_from_error(&abi),
            RejectReason::Unspecified
        );
        assert_eq!(
            super::reject_reason_from_error(&manifest),
            RejectReason::Unspecified
        );
        assert_eq!(
            super::reject_reason_from_error(&rca),
            RejectReason::Unspecified
        );
    }

    #[test]
    fn test_reject_reason_manifest_too_large() {
        // Arrange
        let err = DipsError::ManifestTooLarge {
            file: "QmTest".to_string(),
            limit_bytes: 25 * 1024 * 1024,
        };

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert
        assert_eq!(reason, RejectReason::ManifestTooLarge);
    }

    #[test]
    fn test_reject_reason_too_many_linked_files() {
        // Arrange
        let err = DipsError::TooManyLinkedFiles {
            deployment_id: "QmTest".to_string(),
            limit: 1_000,
        };

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert
        assert_eq!(reason, RejectReason::ManifestTooLarge);
    }

    #[test]
    fn test_reject_reason_replay_variants_map_to_replay_detected() {
        // Arrange
        use uuid::Uuid;
        let rejected = DipsError::ReplayRejected {
            agreement_id: Uuid::now_v7(),
        };
        let conflict = DipsError::ReplayConflict {
            agreement_id: Uuid::now_v7(),
        };

        // Act + Assert
        assert_eq!(
            super::reject_reason_from_error(&rejected),
            RejectReason::ReplayDetected
        );
        assert_eq!(
            super::reject_reason_from_error(&conflict),
            RejectReason::ReplayDetected
        );
    }

    #[test]
    fn test_reject_reason_capacity_exceeded() {
        // Arrange
        let err = DipsError::CapacityExceeded { limit: 30 };

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert
        assert_eq!(reason, RejectReason::CapacityExceeded);
    }

    #[test]
    fn test_reject_reason_unknown_error_is_transient() {
        // Arrange: a store/database failure surfaces as UnknownError.
        let err = DipsError::UnknownError(anyhow::anyhow!("connection pool timed out"));

        // Act
        let reason = super::reject_reason_from_error(&err);

        // Assert: a valid proposal the indexer can't persist is transient, so the
        // sender should retry rather than treat it as a permanent failure.
        assert_eq!(reason, RejectReason::IndexerUnavailable);
    }

    #[test]
    fn test_reject_reason_sender_not_trusted() {
        let err = DipsError::SenderNotTrusted {
            signer: Address::repeat_byte(0x55),
        };

        assert_eq!(
            super::reject_reason_from_error(&err),
            RejectReason::SenderNotTrusted
        );
    }

    #[test]
    fn test_reject_reason_insufficient_escrow() {
        use thegraph_core::alloy::primitives::U256;

        let err = DipsError::InsufficientEscrow {
            payer: Address::repeat_byte(0x55),
            balance: U256::from(1),
            required: U256::from(2),
        };

        assert_eq!(
            super::reject_reason_from_error(&err),
            RejectReason::InsufficientEscrow
        );
    }

    #[test]
    fn test_reject_reason_trust_unverifiable_is_transient() {
        let err = DipsError::TrustVerificationUnavailable("role subgraph down".to_string());

        assert_eq!(
            super::reject_reason_from_error(&err),
            RejectReason::IndexerUnavailable
        );
    }

    #[test]
    fn test_reject_detail_sanitizes_store_errors() {
        // Arrange: the raw database error mentions schema internals.
        let store_err =
            DipsError::UnknownError(anyhow::anyhow!("relation \"users\" column secret"));
        let decode_err = DipsError::AbiDecoding("offset 7".to_string());

        // Act
        let store_detail = super::reject_detail_from_error(&store_err);
        let decode_detail = super::reject_detail_from_error(&decode_err);

        // Assert: the store error becomes generic while a well-formed validation
        // error keeps its descriptive detail.
        assert_eq!(store_detail, "internal error while storing the proposal");
        assert!(!store_detail.contains("users"));
        assert!(decode_detail.contains("offset 7"));
    }

    #[tokio::test]
    async fn test_reject_response_carries_reason_and_detail() {
        // Arrange: a non-decodable payload reaches validation and fails ABI decode.
        let ctx = DipsServerContext::for_testing();
        let server = DipsServer {
            ctx,
            expected_payee: Address::ZERO,
            inflight: empty_counter(),
        };
        let request = Request::new(SubmitAgreementProposalRequest {
            version: 2,
            signed_rca: vec![1, 2, 3],
        });

        // Act
        let response = server
            .submit_agreement_proposal(request)
            .await
            .unwrap()
            .into_inner();

        // Assert
        let Some(Outcome::Rejected(rejected)) = response.outcome else {
            panic!("expected a rejected outcome");
        };
        assert_eq!(rejected.reason, RejectReason::Unspecified as i32);
        assert!(rejected.detail.contains("ABI decoding"));
    }

    /// Over the overall limit the sender gets `RESOURCE_EXHAUSTED`, which it retries, rather than
    /// a rejection, and the refusal is counted.
    #[tokio::test]
    async fn test_proposal_over_the_overall_limit_gets_resource_exhausted() {
        // Arrange
        use thegraph_core::alloy::primitives::U256;
        let payee = Address::repeat_byte(0x11);
        let server = DipsServer {
            ctx: crate::test::create_test_context_with(crate::test::one_proposal()),
            expected_payee: payee,
            inflight: empty_counter(),
        };
        let proposal = |nonce: u64| {
            let mut rca = crate::test::create_test_rca(
                Address::repeat_byte(0x42),
                payee,
                U256::from(200),
                U256::from(100),
            );
            rca.nonce = U256::from(nonce);
            Request::new(SubmitAgreementProposalRequest {
                version: 2,
                signed_rca: crate::test::rca_to_wire_bytes(rca),
            })
        };
        let refused = crate::metrics::DIPS_REQUESTS_REFUSED.with_label_values(&["global"]);
        let counted_before = refused.get();

        // Act
        let first = server.submit_agreement_proposal(proposal(1)).await;
        let second = server.submit_agreement_proposal(proposal(2)).await;

        // Assert
        let outcome = first.unwrap().into_inner().outcome;
        assert!(
            matches!(outcome, Some(Outcome::Accepted(_))),
            "got: {outcome:?}"
        );
        assert_eq!(second.unwrap_err().code(), tonic::Code::ResourceExhausted);
        assert_eq!(refused.get() - counted_before, 1);
    }

    /// Only rejections any caller can cause are logged quietly. Those from a trusted sender's
    /// proposal stay at info, where an operator sees why work was turned down.
    #[test]
    fn test_rejections_any_caller_can_cause_are_logged_quietly() {
        // Arrange
        let quiet = [
            DipsError::SenderNotTrusted {
                signer: Address::ZERO,
            },
            DipsError::InvalidSignature("bad".into()),
            DipsError::AbiDecoding("bad".into()),
        ];
        let loud = [
            DipsError::UnsupportedNetwork("mainnet".into()),
            DipsError::DeadlineExpired {
                deadline: 1,
                now: 2,
            },
            DipsError::TrustVerificationUnavailable("stale".into()),
        ];

        // Act & Assert
        for err in &quiet {
            assert!(rejection_any_caller_can_cause(err), "{err} should be quiet");
        }
        for err in &loud {
            assert!(
                !rejection_any_caller_can_cause(err),
                "{err} should stay at info"
            );
        }
    }

    #[test]
    fn test_reject_reason_wire_names_round_trip() {
        let cases = [
            (RejectReason::Unspecified, "REJECT_REASON_UNSPECIFIED"),
            (RejectReason::PriceTooLow, "REJECT_REASON_PRICE_TOO_LOW"),
            (
                RejectReason::DeadlineExpired,
                "REJECT_REASON_DEADLINE_EXPIRED",
            ),
            (
                RejectReason::UnsupportedNetwork,
                "REJECT_REASON_UNSUPPORTED_NETWORK",
            ),
            (
                RejectReason::SubgraphManifestUnavailable,
                "REJECT_REASON_SUBGRAPH_MANIFEST_UNAVAILABLE",
            ),
            (
                RejectReason::UnexpectedServiceProvider,
                "REJECT_REASON_UNEXPECTED_SERVICE_PROVIDER",
            ),
            (
                RejectReason::AgreementExpired,
                "REJECT_REASON_AGREEMENT_EXPIRED",
            ),
            (
                RejectReason::UnsupportedMetadataVersion,
                "REJECT_REASON_UNSUPPORTED_METADATA_VERSION",
            ),
            (
                RejectReason::InvalidSignature,
                "REJECT_REASON_INVALID_SIGNATURE",
            ),
            (
                RejectReason::SenderNotTrusted,
                "REJECT_REASON_SENDER_NOT_TRUSTED",
            ),
            (
                RejectReason::CapacityExceeded,
                "REJECT_REASON_CAPACITY_EXCEEDED",
            ),
            (
                RejectReason::ManifestTooLarge,
                "REJECT_REASON_MANIFEST_TOO_LARGE",
            ),
            (
                RejectReason::ReplayDetected,
                "REJECT_REASON_REPLAY_DETECTED",
            ),
            (
                RejectReason::InsufficientEscrow,
                "REJECT_REASON_INSUFFICIENT_ESCROW",
            ),
            (
                RejectReason::IndexerUnavailable,
                "REJECT_REASON_INDEXER_UNAVAILABLE",
            ),
        ];
        for (variant, name) in cases {
            assert_eq!(variant.as_str_name(), name);
            assert_eq!(RejectReason::from_str_name(name), Some(variant));
        }
    }
}
