// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use sqlx::{postgres::PgPoolOptions, PgPool};

use crate::backoff::{retry_with_backoff, STARTUP_ATTEMPTS, STARTUP_FIRST_RETRY_DELAY};

/// Uses `config` to connect to a postgres and returns a [PgPool] instance.
///
/// It tries 5 times with growing waits, then returns the last error.
pub async fn connect(config: indexer_config::DatabaseConfig) -> anyhow::Result<PgPool> {
    let url = &config.get_formated_postgres_url();
    tracing::debug!(
        postgres_host = tracing::field::debug(&url.host()),
        postgres_port = tracing::field::debug(&url.port()),
        postgres_database = tracing::field::debug(&url.path()),
        "Connecting to database"
    );
    retry_with_backoff(
        "connect to the database",
        STARTUP_ATTEMPTS,
        STARTUP_FIRST_RETRY_DELAY,
        || async move {
            Ok(PgPoolOptions::new()
                .max_connections(50)
                .acquire_timeout(Duration::from_secs(3))
                .connect(url.as_str())
                .await?)
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use indexer_config::DatabaseConfig;
    use reqwest::Url;

    use super::connect;

    #[tokio::test(start_paused = true)]
    async fn test_connect_does_not_panic_when_database_is_unreachable() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let config = DatabaseConfig::PostgresUrl {
            postgres_url: Url::parse(&format!("postgres://postgres@127.0.0.1:{port}/postgres"))
                .unwrap(),
        };

        let outcome = tokio::spawn(connect(config)).await;

        let Ok(Err(error)) = outcome else {
            panic!("Connecting to a database that is not up yet should fail without a panic");
        };
        assert_eq!(
            error.to_string(),
            "failed to connect to the database after 5 attempts"
        );
    }
}
