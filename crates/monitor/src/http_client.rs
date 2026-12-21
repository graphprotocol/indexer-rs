// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! The HTTP client settings the indexer service and graph-tally-agent share.

use std::sync::LazyLock;

use reqwest::{Certificate, ClientBuilder};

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
pub fn http_client_builder() -> ClientBuilder {
    reqwest::Client::builder().tls_certs_merge(BUNDLED_ROOTS.iter().cloned())
}
