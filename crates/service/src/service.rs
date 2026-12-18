// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::{
    net::{IpAddr, SocketAddr},
    num::NonZeroU32,
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, Context};
use axum::{extract::Request, serve, ServiceExt};
use caller_ip::CallerIpKeyExtractor;
use clap::Parser;
use governor::{middleware::NoOpMiddleware, Quota};
use graph_networks_registry::NetworksRegistry;
use graph_tally_core::graph_tally_eip712_domain;
use indexer_config::{
    Config, DipsConfig, DipsSettings, GraphNodeConfig, SubgraphConfig, DIPS_GRPC_PORT,
};
use indexer_dips::{
    database::PsqlRcaStore,
    escrow::EscrowFloor,
    ipfs::IpfsClient,
    price::PriceCalculator,
    proto::indexer::graphprotocol::indexer::dips::indexer_dips_service_server::{
        IndexerDipsService, IndexerDipsServiceServer,
    },
    server::{DipsServer, DipsServerContext, ProposalLimiter},
    trusted_signers::{SubgraphTrustedSigners, TrustedSignerSource},
};
use indexer_monitor::{DeploymentDetails, SubgraphClient};
use ipnet::IpNet;
use release::IndexerServiceRelease;
use reqwest::Url;
use thegraph_core::alloy::primitives::{Address, U256};
use tokio::{net::TcpListener, signal, sync::watch, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use tonic::transport::server::TcpIncoming;
use tower::ServiceBuilder;
use tower_governor::GovernorLayer;
use tower_http::normalize_path::NormalizePath;
use tracing::info;

use crate::{
    cli::Cli,
    constants::HTTP_CLIENT_TIMEOUT,
    database,
    metrics::{serve_metrics, DIPS_ENABLED, DIPS_REQUESTS_REFUSED},
    routes::DipsInfoState,
};

mod caller_ip;
mod grpc_error_to_response;
mod rate_limit;
mod release;
mod router;
mod tap_receipt_header;

use grpc_error_to_response::GrpcErrorToResponseLayer;

pub use router::ServiceRouter;
pub use tap_receipt_header::TapHeader;

/// Format a wei value (10^-18 GRT) as GRT with up to 18 decimal places and no trailing
/// zeros, so 1_500_000_000_000_000_000 wei becomes "1.5".
fn format_grt(wei: u128) -> String {
    let whole = wei / 10u128.pow(18);
    let frac = wei % 10u128.pow(18);
    if frac == 0 {
        whole.to_string()
    } else {
        // Format with up to 18 decimal places, trimming trailing zeros
        let frac_str = format!("{:018}", frac);
        let trimmed = frac_str.trim_end_matches('0');
        format!("{}.{}", whole, trimmed)
    }
}

#[derive(Clone)]
pub struct GraphNodeState {
    pub graph_node_client: reqwest::Client,
    pub graph_node_status_url: Url,
    pub graph_node_query_base_url: Url,
}

/// Run the subgraph indexer service
pub async fn run() -> anyhow::Result<()> {
    // Parse command line and environment arguments
    let cli = Cli::parse();

    // Load the service configuration
    let config = Config::parse(indexer_config::ConfigPrefix::Service, cli.config.as_ref())
        .map_err(|e| {
            tracing::error!(
                config_path = %cli.config.unwrap_or_default().display(),
                error = %e,
                "Invalid configuration file; you can use --config to fill missing values",
            );
            anyhow!(e)
        })?;

    // Parse basic configurations
    build_info::build_info!(fn build_info);
    let release = IndexerServiceRelease::from(build_info());

    let http_client =
        create_http_client(HTTP_CLIENT_TIMEOUT, true).context("Failed to create HTTP client")?;

    let network_subgraph = create_subgraph_client(
        http_client.clone(),
        &config.graph_node,
        &config.subgraphs.network.config,
    )
    .await;

    // V2 escrow accounts are in the network subgraph, not a separate escrow_v2 subgraph

    // This binary runs no migrations: indexer-agent owns the schema, and migrations/ here is for
    // local development and tests only. A new table (e.g. pending_rca_proposals) needs an agent
    // migration before it ships.
    let database =
        database::connect(config.database.clone().get_formated_postgres_url().as_ref()).await;

    let domain_separator_v2 = graph_tally_eip712_domain(
        config.blockchain.chain_id as u64,
        config.blockchain.horizon_receipts_verifier_address(),
    );
    let host_and_port = config.service.host_and_port;
    let indexer_address = config.indexer.indexer_address;
    // Captured before `config.blockchain` is moved into the router state below;
    // used to build the RCA EIP-712 domain for DIPs signer recovery.
    let blockchain_chain_id = config.blockchain.chain_id as u64;
    let ipfs_url = config.service.ipfs_url.clone();

    // Query-fee (V2) escrow accounts live in the network subgraph; no separate
    // escrow subgraph is queried.
    let collector_address = config.blockchain.receipts_verifier_address_v2;
    let escrow_min_balance_grt_wei = config.subgraphs.network.escrow_min_balance_grt_wei.clone();
    let max_signers_per_payer = config.subgraphs.network.max_signers_per_payer;

    let v2_watcher = match indexer_monitor::escrow_accounts_v2(
        network_subgraph,
        indexer_address,
        config.subgraphs.network.config.syncing_interval_secs,
        true, // Reject thawing signers eagerly
        collector_address,
        escrow_min_balance_grt_wei.clone(),
        max_signers_per_payer,
    )
    .await
    {
        Ok(watcher) => {
            tracing::info!("V2 escrow accounts successfully initialized from network subgraph");
            watcher
        }
        Err(e) => {
            tracing::error!(
                error = %e,
                "Failed to initialize V2 escrow accounts; service cannot continue",
            );
            std::process::exit(1);
        }
    };

    // Create a cancellation token for coordinated graceful shutdown
    let shutdown_token = CancellationToken::new();

    // DIPS: RecurringCollectionAgreement validation and storage. A settings problem or init
    // failure must not take down query serving: log it loudly and run without DIPs instead.
    // /dips/info and the metric reflect the outcome.
    let dips_info_state = match (config.dips.as_ref(), config.validate_dips()) {
        (Some(dips), Some(settings)) => {
            let started = match settings {
                Ok(settings) => {
                    // Built only once the settings pass, so a DIPs that stays off watches nothing.
                    let indexing_payments_subgraph = create_subgraph_client(
                        http_client.clone(),
                        &config.graph_node,
                        settings.indexing_payments,
                    )
                    .await;
                    start_dips(
                        settings,
                        blockchain_chain_id,
                        indexing_payments_subgraph,
                        network_subgraph,
                        &ipfs_url,
                        database.clone(),
                        indexer_address,
                        &shutdown_token,
                    )
                    .await
                }
                Err(problems) => Err(anyhow!(problems)),
            };
            match started {
                Ok(server) => {
                    DIPS_ENABLED.set(1);
                    let (state_tx, state_rx) = watch::channel(DipsInfoState::Available {
                        supported_networks: dips.supported_networks.clone(),
                        min_grt_per_30_days: dips
                            .min_grt_per_30_days
                            .iter()
                            .map(|(network, grt)| (network.clone(), format_grt(grt.wei())))
                            .collect(),
                        min_grt_per_billion_entities_per_30_days: format_grt(
                            dips.min_grt_per_billion_entities_per_30_days.wei(),
                        ),
                    });
                    tokio::spawn(watch_dips_server(server, state_tx, shutdown_token.clone()));
                    Some(state_rx)
                }
                Err(err) => {
                    DIPS_ENABLED.set(0);
                    tracing::error!(
                        error = format!("{err:#}"),
                        "DIPs initialization failed; the service is running WITHOUT DIPs \
                         and will not receive indexing agreement proposals until restarted"
                    );
                    Some(watch::channel(DipsInfoState::Failed).1)
                }
            }
        }
        _ => None,
    };

    let router = ServiceRouter::builder()
        .database(database.clone())
        .domain_separator_v2(domain_separator_v2.clone())
        .graph_node(config.graph_node)
        .http_client(http_client)
        .release(release)
        .indexer(config.indexer)
        .service(config.service)
        .blockchain(config.blockchain)
        .timestamp_buffer_secs(config.graph_tally.rav_request.timestamp_buffer_secs)
        .network_subgraph(network_subgraph, config.subgraphs.network)
        .escrow_accounts_v2(v2_watcher.clone())
        .maybe_dips_info(dips_info_state)
        .build();

    serve_metrics(config.metrics.get_socket_addr());

    tracing::info!(
        address = %host_and_port,
        "Serving requests",
    );

    // Build the router (and its watchers) before binding the port, so a TCP
    // readiness probe does not pass while the service is still initializing.
    let app = router.create_router().await?;

    let listener = TcpListener::bind(&host_and_port)
        .await
        .with_context(|| format!("Failed to bind to indexer-service port '{host_and_port}'"))?;

    let router = NormalizePath::trim_trailing_slash(app);
    //
    let service = ServiceExt::<Request>::into_make_service_with_connect_info::<SocketAddr>(router);
    Ok(serve(listener, service)
        .with_graceful_shutdown(shutdown_handler(shutdown_token))
        .await?)
}

/// Initialize and start the DIPS gRPC server. Errors return to the caller,
/// which runs the service without DIPs rather than letting an optional
/// subsystem take down query serving.
#[allow(clippy::too_many_arguments)]
async fn start_dips(
    settings: DipsSettings<'_>,
    blockchain_chain_id: u64,
    indexing_payments_subgraph: &'static SubgraphClient,
    network_subgraph: &'static SubgraphClient,
    ipfs_url: &Url,
    database: sqlx::PgPool,
    indexer_address: Address,
    shutdown_token: &CancellationToken,
) -> anyhow::Result<DipsServerTask> {
    let DipsSettings {
        dips,
        recurring_collector,
        indexing_payments: _,
        network,
        trusted_proxies,
    } = settings;
    let DipsConfig {
        host,
        port: _,
        supported_networks,
        min_grt_per_30_days,
        min_grt_per_billion_entities_per_30_days,
        additional_networks,
        recurring_collector: _,
        rpc_url,
        role_refresh_interval_secs,
        role_failopen_grace_secs,
        role_subgraph_max_lag_secs,
        max_new_agreements_per_24h,
        trusted_proxies: _,
        escrow_floor_days,
        escrow_floor_entities,
    } = dips;

    // Prefer the domain the deployed contract reports (EIP-5267) so it tracks
    // upgrades; without an RPC endpoint, fall back to built-in constants.
    let rca_domain = match rpc_url {
        Some(url) => {
            indexer_dips::fetch_rca_eip712_domain(
                url.as_str(),
                recurring_collector,
                blockchain_chain_id,
            )
            .await?
        }
        None => {
            tracing::info!("dips.rpc_url not set; using built-in RCA EIP-712 domain constants");
            indexer_dips::rca_eip712_domain(blockchain_chain_id, recurring_collector)
        }
    };

    if supported_networks.is_empty() {
        tracing::warn!(
            "DIPS enabled but no networks in dips.supported_networks. \
             All proposals will be rejected."
        );
    }

    tracing::info!(
        supported_networks = ?supported_networks,
        ipfs_url = %ipfs_url,
        max_new_agreements_per_24h = ?max_new_agreements_per_24h,
        escrow_floor_days,
        escrow_floor_entities,
        "DIPs configuration loaded"
    );
    for (network, grt) in min_grt_per_30_days.iter() {
        tracing::info!(
            network = %network,
            min_grt_per_30_days_wei = %grt.wei(),
            "DIPs network pricing"
        );
    }
    tracing::info!(
        min_grt_per_billion_entities_per_30_days_wei = %min_grt_per_billion_entities_per_30_days.wei(),
        "DIPs entity pricing"
    );

    let addr = dips_addr(host)?;

    // Warn rather than fail: a loopback bind is a legitimate choice when a reverse proxy
    // forwards the port to it, and the service cannot tell whether one is in front of it.
    if addr.ip().is_loopback() {
        tracing::warn!(
            address = %addr,
            "DIPs gRPC server is bound to a loopback address, which the payer cannot reach \
             directly. No agreement proposals will arrive unless a proxy forwards this port \
             to it, and the failure is silent on this side."
        );
    }

    // Shared counter of in-flight gRPC requests. The IPFS client reads
    // it to decide whether to use the full retry budget or fall back to
    // a single attempt when the service is under load.
    let inflight = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    // Initialize validation dependencies
    let ipfs_fetcher = Arc::new(IpfsClient::new(ipfs_url.as_str(), inflight.clone())?);
    let registry = Arc::new(
        NetworksRegistry::from_latest_version()
            .await
            .context("Failed to fetch NetworksRegistry for DIPS")?,
    );

    // Convert GRT/30days to wei/second for protocol compatibility.
    // Use ceiling division to protect indexers: configured minimums round UP,
    // ensuring indexers never accept less than their stated minimum.
    const SECONDS_PER_30_DAYS: u128 = 30 * 24 * 60 * 60;
    let tokens_per_second = min_grt_per_30_days
        .iter()
        .map(|(network, grt)| {
            let wei_per_second = grt.wei().div_ceil(SECONDS_PER_30_DAYS);
            (network.clone(), U256::from(wei_per_second))
        })
        .collect();

    // Entity pricing: config is per-billion-entities, convert to per-entity.
    // Ceiling division protects indexer from precision loss.
    let entity_divisor = SECONDS_PER_30_DAYS * 1_000_000_000;
    let tokens_per_entity_per_second = U256::from(
        min_grt_per_billion_entities_per_30_days
            .wei()
            .div_ceil(entity_divisor),
    );

    // Authorise proposal senders against the on-chain agreement-manager role set,
    // read from the indexing-payments subgraph.
    let trusted_signers: Arc<dyn TrustedSignerSource> = SubgraphTrustedSigners::spawn(
        indexing_payments_subgraph,
        Duration::from_secs(*role_refresh_interval_secs),
        Duration::from_secs(*role_failopen_grace_secs),
        Duration::from_secs(role_subgraph_max_lag_secs.get()),
    )
    .await;

    // A payer without the agreement-manager role may still propose if it holds enough escrow for
    // this indexer under the RecurringCollector. Only balances are read from this watcher: the
    // signer list it also loads belongs to the query-fee collector.
    let escrow_source = match indexer_monitor::escrow_accounts_v2(
        network_subgraph,
        indexer_address,
        network.config.syncing_interval_secs,
        true,
        recurring_collector,
        network.escrow_min_balance_grt_wei.clone(),
        network.max_signers_per_payer,
    )
    .await
    {
        Ok(watcher) => watcher,
        // Proposals from agreement managers need no escrow, so keep serving them.
        Err(error) => {
            tracing::error!(
                error = format!("{error:#}"),
                "Could not load RecurringCollector escrow balances from the network subgraph; \
                 until a restart, payers without the agreement-manager role are refused"
            );
            indexer_monitor::empty_escrow_accounts_watcher()
        }
    };

    // Build server context
    let ctx = Arc::new(DipsServerContext {
        rca_store: Arc::new(PsqlRcaStore { pool: database }),
        ipfs_fetcher,
        price_calculator: Arc::new(PriceCalculator::new(
            supported_networks.clone(),
            tokens_per_second,
            tokens_per_entity_per_second,
        )),
        registry,
        additional_networks: Arc::new(additional_networks.clone()),
        rca_domain,
        trusted_signers,
        max_new_agreements_per_24h: *max_new_agreements_per_24h,
        proposal_limiter: Arc::new(ProposalLimiter::new(Quota::per_second(
            DIPS_PROPOSAL_LIMIT_PER_SEC,
        ))),
        escrow_source: Arc::new(escrow_source),
        escrow_floor: EscrowFloor {
            days: *escrow_floor_days,
            assumed_entities: *escrow_floor_entities,
        },
    });

    // Create DIPS server
    let server = DipsServer {
        ctx,
        expected_payee: indexer_address,
        inflight,
    };

    info!(
        address = %addr,
        ?trusted_proxies,
        "Starting DIPS gRPC server (RecurringCollectionAgreement validation)"
    );

    let incoming = bind_dips_port(addr)?;
    let dips_shutdown_token = shutdown_token.clone();
    Ok(tokio::spawn(async move {
        start_dips_server(
            incoming,
            server,
            dips_shutdown_token.cancelled(),
            trusted_proxies.into(),
        )
        .await
    }))
}

/// The address the DIPs gRPC server binds: `dips.host`, which may be IPv4 or IPv6 (bare or in
/// square brackets, as `[::]`), on the fixed DIPs port.
fn dips_addr(host: &str) -> anyhow::Result<SocketAddr> {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let ip: IpAddr = bare
        .parse()
        .with_context(|| format!("Invalid DIPS host '{host}'"))?;
    Ok(SocketAddr::new(ip, DIPS_GRPC_PORT))
}

/// The running DIPs gRPC server, which ends when the server stops.
type DipsServerTask = JoinHandle<Result<(), tonic::transport::Error>>;

/// Opens the DIPs port at the end of startup, just before serving it: a port in use turns DIPs
/// off instead of leaving it advertised, and no connection is accepted before it can be served.
fn bind_dips_port(addr: SocketAddr) -> anyhow::Result<TcpIncoming> {
    let incoming = TcpIncoming::bind(addr)
        .with_context(|| format!("Failed to open the DIPs gRPC port at {addr}"))?;
    // tonic's own bind turns on TCP_NODELAY; keep that.
    Ok(incoming.with_nodelay(Some(true)))
}

/// Marks DIPs unavailable once its gRPC server stops, so /dips/info stops advertising it. The
/// metric drops to 0 only outside shutdown, so a routine restart does not read as a failure.
async fn watch_dips_server(
    server: DipsServerTask,
    state: watch::Sender<DipsInfoState>,
    shutdown_token: CancellationToken,
) {
    let outcome = server.await;
    state.send_replace(DipsInfoState::Failed);
    let failure = match outcome {
        Ok(Ok(())) => None,
        Ok(Err(e)) => Some(format!("{e:#}")),
        Err(e) => Some(format!("its task ended abnormally: {e}")),
    };
    if shutdown_token.is_cancelled() {
        if let Some(reason) = failure {
            tracing::warn!(
                reason,
                "DIPs gRPC server failed while the service was shutting down"
            );
        }
        return;
    }
    DIPS_ENABLED.set(0);
    tracing::error!(
        reason = failure.as_deref().unwrap_or("it exited"),
        "DIPs gRPC server stopped; the service is running WITHOUT DIPs and will not receive \
         indexing agreement proposals until restarted"
    );
}

/// Per-request timeout, counted from when a request arrives until the handler answers.
/// Long enough to cover the worst-case IPFS retry budget (190s) with headroom; short enough
/// that a hung handler doesn't pin a worker indefinitely.
const DIPS_REQUEST_TIMEOUT: Duration = Duration::from_secs(220);

/// Proposals a second the indexer starts working on, across all callers. Only a proposal from a
/// trusted sender, addressed to this indexer and still open counts; one past it is refused at once
/// with `RESOURCE_EXHAUSTED`.
const DIPS_PROPOSAL_LIMIT_PER_SEC: NonZeroU32 = NonZeroU32::new(50).unwrap();

/// Per-IP rate limit replenishment interval. 200ms per token allows 5 requests per second per
/// source IP: room for a real dipper, while a misbehaving caller is cut off quickly.
const DIPS_PER_IP_REPLENISH_MS: u64 = 200;

/// Burst allowance for the per-IP limiter. Lets a caller send a brief
/// spike without immediately tripping the limit.
const DIPS_PER_IP_BURST: u32 = 10;

async fn start_dips_server(
    incoming: TcpIncoming,
    service: impl IndexerDipsService,
    shutdown: impl std::future::Future<Output = ()>,
    trusted_proxies: Arc<[IpNet]>,
) -> Result<(), tonic::transport::Error> {
    // Shows the refusal counts as 0 from the start, so a rate over them also counts the first flood.
    for limit in ["global", "per_ip"] {
        DIPS_REQUESTS_REFUSED.with_label_values(&[limit]);
    }
    let per_ip_layer = dips_per_ip_layer(trusted_proxies);

    let layer = ServiceBuilder::new()
        .layer(GrpcErrorToResponseLayer)
        .timeout(DIPS_REQUEST_TIMEOUT)
        // The overall limit is checked in the handler, once a proposal is known to be trusted.
        .layer(per_ip_layer)
        .into_inner();

    tonic::transport::Server::builder()
        .layer(layer)
        .add_service(IndexerDipsServiceServer::new(service))
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await
}

fn dips_per_ip_layer(
    trusted_proxies: Arc<[IpNet]>,
) -> GovernorLayer<CallerIpKeyExtractor, NoOpMiddleware, tonic::body::Body> {
    rate_limit::per_ip_rate_limit_refusing_with(
        "dips",
        Duration::from_millis(DIPS_PER_IP_REPLENISH_MS),
        DIPS_PER_IP_BURST,
        CallerIpKeyExtractor { trusted_proxies },
        grpc_error_to_response::per_ip_refusal,
    )
}

async fn create_subgraph_client(
    http_client: reqwest::Client,
    graph_node: &GraphNodeConfig,
    subgraph_config: &SubgraphConfig,
) -> &'static SubgraphClient {
    Box::leak(Box::new(
        SubgraphClient::new(
            http_client,
            subgraph_config.deployment_id.map(|deployment| {
                DeploymentDetails::for_graph_node_url(
                    graph_node.status_url.clone(),
                    graph_node.query_url.clone(),
                    deployment,
                )
            }),
            DeploymentDetails::for_query_url_with_token(
                subgraph_config.query_url.clone(),
                subgraph_config.query_auth_token.clone(),
            ),
        )
        .await,
    ))
}

