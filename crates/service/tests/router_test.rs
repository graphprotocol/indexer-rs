// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::{net::SocketAddr, num::NonZeroU64, time::Duration};

use axum::{body::to_bytes, extract::ConnectInfo, http::Request, Extension};
use axum_extra::headers::Header;
use base64::prelude::*;
use graph_tally_aggregator::grpc::graph_tally::SignedReceipt;
use indexer_config::{
    BlockchainConfig, GraphNodeConfig, IndexerConfig, NetworkSubgraphConfig, NonZeroGRT,
    SubgraphConfig,
};
use indexer_monitor::{DeploymentDetails, EscrowAccounts, SubgraphClient};
use indexer_service_rs::{
    service::{ServiceRouter, TapHeader},
    QueryBody,
};
use prost::Message;
use reqwest::{Method, StatusCode, Url};
use test_assets::{create_signed_receipt_v2, INDEXER_ALLOCATIONS};
use thegraph_core::{alloy::primitives::Address, CollectionId};
use tokio::sync::watch;
use tower::Service;
use wiremock::{
    matchers::{method, path},
    Mock, MockServer, ResponseTemplate,
};

const MAX_REQUEST_BODY_SIZE: usize = 2 * 1024 * 1024;

struct RouterInputs {
    database: sqlx::PgPool,
    http_client: reqwest::Client,
    graph_node_url: Url,
    subgraph_client: &'static SubgraphClient,
    network_subgraph_config: SubgraphConfig,
    escrow_accounts_v2: watch::Receiver<EscrowAccounts>,
    allocations:
        watch::Receiver<std::collections::HashMap<Address, indexer_allocation::Allocation>>,
    dispute_manager: watch::Receiver<Address>,
}

fn build_service_router(inputs: RouterInputs) -> ServiceRouter {
    ServiceRouter::builder()
        .database(inputs.database)
        .domain_separator_v2(test_assets::TAP_EIP712_DOMAIN_V2.clone())
        .http_client(inputs.http_client)
        .graph_node(GraphNodeConfig {
            query_url: inputs.graph_node_url.clone(),
            status_url: inputs.graph_node_url,
        })
        .indexer(IndexerConfig {
            indexer_address: test_assets::INDEXER_ADDRESS,
            operator_mnemonic: Some(test_assets::INDEXER_MNEMONIC.clone()),
            operator_mnemonics: None,
        })
        .service({
            #[allow(deprecated)]
            indexer_config::ServiceConfig {
                serve_network_subgraph: false,
                serve_escrow_subgraph: None, // Deprecated and ignored
                serve_auth_token: None,
                host_and_port: "0.0.0.0:0".parse().unwrap(),
                url_prefix: "/".into(),
                tap: indexer_config::ServiceTapConfig {
                    max_receipt_value_grt: NonZeroGRT::new(1000000000000).unwrap(),
                },
                free_query_auth_token: None,
                ipfs_url: "http://localhost:5001".parse().unwrap(),
                max_cost_model_batch_size: 200,
                max_request_body_size: MAX_REQUEST_BODY_SIZE,
                max_status_request_body_size: 32 * 1024,
                max_response_body_size: 50 * 1024 * 1024,
            }
        })
        .blockchain({
            #[allow(deprecated)]
            BlockchainConfig {
                chain_id: indexer_config::TheGraphChainId::Test,
                receipts_verifier_address: None,
                receipts_verifier_address_v2: test_assets::VERIFIER_ADDRESS,
                subgraph_service_address: test_assets::VERIFIER_ADDRESS,
            }
        })
        .timestamp_buffer_secs(Duration::from_secs(10))
        .network_subgraph(
            inputs.subgraph_client,
            NetworkSubgraphConfig {
                config: inputs.network_subgraph_config,
                recently_closed_allocation_buffer_secs: Duration::from_secs(0),
                // Effectively unbounded: this routing test uses a placeholder block
                // timestamp and does not exercise staleness checking.
                max_data_staleness_mins: NonZeroU64::new(1_000_000_000).unwrap(),
                escrow_min_balance_grt_wei: "100000000000000000".to_string(),
                max_signers_per_payer: None,
            },
        )
        .escrow_accounts_v2(inputs.escrow_accounts_v2)
        .dispute_manager(inputs.dispute_manager)
        .allocations(inputs.allocations)
        .build()
}

