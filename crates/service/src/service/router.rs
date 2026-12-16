// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::{sync::Arc, time::Duration};

use async_graphql_axum::GraphQL;
use axum::{
    extract::{DefaultBodyLimit, MatchedPath},
    http::Request,
    middleware::{from_fn, from_fn_with_state},
    routing::{get, post, post_service},
    Json, Router,
};
use graph_tally_core::{manager::Manager, receipt::checks::CheckList};
use indexer_config::{
    BlockchainConfig, GraphNodeConfig, IndexerConfig, NetworkSubgraphConfig, ServiceConfig,
    ServiceTapConfig,
};
use indexer_monitor::{
    attestation_signers, deployment_to_allocation, dispute_manager, indexer_allocations,
    AllocationWatcher, DisputeManagerWatcher, EscrowAccountsWatcher, SubgraphClient,
};
use reqwest::Method;
use thegraph_core::alloy::sol_types::Eip712Domain;
use tower::ServiceBuilder;
use tower_governor::key_extractor::SmartIpKeyExtractor;
use tower_http::{
    auth::AsyncRequireAuthorizationLayer,
    cors::{self, CorsLayer},
    limit::RequestBodyLimitLayer,
    trace::TraceLayer,
    validate_request::ValidateRequestHeaderLayer,
};

use super::{rate_limit::per_ip_rate_limit, release::IndexerServiceRelease, GraphNodeState};
use crate::{
    constants::{
        DEFAULT_ROUTE_PATH, DISPUTE_MANAGER_POLL_INTERVAL, MISC_RATE_LIMIT_BURST_SIZE,
        MISC_RATE_LIMIT_REPLENISH_INTERVAL, STATIC_SUBGRAPH_RATE_LIMIT_BURST_SIZE,
        STATIC_SUBGRAPH_RATE_LIMIT_REPLENISH_INTERVAL,
    },
    metrics::{FAILED_RECEIPT, HANDLER_HISTOGRAM},
    middleware::{
        allocation_middleware, attestation_middleware,
        auth::{self, Bearer, OrExt},
        context_middleware, deployment_middleware, labels_middleware, receipt_middleware,
        sender_middleware, signer_middleware, AllocationState, AttestationState,
        PrometheusMetricsMiddlewareLayer, SenderState, TapContextState,
    },
    routes::{
        self, dips_info, health, healthz, request_handler, static_subgraph_request_handler,
        DipsInfoState, HealthzState,
    },
    tap::{IndexerTapContext, TapChecksConfig},
    wallet::public_key,
};

#[derive(bon::Builder)]
pub struct ServiceRouter {
    // database
    database: sqlx::PgPool,
    // tap domain v2
    domain_separator_v2: Eip712Domain,

    // graphnode client
    http_client: reqwest::Client,
    // release info
    release: Option<IndexerServiceRelease>,

    // configuration
    graph_node: GraphNodeConfig,
    indexer: IndexerConfig,
    service: ServiceConfig,
    blockchain: BlockchainConfig,
    timestamp_buffer_secs: Duration,
    // V2 escrow accounts watcher (required, sourced from network subgraph)
    escrow_accounts_v2: EscrowAccountsWatcher,

    // provide network subgraph or allocations + dispute manager
    #[builder(with = |subgraph: &'static SubgraphClient,
        config: NetworkSubgraphConfig|
        (subgraph, config))]
    network_subgraph: Option<(&'static SubgraphClient, NetworkSubgraphConfig)>,
    allocations: Option<AllocationWatcher>,
    dispute_manager: Option<DisputeManagerWatcher>,

    // optional DIPS info for /dips/info endpoint; changes to Failed if the DIPs server stops
    dips_info: Option<tokio::sync::watch::Receiver<DipsInfoState>>,
}