/// Creates an HTTP client that waits at most `timeout` for a response. `tcp_nodelay` turns
/// off Nagle's algorithm for lower latency.
fn create_http_client(
    timeout: Duration,
    tcp_nodelay: bool,
) -> Result<reqwest::Client, reqwest::Error> {
    indexer_monitor::http_client_builder()
        .tcp_nodelay(tcp_nodelay)
        .timeout(timeout)
        .build()
}

/// Graceful shutdown handler that coordinates shutdown across all servers
async fn shutdown_handler(shutdown_token: CancellationToken) {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("Failed to install signal handler")
            .recv()
            .await;
    };

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!("Signal received, starting graceful shutdown");
    shutdown_token.cancel();
}

#[cfg(test)]
mod tests {
    use indexer_dips::proto::indexer::graphprotocol::indexer::dips::{
        indexer_dips_service_client::IndexerDipsServiceClient, SubmitAgreementProposalRequest,
        SubmitAgreementProposalResponse,
    };
    use tonic::{transport::Channel, Code};
    use tower::Layer;

    use super::*;

    /// Accepts every proposal at once, so a test sees only what the DIPs middleware does.
    struct AcceptAll;

    #[tonic::async_trait]
    impl IndexerDipsService for AcceptAll {
        async fn submit_agreement_proposal(
            &self,
            _request: tonic::Request<SubmitAgreementProposalRequest>,
        ) -> Result<tonic::Response<SubmitAgreementProposalResponse>, tonic::Status> {
            Ok(tonic::Response::new(
                SubmitAgreementProposalResponse::default(),
            ))
        }
    }