#[tokio::test]
async fn full_integration_test() {
    let database = test_assets::setup_shared_test_db().await.pool;
    let http_client = reqwest::Client::builder()
        .tcp_nodelay(true)
        .build()
        .expect("Failed to init HTTP client");

    let allocation = INDEXER_ALLOCATIONS.values().next().unwrap().clone();
    let deployment = allocation.subgraph_deployment.id;

    let mock_server = MockServer::start().await;

    let mock = Mock::given(method("POST"))
        .and(path(format!("/subgraphs/id/{deployment}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"
                {
                    "data": {
                        "graphNetwork": {
                            "currentEpoch": 960
                        }
                    }
                }
                "#,
            "application/json",
        ));
    mock_server.register(mock).await;

    // Mock escrow subgraph (v1) and network subgraph (v2) queries.
    // The v2 allocation check queries for closed allocations; returning an
    // empty list means the allocation is still open (receipts accepted).
    mock_server
        .register(Mock::given(method("POST")).and(path("/")).respond_with(
            ResponseTemplate::new(200).set_body_raw(
                r#"
                        {
                            "data": {
                                "transactions": [],
                                "meta": { "block": { "number": 1, "hash": "0x00", "timestamp": 1 } },
                                "allocations": []
                            }
                        }
                        "#,
                "application/json",
            ),
        ))
        .await;

    let (_escrow_tx, escrow_accounts) = watch::channel(EscrowAccounts::new(
        test_assets::ESCROW_ACCOUNTS_BALANCES.clone(),
        test_assets::ESCROW_ACCOUNTS_SENDERS_TO_SIGNERS.clone(),
    ));
    let (_dispute_tx, dispute_manager) = watch::channel(Address::ZERO);

    let (_allocations_tx, allocations) = watch::channel(test_assets::INDEXER_ALLOCATIONS.clone());

    let graph_node_url = Url::parse(&mock_server.uri()).unwrap();

    let subgraph_client = Box::leak(Box::new(
        SubgraphClient::new(
            reqwest::Client::new(),
            None,
            DeploymentDetails::for_query_url(&mock_server.uri()).unwrap(),
        )
        .await,
    ));

    let subgraph_query_url = Url::parse(&mock_server.uri()).unwrap();

    let network_subgraph_config = || SubgraphConfig {
        query_url: subgraph_query_url.clone(),
        query_auth_token: None,
        deployment_id: None,
        syncing_interval_secs: Duration::from_secs(1),
    };

    let router = build_service_router(RouterInputs {
        database: database.clone(),
        http_client,
        graph_node_url: graph_node_url.clone(),
        subgraph_client,
        network_subgraph_config: network_subgraph_config(),
        escrow_accounts_v2: escrow_accounts,
        allocations: allocations.clone(),
        dispute_manager: dispute_manager.clone(),
    });

    let socket_info = Extension(ConnectInfo(SocketAddr::from(([0, 0, 0, 0], 1337))));
    let mut app = router.create_router().await.unwrap().layer(socket_info);

    let res = app
        .call(Request::get("/").body(String::new()).unwrap())
        .await
        .unwrap();

    assert_eq!(res.status(), StatusCode::OK);

    let graphql_response = res.into_body();
    let bytes = to_bytes(graphql_response, usize::MAX).await.unwrap();
    let res = String::from_utf8(bytes.into()).unwrap();
    insta::assert_snapshot!(res);

    let res = app
        .call(Request::get("/healthz").body(String::new()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let healthz: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(healthz["status"], "healthy");

    let fail_server = MockServer::start().await;
    fail_server
        .register(Mock::given(method("POST")).respond_with(ResponseTemplate::new(500)))
        .await;
    let failing_graph_node = Url::parse(&fail_server.uri()).unwrap();
    let (_escrow_tx_fail, escrow_accounts_fail) = watch::channel(EscrowAccounts::new(
        test_assets::ESCROW_ACCOUNTS_BALANCES.clone(),
        test_assets::ESCROW_ACCOUNTS_SENDERS_TO_SIGNERS.clone(),
    ));
    let failing_router = build_service_router(RouterInputs {
        database: database.clone(),
        http_client: reqwest::Client::builder()
            .tcp_nodelay(true)
            .build()
            .unwrap(),
        graph_node_url: failing_graph_node,
        subgraph_client,
        network_subgraph_config: network_subgraph_config(),
        escrow_accounts_v2: escrow_accounts_fail,
        allocations,
        dispute_manager,
    });

    let mut failing_app = failing_router
        .create_router()
        .await
        .unwrap()
        .layer(socket_info);
    let res = failing_app
        .call(Request::get("/healthz").body(String::new()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);

    let receipt = create_signed_receipt_v2()
        .collection_id(CollectionId::from(allocation.id))
        .value(100)
        .call()
        .await;

    let query = QueryBody {
        query: "query".into(),
        variables: None,
    };

    let protobuf_receipt = SignedReceipt::from(receipt);
    let encoded = protobuf_receipt.encode_to_vec();
    let receipt_b64 = BASE64_STANDARD.encode(encoded);
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("/subgraphs/id/{deployment}"))
        .header(TapHeader::name(), receipt_b64)
        .body(serde_json::to_string(&query).unwrap())
        .unwrap();

    // with deployment
    let res = app.call(request).await.unwrap();

    assert_eq!(res.status(), StatusCode::OK);

    let graphql_response = res.into_body();
    let bytes = to_bytes(graphql_response, usize::MAX).await.unwrap();
    let res = String::from_utf8(bytes.into()).unwrap();

    insta::assert_snapshot!(res);

    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("/subgraphs/id/{deployment}"))
        .body(serde_json::to_string(&query).unwrap())
        .unwrap();

    // without tap receipt
    let res = app.call(request).await.unwrap();

    assert_eq!(res.status(), StatusCode::PAYMENT_REQUIRED);

    let graphql_response = res.into_body();
    let bytes = to_bytes(graphql_response, usize::MAX).await.unwrap();
    let res = String::from_utf8(bytes.into()).unwrap();

    insta::assert_snapshot!(res);

    // A receipt for an allocation on one deployment must not pay for a query to another.
    let other_deployment = test_assets::NETWORK_SUBGRAPH_DEPLOYMENT;
    assert_ne!(other_deployment, deployment);
    let receipt = create_signed_receipt_v2()
        .collection_id(CollectionId::from(allocation.id))
        .value(100)
        .call()
        .await;
    let receipt_b64 = BASE64_STANDARD.encode(SignedReceipt::from(receipt).encode_to_vec());
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("/subgraphs/id/{other_deployment}"))
        .header(TapHeader::name(), receipt_b64)
        .body(serde_json::to_string(&query).unwrap())
        .unwrap();
    let res = app.call(request).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let res = String::from_utf8(bytes.into()).unwrap();
    assert!(res.contains("not the queried deployment"), "{res}");
}

#[tokio::test]
async fn cost_endpoint_refuses_a_body_over_the_size_limit() {
    let mock_server = MockServer::start().await;
    let mock_url = Url::parse(&mock_server.uri()).unwrap();
    let subgraph_client = Box::leak(Box::new(
        SubgraphClient::new(
            reqwest::Client::new(),
            None,
            DeploymentDetails::for_query_url(&mock_server.uri()).unwrap(),
        )
        .await,
    ));
    let (_escrow_tx, escrow_accounts_v2) = watch::channel(EscrowAccounts::new(
        test_assets::ESCROW_ACCOUNTS_BALANCES.clone(),
        test_assets::ESCROW_ACCOUNTS_SENDERS_TO_SIGNERS.clone(),
    ));
    let (_dispute_tx, dispute_manager) = watch::channel(Address::ZERO);
    let (_allocations_tx, allocations) = watch::channel(test_assets::INDEXER_ALLOCATIONS.clone());
    let database = test_assets::setup_shared_test_db().await.pool;

    let router = build_service_router(RouterInputs {
        database,
        http_client: reqwest::Client::new(),
        graph_node_url: mock_url.clone(),
        subgraph_client,
        network_subgraph_config: SubgraphConfig {
            query_url: mock_url,
            query_auth_token: None,
            deployment_id: None,
            syncing_interval_secs: Duration::from_secs(60),
        },
        escrow_accounts_v2,
        allocations,
        dispute_manager,
    });
    let socket_info = Extension(ConnectInfo(SocketAddr::from(([0, 0, 0, 0], 1337))));
    let mut app = router.create_router().await.unwrap().layer(socket_info);

    let query = r#"{"query":"{ __typename }"}"#;
    let res = app
        .call(Request::post("/cost").body(query.to_string()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Leading spaces keep the JSON valid, so only its size can make the service refuse it.
    let oversized = format!("{}{query}", " ".repeat(MAX_REQUEST_BODY_SIZE));
    let declared = Request::post("/cost")
        .header("content-length", oversized.len())
        .body(oversized.clone())
        .unwrap();
    let res = app.call(declared).await.unwrap();
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // A body sent without a length, as a chunked upload is, is cut off at the limit too. The
    // GraphQL handler reports the cut-off as a failed read, so the answer is 400, not 413.
    let undeclared = Request::post("/cost").body(oversized).unwrap();
    let res = app.call(undeclared).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

/// Checks `/version` and `/info` in a test of their own, so a failure in another part of the router
/// cannot hide a break in either reply.
#[tokio::test]
async fn version_and_info_endpoints_report_the_release_and_operator() {
    let mock_server = MockServer::start().await;
    let mock_url = Url::parse(&mock_server.uri()).unwrap();
    let subgraph_client = Box::leak(Box::new(
        SubgraphClient::new(
            reqwest::Client::new(),
            None,
            DeploymentDetails::for_query_url(&mock_server.uri()).unwrap(),
        )
        .await,
    ));
    let (_escrow_tx, escrow_accounts_v2) = watch::channel(EscrowAccounts::new(
        test_assets::ESCROW_ACCOUNTS_BALANCES.clone(),
        test_assets::ESCROW_ACCOUNTS_SENDERS_TO_SIGNERS.clone(),
    ));
    let (_dispute_tx, dispute_manager) = watch::channel(Address::ZERO);
    let (_allocations_tx, allocations) = watch::channel(test_assets::INDEXER_ALLOCATIONS.clone());
    let database = test_assets::setup_shared_test_db().await.pool;

    let router = build_service_router(RouterInputs {
        database,
        http_client: reqwest::Client::new(),
        graph_node_url: mock_url.clone(),
        subgraph_client,
        network_subgraph_config: SubgraphConfig {
            query_url: mock_url,
            query_auth_token: None,
            deployment_id: None,
            syncing_interval_secs: Duration::from_secs(60),
        },
        escrow_accounts_v2,
        allocations,
        dispute_manager,
    });
    let socket_info = Extension(ConnectInfo(SocketAddr::from(([0, 0, 0, 0], 1337))));
    let mut app = router.create_router().await.unwrap().layer(socket_info);

    // The gateway sends queries only to indexers whose `version` here meets its minimum.
    let res = app
        .call(Request::get("/version").body(String::new()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "/version");
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let release: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(release["version"], env!("CARGO_PKG_VERSION"));

    // Despite its name, `publicKey` holds the address of the operator key the test mnemonic gives.
    // The service has always written that address in lowercase hex, and this test keeps it that way.
    let res = app
        .call(Request::get("/info").body(String::new()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "/info");
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let info: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        info["publicKey"],
        "0x9858effd232b4033e47d90003d41ec34ecaeda94"
    );
}