impl ServiceRouter {
    pub async fn create_router(self) -> anyhow::Result<Router> {
        let indexer_address = self.indexer.indexer_address;
        let operator_mnemonics = self.indexer.get_operator_mnemonics();
        tracing::info!(
            mnemonic_count = operator_mnemonics.len(),
            "Loaded operator mnemonics for attestation signing"
        );
        #[allow(deprecated)]
        let ServiceConfig {
            serve_network_subgraph,
            serve_escrow_subgraph: _, // Deprecated and ignored
            serve_auth_token,
            url_prefix,
            tap: ServiceTapConfig {
                max_receipt_value_grt,
            },
            free_query_auth_token,
            max_cost_model_batch_size,
            max_request_body_size,
            max_status_request_body_size,
            ..
        } = self.service;

        // COST
        let cost_schema =
            routes::cost::build_schema(self.database.clone(), max_cost_model_batch_size).await;

        // STATUS
        let post_status = post(routes::status);

        // Monitor the indexer's own allocations
        // if not provided, create monitor from subgraph
        let allocations = match (self.allocations, self.network_subgraph.as_ref()) {
            (Some(allocations), _) => allocations,
            (_, Some((network_subgraph, network))) => indexer_allocations(
                network_subgraph,
                indexer_address,
                network.config.syncing_interval_secs,
                network.recently_closed_allocation_buffer_secs,
                network.max_data_staleness_mins.get(),
            )
            .await
            .expect("Failed to initialize indexer_allocations watcher"),
            (None, None) => panic!("No allocations or network subgraph was provided"),
        };

        // Monitor dispute manager address
        // if not provided, create monitor from subgraph
        let dispute_manager = match (self.dispute_manager, self.network_subgraph.as_ref()) {
            (Some(dispute_manager), _) => dispute_manager,
            (_, Some((network_subgraph, _))) => {
                dispute_manager(network_subgraph, DISPUTE_MANAGER_POLL_INTERVAL)
                    .await
                    .expect("Failed to initialize dispute manager")
            }
            (None, None) => panic!("No dispute allocations or network subgraph was provided"),
        };

        // Maintain an up-to-date set of attestation signers, one for each
        // allocation. Multiple mnemonics are tried to support allocations
        // created with different operator keys.
        let attestation_signers = attestation_signers(
            allocations.clone(),
            operator_mnemonics.clone(),
            self.blockchain.chain_id as u64,
            dispute_manager,
        );

        // Rate limits by allowing bursts of 10 requests and requiring 100ms of
        // time between consecutive requests after that, effectively rate
        // limiting to 10 req/s.
        let misc_rate_limiter = per_ip_rate_limit(
            "misc",
            MISC_RATE_LIMIT_REPLENISH_INTERVAL,
            MISC_RATE_LIMIT_BURST_SIZE,
            SmartIpKeyExtractor,
        );

        // Rate limits by allowing bursts of 50 requests and requiring 20ms of
        // time between consecutive requests after that, effectively rate
        // limiting to 50 req/s.
        let static_subgraph_rate_limiter = per_ip_rate_limit(
            "static_subgraph",
            STATIC_SUBGRAPH_RATE_LIMIT_REPLENISH_INTERVAL,
            STATIC_SUBGRAPH_RATE_LIMIT_BURST_SIZE,
            SmartIpKeyExtractor,
        );

        // load serve_network_subgraph route
        let serve_network_subgraph = match (
            serve_auth_token.as_ref(),
            serve_network_subgraph,
            self.network_subgraph.as_ref(),
        ) {
            (Some(free_auth_token), true, Some((network_subgraph, _))) => {
                tracing::info!("Serving network subgraph at /network");

                // Deprecated since tower-http 0.6.8, the minimum graph-tally requires.
                #[allow(deprecated)]
                let auth_layer = ValidateRequestHeaderLayer::bearer(free_auth_token);

                Router::new().route(
                    DEFAULT_ROUTE_PATH,
                    post(static_subgraph_request_handler)
                        .route_layer(auth_layer)
                        .route_layer(static_subgraph_rate_limiter)
                        .with_state(network_subgraph),
                )
            }
            (_, true, _) => {
                tracing::warn!("`serve_network_subgraph` is enabled but no `serve_auth_token` provided. Disabling it.");
                Router::new()
            }
            _ => Router::new(),
        };

        let post_request_handler = {
            // Create tap manager to validate receipts
            let tap_manager_v2 = {
                // Create context
                let indexer_context =
                    IndexerTapContext::new(self.database.clone(), self.domain_separator_v2.clone())
                        .await;

                let timestamp_error_tolerance = self.timestamp_buffer_secs;
                let receipt_max_value = max_receipt_value_grt.wei();

                // Create checks
                let allowed_data_services = Some(vec![self.blockchain.subgraph_service_address]);

                let checks = IndexerTapContext::get_checks(TapChecksConfig {
                    pgpool: self.database.clone(),
                    indexer_allocations: allocations.clone(),
                    escrow_accounts_v2: self.escrow_accounts_v2.clone(),
                    timestamp_error_tolerance,
                    receipt_max_value,
                    allowed_data_services,
                    service_provider: self.indexer.indexer_address,
                })
                .await;

                // Returned static Manager
                Arc::new(Manager::new(
                    self.domain_separator_v2.clone(),
                    indexer_context,
                    CheckList::new(checks),
                ))
            };

            let attestation_state = AttestationState {
                attestation_signers,
            };

            let mut handler = post(request_handler);

            handler = handler
                // create attestation
                .route_layer(from_fn(attestation_middleware))
                // inject signer
                .route_layer(from_fn_with_state(attestation_state, signer_middleware));

            // inject auth
            let failed_receipt_metric = Box::leak(Box::new(FAILED_RECEIPT.clone()));
            // let tap_auth = auth::tap_receipt_authorize(tap_manager, failed_receipt_metric);
            let tap_auth = auth::tap_receipt_authorize(tap_manager_v2, failed_receipt_metric);

            if let Some(free_auth_token) = &free_query_auth_token {
                let free_query = Bearer::new(free_auth_token);
                let result = free_query.or(tap_auth);
                let auth_layer = AsyncRequireAuthorizationLayer::new(result);
                handler = handler.route_layer(auth_layer);
            } else {
                let auth_layer = AsyncRequireAuthorizationLayer::new(tap_auth);
                handler = handler.route_layer(auth_layer);
            }

            let deployment_to_allocation = deployment_to_allocation(allocations);
            let allocation_state = AllocationState {
                deployment_to_allocation,
            };
            let sender_state = SenderState {
                escrow_accounts_v2: self.escrow_accounts_v2,
                domain_separator_v2: self.domain_separator_v2,
            };

            let tap_context_state = TapContextState {
                max_request_body_size,
            };

            let service_builder = ServiceBuilder::new()
                // inject deployment id
                .layer(from_fn(deployment_middleware))
                // inject receipt
                .layer(from_fn(receipt_middleware))
                // inject allocation id
                .layer(from_fn_with_state(allocation_state, allocation_middleware))
                // inject sender
                .layer(from_fn_with_state(sender_state, sender_middleware))
                // inject metrics labels
                .layer(from_fn(labels_middleware))
                // metrics for histogram and failure
                .layer(PrometheusMetricsMiddlewareLayer::new(
                    HANDLER_HISTOGRAM.clone(),
                ))
                // tap context (with body size limit for DoS protection)
                .layer(from_fn_with_state(tap_context_state, context_middleware));

            handler.route_layer(service_builder)
        };

        // setup cors
        let cors_layer = CorsLayer::new()
            .allow_origin(cors::Any)
            .allow_headers(cors::Any)
            .allow_methods([Method::OPTIONS, Method::POST, Method::GET]);

        // add tracing to all routes
        let tracing_layer = TraceLayer::new_for_http()
            .make_span_with(|req: &Request<_>| {
                let method = req.method();
                let uri = req.uri();
                let matched_path = req
                    .extensions()
                    .get::<MatchedPath>()
                    .map(MatchedPath::as_str);

                tracing::info_span!(
                    "http_request",
                    %method,
                    %uri,
                    matched_path,
                )
            })
            // we disable failures here because we are doing our own error logging
            .on_failure(
                |_error: tower_http::classify::ServerErrorsFailureClass,
                 _latency: Duration,
                 _span: &tracing::Span| {},
            );

        let version = match self.release {
            Some(release) => Router::new().route(DEFAULT_ROUTE_PATH, get(Json(release))),
            None => Router::new(),
        };

        // The /info endpoint shows only the first operator mnemonic's public key, the "primary"
        // identity, when several are configured for allocations made with different keys. All
        // of them are still used for attestation signing.
        let primary_mnemonic = operator_mnemonics.first().ok_or_else(|| {
            anyhow::anyhow!(
                "No operator mnemonic configured. This should have been caught during config validation."
            )
        })?;
        let operator_address =
            Json(serde_json::json!({ "publicKey": public_key(primary_mnemonic)?}));

        // Graph node state
        let graphnode_state = GraphNodeState {
            graph_node_client: self.http_client.clone(),
            graph_node_status_url: self.graph_node.status_url.clone(),
            graph_node_query_base_url: self.graph_node.query_url,
        };

        // data layer
        let data_routes = Router::new()
            .route("/subgraphs/id/{id}", post_request_handler)
            .with_state(graphnode_state.clone());

        // If url_prefix == "/", use merge; otherwise, it's safe to nest
        let subgraphs_route = if url_prefix == "/" {
            data_routes
        } else {
            Router::new().nest(&url_prefix, data_routes)
        };

        let healthz_state = HealthzState {
            db: self.database.clone(),
            http_client: self.http_client.clone(),
            graph_node_status_url: self.graph_node.status_url.clone(),
        };

        let mut misc_routes = Router::new()
            .route("/", get("Service is up and running"))
            .route("/info", get(operator_address))
            .route("/healthz", get(healthz).with_state(healthz_state))
            .nest("/version", version)
            .nest("/network", serve_network_subgraph)
            .route(
                "/subgraph/health/{deployment_id}",
                get(health).with_state(graphnode_state.clone()),
            );

        if let Some(dips_info_state) = self.dips_info {
            misc_routes =
                misc_routes.route("/dips/info", get(dips_info).with_state(dips_info_state));
        }

        let misc_routes = misc_routes.layer(misc_rate_limiter);

        let extra_routes = cost_route(cost_schema).route(
            "/status",
            post_status.with_state((graphnode_state.clone(), max_status_request_body_size)),
        );

        let router = Router::new()
            .merge(misc_routes)
            .merge(subgraphs_route)
            .merge(extra_routes)
            // The /cost GraphQL route reads its body directly, which skips axum's own limit. So
            // both are set: this layer for routes like it, axum's for routes that read via axum.
            .layer(RequestBodyLimitLayer::new(max_request_body_size))
            .layer(DefaultBodyLimit::max(max_request_body_size))
            .layer(cors_layer)
            .layer(tracing_layer);

        Ok(router)
    }
}