    /// Serves `AcceptAll` behind the DIPs middleware on a free local port, until the test ends.
    fn start_accept_all(trusted_proxies: &[&str]) -> SocketAddr {
        let trusted_proxies: Vec<IpNet> = trusted_proxies
            .iter()
            .map(|net| net.parse().unwrap())
            .collect();
        let incoming = bind_dips_port(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = incoming.local_addr().unwrap();
        tokio::spawn(start_dips_server(
            incoming,
            AcceptAll,
            std::future::pending(),
            trusted_proxies.into(),
        ));
        addr
    }

    /// Opens a new connection to the DIPs server at `addr`.
    async fn connect(addr: SocketAddr) -> IndexerDipsServiceClient<Channel> {
        IndexerDipsServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap()
    }

    /// Sends `count` proposals at once and returns the status code each one got back.
    async fn send_proposals(client: &IndexerDipsServiceClient<Channel>, count: usize) -> Vec<Code> {
        let calls = (0..count).map(|_| {
            let mut client = client.clone();
            async move {
                match client
                    .submit_agreement_proposal(SubmitAgreementProposalRequest::default())
                    .await
                {
                    Ok(_) => Code::Ok,
                    Err(status) => status.code(),
                }
            }
        });
        futures::future::join_all(calls).await
    }

    /// Behind a trusted proxy, each caller it forwards must get its own per-IP limit. Otherwise
    /// they all share the proxy's, and 1 busy caller gets everyone else refused.
    #[tokio::test]
    async fn test_dips_per_ip_limit_counts_each_caller_a_trusted_proxy_forwards() {
        // Arrange: the test client connects from 127.0.0.1, listed here as a trusted proxy.
        let client = connect(start_accept_all(&["127.0.0.1/32"])).await;

        // Act: 15 callers, together over the per-IP burst of 10 but each well under it.
        let calls = (1..=15).map(|n| {
            let mut client = client.clone();
            async move {
                let mut request = tonic::Request::new(SubmitAgreementProposalRequest::default());
                let caller = format!("203.0.113.{n}").parse().unwrap();
                request.metadata_mut().insert("x-forwarded-for", caller);
                match client.submit_agreement_proposal(request).await {
                    Ok(_) => Code::Ok,
                    Err(status) => status.code(),
                }
            }
        });
        let codes = futures::future::join_all(calls).await;

        // Assert
        assert!(
            codes.iter().all(|code| *code == Code::Ok),
            "forwarded callers were refused: {codes:?}"
        );
    }

    /// A caller over its per-IP limit must get a gRPC status it can read. A plain HTTP 429 reads as
    /// a protocol error to gRPC clients, and some of them retry it straight away.
    #[tokio::test]
    async fn test_dips_refuses_a_caller_over_its_per_ip_limit_with_a_grpc_status() {
        // Arrange: 15 at once, over the per-IP burst of 10.
        let client = connect(start_accept_all(&[])).await;
        let counted_before = DIPS_REQUESTS_REFUSED.with_label_values(&["per_ip"]).get();

        // Act
        let codes = send_proposals(&client, 15).await;

        // Assert
        let accepted = codes.iter().filter(|code| **code == Code::Ok).count();
        let refused = codes
            .iter()
            .filter(|code| **code == Code::ResourceExhausted)
            .count();
        assert_eq!(accepted + refused, 15, "unexpected codes: {codes:?}");
        assert!(refused > 0, "15 at once got past a burst of 10: {codes:?}");
        let counted = DIPS_REQUESTS_REFUSED.with_label_values(&["per_ip"]).get() - counted_before;
        assert_eq!(counted, refused as u64, "every refusal should be counted");
    }

    /// With the overall limit moved into the handler, the middleware lets through every proposal
    /// under the per-IP limit.
    #[tokio::test]
    async fn test_dips_middleware_has_no_overall_limit() {
        // Arrange: 9 proposals over 3 connections, under the per-IP burst of 10.
        let addr = start_accept_all(&[]);
        let clients = [
            connect(addr).await,
            connect(addr).await,
            connect(addr).await,
        ];

        // Act
        let sent = futures::future::join_all(clients.iter().map(|c| send_proposals(c, 3))).await;
        let codes: Vec<Code> = sent.into_iter().flatten().collect();

        // Assert
        assert_eq!(codes, vec![Code::Ok; 9]);
    }

    fn available() -> DipsInfoState {
        DipsInfoState::Available {
            supported_networks: Default::default(),
            min_grt_per_30_days: Default::default(),
            min_grt_per_billion_entities_per_30_days: "0".to_string(),
        }
    }

    /// Without a cleanup, every IP the DIPs limiter sees would stay in memory until restart.
    #[tokio::test]
    async fn test_dips_per_ip_limiter_has_a_cleanup() {
        // Arrange & Act: the layer does not show its limiter, but each service it builds holds it.
        let limiter = dips_per_ip_layer(Arc::from(Vec::new())).layer(()).limiter;

        // Assert: the cleanup task holds the only weak handle to the limiter.
        assert_eq!(Arc::weak_count(&limiter), 1);
    }

    /// A port already in use must fail DIPs startup, rather than leave DIPs advertised with
    /// nothing listening.
    #[tokio::test]
    async fn test_dips_port_in_use_is_a_startup_error() {
        // Arrange
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = taken.local_addr().unwrap();

        // Act
        let result = bind_dips_port(addr);

        // Assert
        let err = format!(
            "{:#}",
            result.expect_err("binding a taken port should fail")
        );
        assert!(err.contains("DIPs gRPC port"), "got: {err}");
    }

    #[test]
    fn test_dips_addr_accepts_ipv6_host() {
        // Arrange
        let hosts = ["::", "[::]"];

        // Act
        let addrs: Vec<String> = hosts
            .iter()
            .map(|host| dips_addr(host).unwrap().to_string())
            .collect();

        // Assert
        for addr in addrs {
            assert_eq!(addr, format!("[::]:{DIPS_GRPC_PORT}"));
        }
    }

    #[tokio::test]
    async fn test_dips_marked_unavailable_when_its_server_stops() {
        // Arrange
        let (state_tx, state_rx) = watch::channel(available());
        let server = tokio::spawn(async { Ok::<(), tonic::transport::Error>(()) });

        // Act
        watch_dips_server(server, state_tx, CancellationToken::new()).await;

        // Assert
        assert!(matches!(*state_rx.borrow(), DipsInfoState::Failed));
    }

    /// During shutdown DIPs can no longer take proposals, so it must stop being advertised.
    #[tokio::test]
    async fn test_dips_marked_unavailable_when_the_service_shuts_down() {
        // Arrange
        let (state_tx, state_rx) = watch::channel(available());
        let shutdown_token = CancellationToken::new();
        shutdown_token.cancel();
        let server = tokio::spawn(async { Ok::<(), tonic::transport::Error>(()) });

        // Act
        watch_dips_server(server, state_tx, shutdown_token).await;

        // Assert
        assert!(matches!(*state_rx.borrow(), DipsInfoState::Failed));
    }

    #[test]
    fn test_format_grt_zero() {
        // Arrange
        let wei = 0u128;

        // Act
        let result = format_grt(wei);

        // Assert
        assert_eq!(result, "0");
    }

    #[test]
    fn test_format_grt_whole_number() {
        // Arrange - 1 GRT = 10^18 wei
        let wei = 1_000_000_000_000_000_000u128;

        // Act
        let result = format_grt(wei);

        // Assert
        assert_eq!(result, "1");
    }

    #[test]
    fn test_format_grt_large_whole_number() {
        // Arrange - 1000 GRT
        let wei = 1_000_000_000_000_000_000_000u128;

        // Act
        let result = format_grt(wei);

        // Assert
        assert_eq!(result, "1000");
    }

    #[test]
    fn test_format_grt_small_value_less_than_one() {
        // Arrange - 0.5 GRT = 5 * 10^17 wei
        let wei = 500_000_000_000_000_000u128;

        // Act
        let result = format_grt(wei);

        // Assert
        assert_eq!(result, "0.5");
    }

    #[test]
    fn test_format_grt_very_small_value() {
        // Arrange - 0.000000000000000001 GRT = 1 wei
        let wei = 1u128;

        // Act
        let result = format_grt(wei);

        // Assert
        assert_eq!(result, "0.000000000000000001");
    }

    #[test]
    fn test_format_grt_mixed_value() {
        // Arrange - 1.5 GRT
        let wei = 1_500_000_000_000_000_000u128;

        // Act
        let result = format_grt(wei);

        // Assert
        assert_eq!(result, "1.5");
    }

    #[test]
    fn test_format_grt_trims_trailing_zeros() {
        // Arrange - 1.100 GRT should become "1.1"
        let wei = 1_100_000_000_000_000_000u128;

        // Act
        let result = format_grt(wei);

        // Assert
        assert_eq!(result, "1.1");
    }

    #[test]
    fn test_format_grt_many_decimal_places() {
        // Arrange - 0.123456789012345678 GRT
        let wei = 123_456_789_012_345_678u128;

        // Act
        let result = format_grt(wei);

        // Assert
        assert_eq!(result, "0.123456789012345678");
    }

    /// The HTTP client must speak TLS to an https:// URL, such as a network subgraph behind a
    /// gateway. Without a TLS backend, reqwest refuses every https:// URL before connecting.
    #[tokio::test]
    async fn test_http_client_starts_tls_for_https_urls() {
        // Arrange: a local server that keeps the first byte the client sends, then hangs up.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let first_byte = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::io::AsyncReadExt::read_u8(&mut socket).await.unwrap()
        });
        let client = create_http_client(Duration::from_secs(5), true).unwrap();

