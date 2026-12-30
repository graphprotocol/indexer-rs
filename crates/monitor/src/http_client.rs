// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! The HTTP client settings the indexer service and graph-tally-agent share.

use std::{sync::LazyLock, time::Duration};

use reqwest::{Certificate, ClientBuilder};

/// How long a request may take unless the caller sets its own timeout.
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Mozilla's root certificates, built into the binary.
static BUNDLED_ROOTS: LazyLock<Vec<Certificate>> = LazyLock::new(|| {
    webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .map(|cert| Certificate::from_der(cert).expect("a bundled root certificate is DER"))
        .collect()
});

/// Starts an HTTP client that trusts Mozilla's root certificates, built into the binary, as well
/// as the host's CA certificates. A host without a CA bundle can then still build the client and
/// reach https URLs signed by a public CA.
///
/// A request fails after [`DEFAULT_REQUEST_TIMEOUT`], so that a stalled connection cannot block
/// its caller forever. [`ClientBuilder::timeout`] overrides it.
pub fn http_client_builder() -> ClientBuilder {
    reqwest::Client::builder()
        .tls_certs_merge(BUNDLED_ROOTS.iter().cloned())
        .timeout(DEFAULT_REQUEST_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_request_that_is_never_answered_times_out() {
        // Connections are accepted by the OS, but nothing ever replies.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let client = http_client_builder().no_proxy().build().unwrap();

        let response = tokio::time::timeout(Duration::from_secs(3600), client.get(url).send())
            .await
            .expect("the client has no request timeout");

        assert!(response.unwrap_err().is_timeout());
    }
}