/// The /cost route, where gateways read prices. It needs no login, so it is limited per IP like
/// the other routes that need none, with a limit of its own so it shares no budget with them.
fn cost_route(schema: routes::cost::CostSchema) -> Router {
    let rate_limit = per_ip_rate_limit(
        "cost",
        MISC_RATE_LIMIT_REPLENISH_INTERVAL,
        MISC_RATE_LIMIT_BURST_SIZE,
        SmartIpKeyExtractor,
    );
    Router::new().route(
        "/cost",
        post_service(GraphQL::new(schema)).route_layer(rate_limit),
    )
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::StatusCode};
    use sqlx::postgres::PgPoolOptions;
    use tower::ServiceExt;

    use super::*;

    /// /cost needs no login, so without a limit 1 caller could send it requests without end.
    #[tokio::test]
    async fn limits_cost_requests_per_ip() {
        // Arrange
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/none")
            .unwrap();
        let route = cost_route(routes::cost::build_schema(pool, 200).await);
        let request = || {
            Request::post("/cost")
                .header("content-type", "application/json")
                .header("x-forwarded-for", "203.0.113.7")
                .body(Body::from(r#"{"query": "{ __typename }"}"#))
                .unwrap()
        };

        // Act: twice the burst, sent faster than the limit refills.
        let mut statuses = Vec::new();
        for _ in 0..2 * MISC_RATE_LIMIT_BURST_SIZE {
            statuses.push(route.clone().oneshot(request()).await.unwrap().status());
        }

        // Assert
        assert_eq!(statuses[0], StatusCode::OK);
        assert!(
            statuses.contains(&StatusCode::TOO_MANY_REQUESTS),
            "{statuses:?}"
        );
    }
}