        // Act
        let result = client.get(format!("https://{addr}/")).send().await;

        // Assert: the request fails, as the server hangs up, but only once a TLS handshake has
        // begun. Every TLS handshake opens with a record of type 0x16.
        let error = format!("{:?}", result.expect_err("the server hangs up"));
        assert!(!error.contains("scheme is not http"), "no TLS: {error}");
        let first_byte = tokio::time::timeout(Duration::from_secs(5), first_byte)
            .await
            .expect("the client never connected")
            .unwrap();
        assert_eq!(first_byte, 0x16, "not a TLS handshake");
    }

    /// Builds the HTTP client. The next test runs this on its own, in a process that finds no CA
    /// certificates on the system.
    #[test]
    #[ignore = "run by test_http_client_builds_without_system_ca_certificates"]
    fn build_http_client_without_system_ca_certificates() {
        create_http_client(Duration::from_secs(5), true).unwrap();
    }

    /// A host or image without a CA bundle must still get an HTTP client. Otherwise the service
    /// cannot start, even when every URL it uses is plain http.
    #[test]
    fn test_http_client_builds_without_system_ca_certificates() {
        // Arrange: this test binary again, in a child process so the empty CA settings stay there.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "service::tests::build_http_client_without_system_ca_certificates",
            ])
            .args(["--ignored", "--nocapture"])
            .env("SSL_CERT_FILE", "/dev/null")
            .env_remove("SSL_CERT_DIR");

        // Act
        let output = child.output().unwrap();

        // Assert
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}{stderr}");
        assert!(
            stdout.contains("1 passed"),
            "the client was not built: {stdout}"
        );
    }

    #[test]
    fn test_format_grt_large_value_with_decimals() {
        // Arrange - 12345.6789 GRT
        let wei = 12_345_678_900_000_000_000_000u128;

        // Act
        let result = format_grt(wei);

        // Assert
        assert_eq!(result, "12345.6789");
    }
}
