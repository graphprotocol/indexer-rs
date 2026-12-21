// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::future::Future;

use graph_tally_agent::{agent, metrics, CONFIG};
use ractor::{concurrency::JoinHandle, ActorCell, ActorStatus};
use tokio::signal::unix::{signal, SignalKind};
use tracing::{level_filters::LevelFilter, subscriber::set_global_default};
use tracing_subscriber::{EnvFilter, FmtSubscriber};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use anyhow::Context;

    // reqwest 0.13 adds aws-lc-rs to rustls beside ring, so rustls can no longer pick a provider
    // by itself. Install ring, which every TLS client used before, before any of them starts.
    // rustls 0.23.48 deprecates ring's provider for lacking post-quantum key exchange.
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("no TLS crypto provider is installed before main starts");

    // Before anything logs, including the warnings emitted while parsing the configuration.
    init_tracing();

    #[cfg(all(feature = "profiling", not(test)))]
    if let Err(e) = profiler::setup_profiling(
        "/opt/profiling/tap-agent".to_string(),
        150,
        120,
        Some("graph-tally-agent service".to_string()),
    ) {
        // If profiling fails, log the error
        // but continue running the application
        // as profiling is just for development.
        tracing::error!("Failed to setup profiling: {e}");
    } else {
        tracing::info!("Profiling setup complete.");
    }

    // initialize LazyLock'd config
    _ = &*CONFIG;

    // Eagerly initialize all Prometheus metrics before starting the metrics server.
    // This ensures metrics are registered even if no senders have escrow accounts
    // or pending allocations at startup.
    agent::init_metrics();
    tracing::info!("Prometheus metrics initialized");

    let (manager, handler) = agent::start_agent()
        .await
        .with_context(|| "Failed to start graph-tally-agent")?;

    tracing::info!("graph-tally-agent started.");

    tokio::spawn(metrics::run_server(CONFIG.metrics.port));
    tracing::info!("Metrics port opened");

    // Have tokio wait for SIGTERM or SIGINT.
    let mut signal_sigint = signal(SignalKind::interrupt())?;
    let mut signal_sigterm = signal(SignalKind::terminate())?;
    let shutdown_signal = async move {
        tokio::select! {
            _ = signal_sigint.recv() => tracing::debug!("Received SIGINT."),
            _ = signal_sigterm.recv() => tracing::debug!("Received SIGTERM."),
        }
    };
    run_until_shutdown(manager.get_cell(), handler, shutdown_signal).await?;

    tracing::debug!("Goodbye!");
    Ok(())
}

/// Waits for a shutdown signal, then kills the manager. The manager stopping on its own first is
/// an error, so the process exits non-zero and a supervisor that restarts on failure restarts it.
async fn run_until_shutdown(
    manager: ActorCell,
    manager_handle: JoinHandle<()>,
    shutdown_signal: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    tokio::select! {
        _ = manager_handle => {
            tracing::error!("SenderAccountsManager stopped");
            anyhow::bail!("SenderAccountsManager stopped unexpectedly");
        }
        _ = shutdown_signal => {}
    }
    tracing::info!("Shutting down...");

    // We don't want our actor to run any shutdown logic, so we kill it.
    if manager.get_status() == ActorStatus::Running {
        manager
            .kill_and_wait(None)
            .await
            .map_err(|error| anyhow::anyhow!("Failed to kill manager: {error}"))?;
    }
    Ok(())
}

fn init_tracing() {
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();
    let subscriber_builder: tracing_subscriber::fmt::SubscriberBuilder<
        tracing_subscriber::fmt::format::DefaultFields,
        tracing_subscriber::fmt::format::Format,
        EnvFilter,
    > = FmtSubscriber::builder().with_env_filter(filter);
    set_global_default(subscriber_builder.with_ansi(true).pretty().finish()).expect(
        "Could not set up global default subscriber for logger, check \
        environmental variable `RUST_LOG`",
    );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ractor::{Actor, ActorProcessingErr, ActorRef, ActorStatus};

    use super::run_until_shutdown;

    struct IdleActor;

    #[async_trait::async_trait]
    impl Actor for IdleActor {
        type Msg = ();
        type State = ();
        type Arguments = ();

        async fn pre_start(
            &self,
            _: ActorRef<Self::Msg>,
            _: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn manager_stopping_on_its_own_is_an_error() {
        let (manager, manager_handle) = Actor::spawn(None, IdleActor, ()).await.unwrap();
        manager.stop(None);

        let result =
            run_until_shutdown(manager.get_cell(), manager_handle, std::future::pending()).await;

        assert!(
            result.is_err(),
            "The agent should exit with an error when the manager stops by itself"
        );
    }

    #[tokio::test]
    async fn shutdown_signal_kills_the_manager_and_exits_cleanly() {
        let (manager, manager_handle) = Actor::spawn(None, IdleActor, ()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while manager.get_status() != ActorStatus::Running {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("The manager should start running");

        let result =
            run_until_shutdown(manager.get_cell(), manager_handle, std::future::ready(())).await;

        assert!(result.is_ok(), "A shutdown signal should exit cleanly");
        assert_eq!(manager.get_status(), ActorStatus::Stopped);
    }
}
