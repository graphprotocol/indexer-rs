// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! Receives Postgres notifications through a [`PgListener`] without retrying in a tight loop
//! while the database cannot be reached.

use std::time::Duration;

use sqlx::postgres::{PgListener, PgNotification};

/// How long the notification watchers wait between failed attempts to reconnect.
pub const RECONNECT_DELAY: Duration = Duration::from_secs(5);

/// Receives the next notification on `listener`, reconnecting when the connection drops.
/// The first reconnect is immediate and later ones wait `retry_delay`. A lost connection
/// never surfaces as an error; other errors, such as the pool timing out, are returned.
pub async fn recv_notification(
    listener: &mut PgListener,
    retry_delay: Duration,
) -> Result<PgNotification, sqlx::Error> {
    // With eager reconnect on, sqlx retries a failed reconnect at once, without a pause, while
    // the host fails to resolve. Off, `try_recv` returns `Ok(None)` after each failed attempt.
    listener.eager_reconnect(false);
    let mut first_attempt = true;
    loop {
        if let Some(notification) = listener.try_recv().await? {
            return Ok(notification);
        }
        if first_attempt {
            tracing::warn!("Lost the Postgres notification connection; reconnecting");
            first_attempt = false;
        } else {
            tracing::warn!(
                ?retry_delay,
                "Still cannot reach Postgres for notifications; retrying"
            );
            tokio::time::sleep(retry_delay).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use sqlx::postgres::PgPoolOptions;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    use super::*;

    const CHANNEL: &str = "test_channel";

    fn backend_message(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut message = vec![tag];
        message.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
        message.extend_from_slice(body);
        message
    }

    // Reads 1 length-prefixed frontend message; the startup message has no type byte.
    async fn read_frontend_message(socket: &mut TcpStream, typed: bool) -> Option<u8> {
        let tag = if typed {
            socket.read_u8().await.unwrap()
        } else {
            0
        };
        let len = socket.read_u32().await.unwrap() as usize;
        let mut body = vec![0; len - 4];
        socket.read_exact(&mut body).await.unwrap();
        typed.then_some(tag)
    }

    /// Starts a fake Postgres server whose first session subscribes, sends 1 notification and
    /// hangs up. It hangs up on every later connection at once, like an unreachable database.
    async fn flaky_postgres() -> (String, Arc<AtomicUsize>) {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = connections.clone();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = server.accept().await.unwrap();
                if counter.fetch_add(1, Ordering::SeqCst) > 0 {
                    continue;
                }
                read_frontend_message(&mut socket, false).await;
                socket
                    .write_all(&backend_message(b'R', &0u32.to_be_bytes()))
                    .await
                    .unwrap();
                socket
                    .write_all(&backend_message(b'Z', b"I"))
                    .await
                    .unwrap();

                assert_eq!(read_frontend_message(&mut socket, true).await, Some(b'Q'));
                socket
                    .write_all(&backend_message(b'C', b"LISTEN\0"))
                    .await
                    .unwrap();
                socket
                    .write_all(&backend_message(b'Z', b"I"))
                    .await
                    .unwrap();

                let mut notification = 1u32.to_be_bytes().to_vec();
                notification.extend_from_slice(format!("{CHANNEL}\0payload\0").as_bytes());
                socket
                    .write_all(&backend_message(b'A', &notification))
                    .await
                    .unwrap();
            }
        });
        let url = format!("postgres://indexer@{address}/indexer?sslmode=disable");
        (url, connections)
    }

    #[tokio::test]
    async fn waits_between_reconnects_while_the_database_is_unreachable() {
        let (url, connections) = flaky_postgres().await;
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy(&url)
            .unwrap();
        let mut listener = PgListener::connect_with(&pool).await.unwrap();
        listener.listen(CHANNEL).await.unwrap();
        let retry_delay = Duration::from_millis(100);

        let notification = recv_notification(&mut listener, retry_delay).await.unwrap();
        assert_eq!(notification.payload(), "payload");

        let next = recv_notification(&mut listener, retry_delay);
        let _ = tokio::time::timeout(Duration::from_secs(1), next).await;

        // 1 immediate attempt, then 1 attempt per pause: about 10 in 1 second.
        let reconnects = connections.load(Ordering::SeqCst) - 1;
        assert!(
            (5..=15).contains(&reconnects),
            "expected about 10 reconnect attempts in 1 second, got {reconnects}"
        );
    }
}
