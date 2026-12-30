// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! IPFS client for fetching subgraph manifests and verifying the files they link.
//!
//! When validating an RCA, we need to verify that the referenced subgraph
//! deployment actually exists and determine which network it indexes.
//! The subgraph deployment ID in the RCA is a bytes32 that maps to an IPFS
//! CIDv0 hash pointing to the subgraph manifest.
//!
//! # Manifest Structure
//!
//! Subgraph manifests are YAML files containing data source definitions.
//! We extract the `network` field to validate that this indexer supports
//! the chain the subgraph indexes, and every `file` link (the schema, each
//! mapping's WASM, each ABI) so those can be verified retrievable too:
//!
//! ```yaml
//! schema:
//!   file:
//!     /: /ipfs/Qm...      # <-- linked file, verified
//! dataSources:
//!   - network: mainnet    # <-- validated against supported networks
//!     mapping:
//!       file:
//!         /: /ipfs/Qm...  # <-- linked file, verified
//! ```
//!
//! Linked files are verified because graph-node resolves all of them at
//! deploy time, so a subgraph with any one missing can never be deployed,
//! and accepting its agreement leaves the indexer holding a paid obligation
//! it cannot serve. Only retrievability is checked: content is streamed,
//! counted against the size cap, and discarded.
//!
//! # Timeout, Retry, and Size Limits
//!
//! IPFS fetches get 2 attempts of 15 seconds each with a 2-second pause
//! between them, except a file over the size cap, which fails at once;
//! a fetch that succeeds at all almost always does so well
//! inside 15 seconds. Both attempts and the pause fit inside
//! `IPFS_PHASE_BUDGET`: 40 seconds for the manifest and its linked files
//! together, so validation answers inside the 60-second gRPC stream
//! timeout most reverse proxies default to. A proxy that kills the stream
//! turns a rejection into a dead call the payer cannot interpret, which is
//! worse than rejecting a slow-but-alive subgraph: rejections are not
//! persisted, so dipper resending gets a fresh validation, and that resend is
//! the retry mechanism for anything the budget cut off.
//!
//! Linked files are verified `IPFS_VERIFY_CONCURRENCY` at a time inside what remains of
//! the budget, floored at `IPFS_FILE_PHASE_FLOOR`: overall worst case 50 seconds. A
//! manifest linking more than `MAX_LINKED_FILES` files is rejected before any is fetched.
//!
//! Retries are also skipped when the service is busy: if more than 200
//! proposal requests are in flight (`IPFS_DURESS_THRESHOLD`) as a fetch
//! starts, that fetch gets a single attempt and no retries, freeing handler
//! slots faster under load.
//!
//! Dipper's gRPC timeout should be at least 80 seconds (50s + 30s buffer)
//! to avoid timing out while indexer-rs is still working.
//!
//! Every fetch, linked files included, is capped at `IPFS_MAX_MANIFEST_BYTES`
//! so a caller-supplied CID cannot force an unbounded download from
//! attacker-controlled content.
//!
//! # What This Proves
//!
//! Successfully fetching a manifest and verifying its linked files proves:
//! - The deployment ID maps to real content on IPFS
//! - The content is a valid, parseable subgraph manifest
//! - Every file the manifest links resolved on IPFS just now, so graph-node
//!   can be expected to deploy it
//!
//! What it does NOT prove:
//! - The subgraph is published on The Graph Network (GNS)
//! - The subgraph is not deprecated
//! - A grafted subgraph's base deployment is also retrievable (graft bases
//!   are not walked)
//!
//! Those checks are the indexer-agent's responsibility.

use std::{collections::HashSet, sync::Arc, time::Duration};

use anyhow::Context;
use async_trait::async_trait;
use derivative::Derivative;
use http_body_util::BodyExt;
use reqwest::{redirect, StatusCode, Url};
use serde::Deserialize;

use crate::{
    inflight::{self, InflightCounter},
    DipsError,
};

/// Timeout for a single IPFS fetch attempt. Fetches that succeed at all
/// almost always do so well inside this; longer waits mostly cover content
/// still propagating, which a later proposal resend handles better.
pub(crate) const IPFS_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Ceiling on all IPFS work for one proposal, manifest and linked files together,
/// sized so validation answers inside the 60-second gRPC stream timeout most
/// reverse proxies default to, which would turn a rejection into a dead call.
pub(crate) const IPFS_PHASE_BUDGET: Duration = Duration::from_secs(40);

/// Least time the linked-file phase gets even when the manifest fetch spent the
/// whole budget, so a slow manifest cannot starve it to zero.
pub(crate) const IPFS_FILE_PHASE_FLOOR: Duration = Duration::from_secs(10);

/// Most distinct files a manifest may link. Real manifests link a few dozen; the cap
/// bounds how much work 1 proposal can cause the indexer.
pub(crate) const MAX_LINKED_FILES: usize = 1_000;

/// Linked files verified at the same time, so 1 proposal cannot flood the IPFS node.
/// Real manifests link a few dozen, so 64 verifies a typical one all at once.
pub(crate) const IPFS_VERIFY_CONCURRENCY: usize = 64;

/// Maximum number of IPFS fetch attempts (1 initial + 1 retry), sized with
/// `IPFS_FETCH_TIMEOUT` so every attempt completes inside `IPFS_PHASE_BUDGET`.
const IPFS_MAX_ATTEMPTS: u32 = 2;

/// Delay before retrying a failed fetch attempt.
const IPFS_RETRY_BASE_DELAY: Duration = Duration::from_secs(2);

/// Upper bound on bytes read from a single manifest fetch. Real manifests are
/// tens of KB; this 25 MiB cap (aligned with Graph Node's default) bounds the
/// per-request bandwidth cost of a caller-chosen CID resolving to hostile content.
pub(crate) const IPFS_MAX_MANIFEST_BYTES: usize = 25 * 1024 * 1024;

/// When the in-flight request count exceeds this threshold, IPFS fetches get a
/// single attempt and no retries, freeing handler slots faster under load at
/// the cost of failing proposals whose one attempt hits a transient error.
pub(crate) const IPFS_DURESS_THRESHOLD: usize = 200;

/// Most bytes of a non-200 reply's body read for the local log. Kubo's JSON
/// errors fit well inside this; the rest of a longer body is never read.
const IPFS_ERROR_BODY_MAX_BYTES: usize = 1024;

/// Trailer in which Kubo reports an error it hit after it had started sending a file.
const KUBO_STREAM_ERROR_TRAILER: &str = "x-stream-error";

#[async_trait]
pub trait IpfsFetcher: Send + Sync + std::fmt::Debug {
    async fn fetch(&self, file: &str) -> Result<GraphManifest, DipsError>;

    /// Prove a manifest-linked file is retrievable; the content is discarded.
    async fn verify_file(&self, file: &str) -> Result<(), DipsError>;
}

#[async_trait]
impl<T: IpfsFetcher> IpfsFetcher for Arc<T> {
    async fn fetch(&self, file: &str) -> Result<GraphManifest, DipsError> {
        self.as_ref().fetch(file).await
    }

    async fn verify_file(&self, file: &str) -> Result<(), DipsError> {
        self.as_ref().verify_file(file).await
    }
}

/// Kubo RPC client for the one call DIPs makes, `cat`. HTTPS uses rustls and trusts
/// the host's root certificates plus the Mozilla roots built into the binary.
#[derive(Derivative)]
#[derivative(Debug)]
pub struct IpfsClient {
    #[derivative(Debug = "ignore")]
    http: reqwest::Client,
    /// The node's `/api/v0/cat` endpoint. Kept out of `Debug` because a
    /// configured URL can carry credentials.
    #[derivative(Debug = "ignore")]
    cat_url: Url,
    inflight: InflightCounter,
}

impl IpfsClient {
    pub fn new(url: &str, inflight: InflightCounter) -> anyhow::Result<Self> {
        let cat_url = kubo_cat_url(url)?;
        // reqwest reads the host's store but bundles no roots, so add Mozilla's. A host
        // without a CA bundle then still gets a client.
        let bundled_roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().map(|cert| {
            reqwest::Certificate::from_der(cert).expect("a bundled root certificate is DER")
        });
        let http = reqwest::Client::builder()
            .tls_backend_rustls()
            .tls_certs_merge(bundled_roots)
            // A redirect is a failed fetch, not something to follow.
            .redirect(redirect::Policy::none())
            // A fresh HTTP/1.1 connection for every fetch, so a connection the
            // node closed while it sat idle cannot fail an attempt.
            .http1_only()
            .pool_max_idle_per_host(0)
            // Reach the node directly even when HTTP(S)_PROXY is set for other traffic.
            .no_proxy()
            .build()
            .context("failed to build the IPFS HTTP client")?;
        Ok(Self {
            http,
            cat_url,
            inflight,
        })
    }

    pub(crate) fn max_attempts(&self) -> u32 {
        if inflight::snapshot(&self.inflight) > IPFS_DURESS_THRESHOLD {
            1
        } else {
            IPFS_MAX_ATTEMPTS
        }
    }
}

#[async_trait]
impl IpfsFetcher for IpfsClient {
    async fn fetch(&self, file: &str) -> Result<GraphManifest, DipsError> {
        self.with_retries(file, || self.fetch_with_timeout(file))
            .await
    }

    async fn verify_file(&self, file: &str) -> Result<(), DipsError> {
        self.with_retries(file, || self.verify_with_timeout(file))
            .await
    }
}

impl IpfsClient {
    /// Run one IPFS operation under the shared retry policy: up to
    /// `max_attempts()` tries with `IPFS_RETRY_BASE_DELAY` between them.
    async fn with_retries<T, F, Fut>(&self, file: &str, op: F) -> Result<T, DipsError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T, DipsError>>,
    {
        let mut last_error = None;
        let max_attempts = self.max_attempts();

        for attempt in 0..max_attempts {
            if attempt > 0 {
                let delay = IPFS_RETRY_BASE_DELAY * 2u32.pow(attempt - 1);
                tracing::debug!(
                    file = %file,
                    attempt = attempt + 1,
                    delay_ms = delay.as_millis(),
                    "Retrying IPFS fetch after backoff"
                );
                tokio::time::sleep(delay).await;
            }

            match op().await {
                Ok(value) => return Ok(value),
                Err(e) if cannot_change(&e) => {
                    tracing::warn!(file = %file, error = %e, "IPFS fetch failed for good, not retrying");
                    return Err(e);
                }
                Err(e) => {
                    tracing::warn!(
                        file = %file,
                        attempt = attempt + 1,
                        max_attempts,
                        error = %e,
                        "IPFS fetch attempt failed"
                    );
                    last_error = Some(e);
                }
            }
        }

        // All attempts failed
        Err(last_error.unwrap_or_else(|| {
            DipsError::SubgraphManifestUnavailable(format!("{file}: all attempts failed"))
        }))
    }
}

/// IPFS content never changes, so a file over the size cap is over it on every attempt.
/// A parse failure is still retried: a stream cut short can end without an error.
fn cannot_change(error: &DipsError) -> bool {
    matches!(error, DipsError::ManifestTooLarge { .. })
}

impl IpfsClient {
    /// Make the Kubo RPC `cat` call for `file` and return the reply once it is
    /// known to be a 200, for the caller to stream its body.
    async fn cat(&self, file: &str) -> Result<reqwest::Response, DipsError> {
        let response = self
            .http
            .post(self.cat_url.clone())
            .query(&[("arg", file)])
            .send()
            .await
            .map_err(|e| transport_error(file, e))?;

        let status = response.status();
        if status != StatusCode::OK {
            let reason = error_reason(response).await;
            tracing::warn!(file = %file, %status, reason = %reason, "IPFS node refused a call");
            // Only the status reaches the proposal's sender: a proxy in front of the node
            // can answer with its own page, naming hosts.
            return Err(DipsError::SubgraphManifestUnavailable(format!(
                "{file}: IPFS API returned {status}"
            )));
        }
        Ok(response)
    }

    /// Stream `file`, passing each chunk to `on_chunk`. Fails once the file passes the size
    /// cap, or if the node stops partway, which Kubo reports only in a trailer after a 200.
    async fn read_file(
        &self,
        file: &str,
        mut on_chunk: impl FnMut(&[u8]),
    ) -> Result<(), DipsError> {
        // Read by frame, since `Response::chunk` drops trailers.
        let mut body = reqwest::Body::from(self.cat(file).await?);
        let mut total: usize = 0;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|e| transport_error(file, e))?;
            if let Some(chunk) = frame.data_ref() {
                total += chunk.len();
                if total > IPFS_MAX_MANIFEST_BYTES {
                    return Err(DipsError::ManifestTooLarge {
                        file: file.to_string(),
                        limit_bytes: IPFS_MAX_MANIFEST_BYTES,
                    });
                }
                on_chunk(chunk);
            } else if let Some(reason) = frame
                .trailers_ref()
                .and_then(|trailers| trailers.get(KUBO_STREAM_ERROR_TRAILER))
            {
                tracing::warn!(file = %file, reason = ?reason, "IPFS node stopped partway through a file");
                return Err(DipsError::SubgraphManifestUnavailable(format!(
                    "{file}: the IPFS node stopped partway through the file"
                )));
            }
        }
        Ok(())
    }

    /// Fetch with timeout wrapper.
    async fn fetch_with_timeout(&self, file: &str) -> Result<GraphManifest, DipsError> {
        let fetch_future = async {
            let mut content: Vec<u8> = Vec::new();
            self.read_file(file, |chunk| content.extend_from_slice(chunk))
                .await?;

            let manifest: GraphManifest = serde_yaml::from_slice(&content)
                .map_err(|e| DipsError::InvalidSubgraphManifest(format!("{file}: {e}")))?;

            Ok(manifest)
        };

        tokio::time::timeout(IPFS_FETCH_TIMEOUT, fetch_future)
            .await
            .map_err(|_| {
                DipsError::SubgraphManifestUnavailable(format!(
                    "{file}: timeout after {}s",
                    IPFS_FETCH_TIMEOUT.as_secs()
                ))
            })?
    }

    /// Stream a linked file to prove it is retrievable, counting bytes against
    /// the cap and discarding them so peak memory is one chunk, not the file.
    async fn verify_with_timeout(&self, file: &str) -> Result<(), DipsError> {
        tokio::time::timeout(IPFS_FETCH_TIMEOUT, self.read_file(file, |_| ()))
            .await
            .map_err(|_| {
                DipsError::SubgraphManifestUnavailable(format!(
                    "{file}: timeout after {}s",
                    IPFS_FETCH_TIMEOUT.as_secs()
                ))
            })?
    }
}

/// The Kubo RPC `cat` endpoint of the node at `url`: its scheme, host and port
/// with the path `/api/v0/cat`. Any path, query or fragment on `url` is dropped.
fn kubo_cat_url(url: &str) -> anyhow::Result<Url> {
    // The URL stays out of these errors, since it can carry a password.
    let mut cat_url = Url::parse(url).context("invalid IPFS URL")?;
    anyhow::ensure!(
        matches!(cat_url.scheme(), "http" | "https"),
        "IPFS URL must start with http:// or https://"
    );
    cat_url.set_path("/api/v0/cat");
    cat_url.set_query(None);
    cat_url.set_fragment(None);
    Ok(cat_url)
}

/// A request that failed in transport. Its whole chain of causes goes to the local log, since
/// reqwest's own message leaves out why (refused, reset, TLS). The sender gets only the kind:
/// a cause can name hosts, such as a TLS error listing a certificate's names.
fn transport_error(file: &str, error: reqwest::Error) -> DipsError {
    use std::fmt::Write;

    let kind = if error.is_timeout() {
        "the IPFS node timed out"
    } else if error.is_connect() {
        "could not connect to the IPFS node"
    } else if error.is_body() || error.is_decode() {
        "the IPFS node's reply broke off"
    } else {
        "the request to the IPFS node failed"
    };
    let error = error.without_url();
    let mut cause = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(next) = source {
        // Writing to a String cannot fail.
        let _ = write!(cause, ": {next}");
        source = next.source();
    }
    tracing::warn!(file = %file, cause = %cause, "IPFS request failed");
    DipsError::SubgraphManifestUnavailable(format!("{file}: {kind}"))
}

/// Why the node refused a call, read from the start of its reply's body.
async fn error_reason(mut response: reqwest::Response) -> String {
    let mut body: Vec<u8> = Vec::new();
    let mut truncated = false;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let room = IPFS_ERROR_BODY_MAX_BYTES - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
                if chunk.len() >= room {
                    truncated = chunk.len() > room;
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => return format!("body unreadable ({})", e.without_url()),
        }
    }
    error_reason_from_body(&body, truncated)
}

/// The `Message` of Kubo's JSON error, `{"Message": "...", "Code": 0, "Type": "error"}`. Any
/// other body, such as a proxy's HTML page, is described by its size only.
fn error_reason_from_body(body: &[u8], truncated: bool) -> String {
    #[derive(Deserialize)]
    struct KuboError {
        #[serde(rename = "Message")]
        message: String,
    }

    if body.is_empty() {
        return "empty body".to_string();
    }
    if truncated {
        return format!("reply over {IPFS_ERROR_BODY_MAX_BYTES} bytes that is not a Kubo error");
    }
    match serde_json::from_slice::<KuboError>(body) {
        Ok(error) => error.message,
        Err(_) => format!("{}-byte reply that is not a Kubo error", body.len()),
    }
}

/// An IPFS link in a manifest: `file: { "/": "/ipfs/Qm..." }`.
#[derive(Default, Debug, Clone, PartialEq, Deserialize)]
pub struct FileLink {
    #[serde(rename = "/", default)]
    path: String,
}

#[derive(Default, Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AbiRef {
    #[serde(default)]
    file: Option<FileLink>,
}

#[derive(Default, Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Mapping {
    #[serde(default)]
    file: Option<FileLink>,
    #[serde(default)]
    abis: Vec<AbiRef>,
}

#[derive(Default, Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaRef {
    #[serde(default)]
    file: Option<FileLink>,
}

/// A template data source; unlike `DataSource` its network may be absent.
#[derive(Default, Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Template {
    #[serde(default)]
    mapping: Option<Mapping>,
}

#[derive(Default, Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataSource {
    network: String,
    #[serde(default)]
    mapping: Option<Mapping>,
}

#[derive(Default, Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphManifest {
    #[serde(default)]
    schema: Option<SchemaRef>,
    data_sources: Vec<DataSource>,
    #[serde(default)]
    templates: Vec<Template>,
}

impl GraphManifest {
    pub fn network(&self) -> Option<&str> {
        self.data_sources.first().map(|ds| ds.network.as_str())
    }

    /// Every file the manifest links (schema, mapping WASM, ABIs) as bare CIDs,
    /// deduplicated. graph-node resolves all of these at deploy time, so each
    /// must be retrievable for the subgraph to be deployable at all.
    pub fn linked_files(&self) -> Vec<&str> {
        let mappings = self
            .data_sources
            .iter()
            .filter_map(|ds| ds.mapping.as_ref())
            .chain(self.templates.iter().filter_map(|t| t.mapping.as_ref()));

        let schema_link = self.schema.iter().filter_map(|s| s.file.as_ref());
        let mapping_links = mappings.clone().filter_map(|m| m.file.as_ref());
        let abi_links = mappings
            .flat_map(|m| m.abis.iter())
            .filter_map(|a| a.file.as_ref());

        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for link in schema_link.chain(mapping_links).chain(abi_links) {
            let cid = link.path.strip_prefix("/ipfs/").unwrap_or(&link.path);
            if !cid.is_empty() && seen.insert(cid) {
                files.push(cid);
            }
        }
        files
    }
}

/// Mock IPFS fetcher for testing with configurable network, manifest links,
/// and files whose verification should fail as if gone from IPFS.
#[derive(Debug, Clone)]
pub struct MockIpfsFetcher {
    pub network: String,
    /// CIDs embedded in the returned manifest as ABI links.
    pub linked_files: Vec<String>,
    /// CIDs whose `verify_file` fails, as content gone from IPFS would.
    pub missing_files: Vec<String>,
}

impl MockIpfsFetcher {
    /// Creates a fetcher that returns a manifest with no network field.
    pub fn no_network() -> Self {
        Self {
            network: String::new(),
            ..Default::default()
        }
    }
}

/// Test IPFS fetcher that always fails.
#[derive(Debug, Clone, Default)]
pub struct FailingIpfsFetcher;

#[async_trait]
impl IpfsFetcher for FailingIpfsFetcher {
    async fn fetch(&self, file: &str) -> Result<GraphManifest, DipsError> {
        Err(DipsError::SubgraphManifestUnavailable(format!(
            "{file}: connection refused (test fetcher)"
        )))
    }

    async fn verify_file(&self, file: &str) -> Result<(), DipsError> {
        Err(DipsError::SubgraphManifestUnavailable(format!(
            "{file}: connection refused (test fetcher)"
        )))
    }
}

/// Test IPFS fetcher returning a manifest whose single data source has an
/// empty network field, to exercise the malformed-manifest path.
#[derive(Debug, Clone, Default)]
pub struct EmptyNetworkIpfsFetcher;

#[async_trait]
impl IpfsFetcher for EmptyNetworkIpfsFetcher {
    async fn fetch(&self, _file: &str) -> Result<GraphManifest, DipsError> {
        Ok(GraphManifest {
            data_sources: vec![DataSource {
                network: String::new(),
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    async fn verify_file(&self, _file: &str) -> Result<(), DipsError> {
        Ok(())
    }
}

impl Default for MockIpfsFetcher {
    fn default() -> Self {
        Self {
            network: "mainnet".to_string(),
            linked_files: vec![],
            missing_files: vec![],
        }
    }
}

#[async_trait]
impl IpfsFetcher for MockIpfsFetcher {
    async fn fetch(&self, _file: &str) -> Result<GraphManifest, DipsError> {
        if self.network.is_empty() {
            return Ok(GraphManifest::default());
        }
        Ok(GraphManifest {
            data_sources: vec![DataSource {
                network: self.network.clone(),
                mapping: Some(Mapping {
                    file: None,
                    abis: self
                        .linked_files
                        .iter()
                        .map(|f| AbiRef {
                            file: Some(FileLink { path: f.clone() }),
                        })
                        .collect(),
                }),
            }],
            ..Default::default()
        })
    }

    async fn verify_file(&self, file: &str) -> Result<(), DipsError> {
        if self.missing_files.iter().any(|f| f == file) {
            return Err(DipsError::SubgraphManifestUnavailable(format!(
                "{file}: not found (mock)"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use tracing_test::traced_test;
    use wiremock::{
        matchers::{method, path, query_param},
        Mock, MockBuilder, MockServer, ResponseTemplate,
    };

    use crate::{
        ipfs::{
            error_reason_from_body, DataSource, FailingIpfsFetcher, GraphManifest, IpfsClient,
            IpfsFetcher, MockIpfsFetcher, IPFS_DURESS_THRESHOLD, IPFS_FETCH_TIMEOUT,
            IPFS_FILE_PHASE_FLOOR, IPFS_MAX_ATTEMPTS, IPFS_MAX_MANIFEST_BYTES, IPFS_PHASE_BUDGET,
            IPFS_RETRY_BASE_DELAY,
        },
        DipsError,
    };

    const CID: &str = "QmSCM39NPLAjNQXsnkqq6H8z8KBi5YkfYyApPYLQbbC2kb";

    /// A client for the mock node with the in-flight count set to `inflight`.
    /// The `/ipfs/` path is there to show a configured path is dropped.
    fn client_for(server: &MockServer, inflight: usize) -> IpfsClient {
        let url = format!("{}/ipfs/", server.uri());
        IpfsClient::new(&url, Arc::new(AtomicUsize::new(inflight))).unwrap()
    }

    /// The Kubo RPC call the client makes for `cid`.
    fn kubo_cat(cid: &str) -> MockBuilder {
        Mock::given(method("POST"))
            .and(path("/api/v0/cat"))
            .and(query_param("arg", cid))
    }

    #[test]
    fn error_reason_keeps_only_the_message_of_a_kubo_error() {
        // Arrange
        let kubo = br#"{"Message":"merkledag: not found","Code":0,"Type":"error"}"#;
        let html = b"<html>502 Bad Gateway</html>";
        let long = [b'a'; 1024];

        // Act + Assert
        assert_eq!(error_reason_from_body(kubo, false), "merkledag: not found");
        assert_eq!(
            error_reason_from_body(html, false),
            "28-byte reply that is not a Kubo error"
        );
        assert_eq!(
            error_reason_from_body(&long, true),
            "reply over 1024 bytes that is not a Kubo error"
        );
        assert_eq!(error_reason_from_body(b"", false), "empty body");
    }

    #[test]
    fn bad_ipfs_url_errors_leave_the_url_out() {
        // Arrange: 1 URL that does not parse and 1 that is not HTTP, both holding a password.
        for url in ["http://user:secret@[::1", "mailto:user:secret@example.com"] {
            // Act
            let error = IpfsClient::new(url, Arc::new(AtomicUsize::new(0))).unwrap_err();

            // Assert
            assert!(!format!("{error:#}").contains("secret"), "{error:#}");
        }
    }

    #[test]
    fn only_http_and_https_ipfs_urls_are_accepted() {
        let new = |url| IpfsClient::new(url, Arc::new(AtomicUsize::new(0)));

        for url in ["file:///tmp", "ftp://ipfs.example", "ws://ipfs.example"] {
            let error = new(url).unwrap_err();
            assert!(error.to_string().contains("http://"), "{url}: {error:#}");
        }
        for url in ["http://ipfs.example:5001", "https://ipfs.example/ipfs/"] {
            assert!(new(url).is_ok(), "{url}");
        }
    }

    /// Builds the IPFS client. The next test runs this on its own, in a process that finds no
    /// CA certificates on the system.
    #[test]
    #[ignore = "run by client_builds_without_system_ca_certificates"]
    fn build_client_without_system_ca_certificates() {
        IpfsClient::new("https://ipfs.example.com/", Arc::new(AtomicUsize::new(0))).unwrap();
    }

    /// A host or image without a CA bundle must still get an IPFS client, as the service's
    /// other HTTP clients do.
    #[test]
    fn client_builds_without_system_ca_certificates() {
        // Arrange: this test binary again, in a child process so the empty CA settings stay there.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "ipfs::test::build_client_without_system_ca_certificates",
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

    #[tokio::test]
    async fn fetch_and_verify_read_the_file_through_kubo_cat() {
        // Arrange
        let server = MockServer::start().await;
        kubo_cat(CID)
            .respond_with(ResponseTemplate::new(200).set_body_string(MANIFEST))
            .expect(2)
            .mount(&server)
            .await;
        let client = client_for(&server, 0);

        // Act
        let manifest = client.fetch(CID).await.unwrap();
        let verified = client.verify_file(CID).await;

        // Assert
        assert_eq!(manifest.network(), Some("scroll"));
        assert!(verified.is_ok(), "{verified:?}");
        server.verify().await;
    }

    #[tokio::test]
    async fn fetch_and_verify_stop_one_byte_past_the_size_cap() {
        // Arrange: above the duress threshold each call makes 1 attempt, which
        // keeps the retry pause out of this test.
        let server = MockServer::start().await;
        let over_cap = vec![b'a'; IPFS_MAX_MANIFEST_BYTES + 1];
        kubo_cat("QmAtCap")
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(vec![b'a'; IPFS_MAX_MANIFEST_BYTES]),
            )
            .expect(1)
            .mount(&server)
            .await;
        kubo_cat("QmOverCap")
            .respond_with(ResponseTemplate::new(200).set_body_bytes(over_cap))
            .expect(2)
            .mount(&server)
            .await;
        let client = client_for(&server, IPFS_DURESS_THRESHOLD + 1);

        // Act
        let at_cap = client.verify_file("QmAtCap").await;
        let fetched_over_cap = client.fetch("QmOverCap").await;
        let verified_over_cap = client.verify_file("QmOverCap").await;

        // Assert
        assert!(at_cap.is_ok(), "{at_cap:?}");
        for result in [fetched_over_cap.map(|_| ()), verified_over_cap] {
            assert!(
                matches!(
                    &result,
                    Err(DipsError::ManifestTooLarge { file, limit_bytes })
                        if file == "QmOverCap" && *limit_bytes == IPFS_MAX_MANIFEST_BYTES
                ),
                "{result:?}"
            );
        }
        server.verify().await;
    }

    #[tokio::test]
    #[traced_test]
    async fn non_200_reply_is_unavailable_with_its_status_and_is_retried() {
        // Arrange
        let server = MockServer::start().await;
        kubo_cat(CID)
            .respond_with(
                ResponseTemplate::new(500).set_body_string(
                    r#"{"Message":"merkledag: not found","Code":0,"Type":"error"}"#,
                ),
            )
            .expect(IPFS_MAX_ATTEMPTS as u64)
            .mount(&server)
            .await;
        let client = client_for(&server, 0);

        // Act
        let result = client.fetch(CID).await;

        // Assert
        let Err(DipsError::SubgraphManifestUnavailable(message)) = result else {
            panic!("expected SubgraphManifestUnavailable, got {result:?}");
        };
        assert!(message.starts_with(CID), "{message}");
        assert!(message.contains("500 Internal Server Error"), "{message}");
        // Kubo's reason goes to the local log only, not to the proposal's sender.
        assert!(!message.contains("merkledag"), "{message}");
        assert!(logs_contain("merkledag: not found"));
        server.verify().await;
    }

    #[tokio::test]
    #[traced_test]
    async fn a_proxy_error_page_reaches_neither_the_sender_nor_the_log() {
        // Arrange: a proxy in front of the node answers with its own page, naming a host.
        let page = "<html><h1>502 Bad Gateway</h1>upstream ipfs-0.internal:5001</html>";
        let server = MockServer::start().await;
        kubo_cat(CID)
            .respond_with(ResponseTemplate::new(502).set_body_string(page))
            .expect(1)
            .mount(&server)
            .await;
        let client = client_for(&server, IPFS_DURESS_THRESHOLD + 1);

        // Act
        let result = client.verify_file(CID).await;

        // Assert
        let Err(DipsError::SubgraphManifestUnavailable(message)) = result else {
            panic!("expected SubgraphManifestUnavailable, got {result:?}");
        };
        assert!(message.contains("502 Bad Gateway"), "{message}");
        assert!(!message.contains("ipfs-0.internal"), "{message}");
        assert!(!logs_contain("ipfs-0.internal"));
        assert!(logs_contain(&format!(
            "{}-byte reply that is not a Kubo error",
            page.len()
        )));
        server.verify().await;
    }

    #[tokio::test]
    async fn redirect_is_a_failed_fetch_and_is_not_followed() {
        // Arrange: 1 attempt under duress, so the cat call is expected exactly once.
        let server = MockServer::start().await;
        kubo_cat(CID)
            .respond_with(
                ResponseTemplate::new(307).insert_header("location", "/elsewhere/api/v0/cat"),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/elsewhere/api/v0/cat"))
            .respond_with(ResponseTemplate::new(200).set_body_string(MANIFEST))
            .expect(0)
            .mount(&server)
            .await;
        let client = client_for(&server, IPFS_DURESS_THRESHOLD + 1);

        // Act
        let result = client.fetch(CID).await;

        // Assert
        assert!(
            matches!(&result, Err(DipsError::SubgraphManifestUnavailable(m)) if m.contains("307")),
            "{result:?}"
        );
        server.verify().await;
    }

    #[tokio::test]
    #[traced_test]
    async fn connection_failure_tells_the_sender_its_kind_and_logs_its_cause() {
        // Arrange: a port nothing listens on once its listener is dropped.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("http://127.0.0.1:{port}/ipfs/");
        let client =
            IpfsClient::new(&url, Arc::new(AtomicUsize::new(IPFS_DURESS_THRESHOLD + 1))).unwrap();

        // Act
        let result = client.verify_file(CID).await;

        // Assert
        let Err(DipsError::SubgraphManifestUnavailable(message)) = result else {
            panic!("expected SubgraphManifestUnavailable, got {result:?}");
        };
        assert!(!message.contains("127.0.0.1"), "{message}");
        assert!(message.contains("could not connect"), "{message}");
        // The causes can name hosts, such as a TLS error listing a certificate's names.
        assert!(!message.contains("refused"), "{message}");
        assert!(logs_contain("Connection refused"));
    }

    /// The URL of a node that answers every call with 200 and part of a file, then reports in a
    /// trailer that it could not send the rest. The mock server cannot send trailers.
    async fn node_that_stops_partway() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let part = "dataSources:\n  - network: scroll\n";
        let reply = format!(
            "HTTP/1.1 200 OK\r\nTrailer: X-Stream-Error\r\nTransfer-Encoding: chunked\r\n\r\n\
             {:x}\r\n{part}\r\n0\r\nX-Stream-Error: block was not found\r\n\r\n",
            part.len()
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0; 4096];
                let _ = stream.read(&mut request).await.unwrap();
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        url
    }

    #[tokio::test]
    #[traced_test]
    async fn a_file_the_node_stops_sending_partway_is_a_failed_fetch() {
        // Arrange: the part that arrives is a valid manifest on its own.
        let url = node_that_stops_partway().await;
        let client =
            IpfsClient::new(&url, Arc::new(AtomicUsize::new(IPFS_DURESS_THRESHOLD + 1))).unwrap();

        // Act
        let fetched = client.fetch(CID).await.map(|_| ());
        let verified = client.verify_file(CID).await;

        // Assert
        for result in [fetched, verified] {
            let Err(DipsError::SubgraphManifestUnavailable(message)) = result else {
                panic!("expected SubgraphManifestUnavailable, got {result:?}");
            };
            assert!(message.contains("stopped partway"), "{message}");
            assert!(!message.contains("block was not found"), "{message}");
        }
        assert!(logs_contain("block was not found"));
    }

    #[test]
    fn ipfs_worst_case_fits_default_proxy_timeouts() {
        // Budget plus the file-phase floor is the phase's true worst case; 60s is
        // the gRPC stream timeout nginx and friends default to, and 50s leaves
        // margin for the non-IPFS validation steps around it.
        assert!(IPFS_PHASE_BUDGET + IPFS_FILE_PHASE_FLOOR <= std::time::Duration::from_secs(50));
    }

    #[test]
    fn retry_schedule_fits_inside_phase_budget() {
        // Every attempt must be able to run to its own timeout, backoff pauses
        // included, before the phase budget cuts the whole fetch off; otherwise
        // later attempts exist in the code but can never complete in practice.
        let attempts = IPFS_FETCH_TIMEOUT * IPFS_MAX_ATTEMPTS;
        let backoff: std::time::Duration = (1..IPFS_MAX_ATTEMPTS)
            .map(|attempt| IPFS_RETRY_BASE_DELAY * 2u32.pow(attempt - 1))
            .sum();
        assert!(attempts + backoff <= IPFS_PHASE_BUDGET);
    }

    #[test]
    fn test_deserialize_manifest() {
        // Arrange
        let yaml = MANIFEST;

        // Act
        let manifest: GraphManifest = serde_yaml::from_str(yaml).unwrap();

        // Assert
        assert_eq!(manifest.network(), Some("scroll"));
        assert_eq!(manifest.data_sources.len(), 2);
        assert_eq!(manifest.templates.len(), 1);
    }

    #[test]
    fn test_linked_files_extraction() {
        // Arrange
        let manifest: GraphManifest = serde_yaml::from_str(MANIFEST).unwrap();

        // Act
        let files = manifest.linked_files();

        // Assert: schema first, then mapping files (data sources, then
        // templates), then ABI files in the same order; the Factory ABI
        // appears twice in the manifest and must be deduplicated.
        assert_eq!(
            files,
            vec![
                "QmSCM39NPLAjNQXsnkqq6H8z8KBi5YkfYyApPYLQbbC2kb",
                "Qmbj3ituUaFRnTuahJ8yCG9GPiPqsRYq2T7umucZzPpLFn",
                "QmcWrYawVufpST4u2Ed8Jz6jxFFaYXxERGwqstrpniY8C5",
                "QmPtcuzBcWWBGXFKGdfUgqZLJov4c4Crt85ANbER2eHdCb",
                "QmTU8eKx6pCgtff6Uvc7srAwR8BPiM3jTMBw9ahrXBjRzY",
                "QmaxxqQ7xzbGDPWu184uoq2g5sofazB9B9tEDrpPjmRZ8q",
                "QmULRc8Ac1J6YFy11z7JRpyThb6f7nmL5mMTQvN7LKj2Vy",
                "QmXuTbDkNrN27VydxbS2huvKRk62PMgUTdPDWkxcr2w7j2",
            ]
        );
    }

    #[test]
    fn test_linked_files_empty_manifest() {
        // Arrange: no schema, no mappings, nothing linked.
        let manifest = GraphManifest::default();

        // Act + Assert
        assert!(manifest.linked_files().is_empty());
    }

    #[tokio::test]
    async fn test_mock_fetcher_embeds_links_and_fails_missing_files() {
        // Arrange
        let fetcher = MockIpfsFetcher {
            linked_files: vec!["QmPresent".to_string(), "QmGone".to_string()],
            missing_files: vec!["QmGone".to_string()],
            ..Default::default()
        };

        // Act
        let manifest = fetcher.fetch("QmSomeHash").await.unwrap();

        // Assert
        assert_eq!(manifest.linked_files(), vec!["QmPresent", "QmGone"]);
        assert!(fetcher.verify_file("QmPresent").await.is_ok());
        assert!(matches!(
            fetcher.verify_file("QmGone").await,
            Err(crate::DipsError::SubgraphManifestUnavailable(_))
        ));
    }

    #[test]
    fn test_manifest_network_extraction() {
        // Arrange
        let manifest = GraphManifest {
            data_sources: vec![DataSource {
                network: "mainnet".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };

        // Act
        let network = manifest.network();

        // Assert
        assert_eq!(network, Some("mainnet"));
    }

    #[test]
    fn test_manifest_network_empty_sources() {
        // Arrange
        let manifest = GraphManifest::default();

        // Act
        let network = manifest.network();

        // Assert
        assert_eq!(network, None);
    }

    #[tokio::test]
    async fn test_mock_ipfs_fetcher_default() {
        // Arrange
        let fetcher = MockIpfsFetcher::default();

        // Act
        let manifest = fetcher.fetch("QmSomeHash").await.unwrap();

        // Assert
        assert_eq!(manifest.network(), Some("mainnet"));
    }

    #[tokio::test]
    async fn test_mock_ipfs_fetcher_custom_network() {
        // Arrange
        let fetcher = MockIpfsFetcher {
            network: "arbitrum-one".to_string(),
            ..Default::default()
        };

        // Act
        let manifest = fetcher.fetch("QmSomeHash").await.unwrap();

        // Assert
        assert_eq!(manifest.network(), Some("arbitrum-one"));
    }

    #[tokio::test]
    async fn test_mock_ipfs_fetcher_no_network() {
        // Arrange
        let fetcher = MockIpfsFetcher::no_network();

        // Act
        let manifest = fetcher.fetch("QmSomeHash").await.unwrap();

        // Assert
        assert_eq!(manifest.network(), None);
    }

    #[tokio::test]
    async fn test_failing_ipfs_fetcher() {
        // Arrange
        let fetcher = FailingIpfsFetcher;

        // Act
        let result = fetcher.fetch("QmSomeHash").await;

        // Assert
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            matches!(err, crate::DipsError::SubgraphManifestUnavailable(_)),
            "Expected SubgraphManifestUnavailable, got: {:?}",
            err
        );
    }

    const MANIFEST: &str = "
dataSources:
  - kind: ethereum/contract
    mapping:
      abis:
        - file:
            /: /ipfs/QmTU8eKx6pCgtff6Uvc7srAwR8BPiM3jTMBw9ahrXBjRzY
          name: Factory
      apiVersion: 0.0.6
      entities: []
      eventHandlers:
        - event: >-
            PoolCreated(indexed address,indexed address,indexed
            uint24,int24,address)
          handler: handlePoolCreated
      file:
        /: /ipfs/Qmbj3ituUaFRnTuahJ8yCG9GPiPqsRYq2T7umucZzPpLFn
      kind: ethereum/events
      language: wasm/assemblyscript
    name: Factory
    network: scroll
    source:
      abi: Factory
      address: '0x46B3fDF7b5CDe91Ac049936bF0bDb12c5d22202e'
      startBlock: 82522
  - kind: ethereum/contract
    mapping:
      abis:
        - file:
            /: /ipfs/QmaxxqQ7xzbGDPWu184uoq2g5sofazB9B9tEDrpPjmRZ8q
          name: NonfungiblePositionManager

      apiVersion: 0.0.6
      entities: []
      eventHandlers:
        - event: 'IncreaseLiquidity(indexed uint256,uint128,uint256,uint256)'
          handler: handleIncreaseLiquidity
      file:
        /: /ipfs/QmcWrYawVufpST4u2Ed8Jz6jxFFaYXxERGwqstrpniY8C5
      kind: ethereum/events
      language: wasm/assemblyscript
    name: NonfungiblePositionManager
    network: scroll
    source:
      abi: NonfungiblePositionManager
      address: '0x0389879e0156033202C44BF784ac18fC02edeE4f'
      startBlock: 82597
features:
  - nonFatalErrors
schema:
  file:
    /: /ipfs/QmSCM39NPLAjNQXsnkqq6H8z8KBi5YkfYyApPYLQbbC2kb
specVersion: 0.0.4
templates:
  - kind: ethereum/contract
    mapping:
      abis:
        - file:
            /: /ipfs/QmULRc8Ac1J6YFy11z7JRpyThb6f7nmL5mMTQvN7LKj2Vy
          name: Pool
        - file:
            /: /ipfs/QmTU8eKx6pCgtff6Uvc7srAwR8BPiM3jTMBw9ahrXBjRzY
          name: Factory
        - file:
            /: /ipfs/QmXuTbDkNrN27VydxbS2huvKRk62PMgUTdPDWkxcr2w7j2
          name: ERC20
      apiVersion: 0.0.6
      entities: []
      eventHandlers:
        - event: 'Initialize(uint160,int24)'
          handler: handleInitialize
        - event: >-
            Swap(indexed address,indexed
            address,int256,int256,uint160,uint128,int24)
          handler: handleSwap
        - event: >-
            Mint(address,indexed address,indexed int24,indexed
            int24,uint128,uint256,uint256)
          handler: handleMint
        - event: >-
            Burn(indexed address,indexed int24,indexed
            int24,uint128,uint256,uint256)
          handler: handleBurn
        - event: >-
            Flash(indexed address,indexed
            address,uint256,uint256,uint256,uint256)
          handler: handleFlash
        - event: >-
            Collect(indexed address,address,indexed int24,indexed
            int24,uint128,uint128)
          handler: handlePoolCollect
        - event: 'CollectProtocol(indexed address,indexed address,uint128,uint128)'
          handler: handleProtocolCollect
        - event: 'SetFeeProtocol(uint8,uint8,uint8,uint8)'
          handler: handleSetProtocolFee
      file:
        /: /ipfs/QmPtcuzBcWWBGXFKGdfUgqZLJov4c4Crt85ANbER2eHdCb
      kind: ethereum/events
      language: wasm/assemblyscript
    name: Pool
    network: scroll
    source:
      abi: Pool

    ";

    #[test]
    fn max_attempts_uses_full_budget_below_threshold() {
        // Arrange
        let inflight = Arc::new(AtomicUsize::new(0));
        let client = IpfsClient::new("http://localhost:5001", inflight.clone()).unwrap();

        // Act + Assert
        assert_eq!(client.max_attempts(), IPFS_MAX_ATTEMPTS);

        // Right at the threshold still counts as below, because the check is `>`.
        inflight.store(IPFS_DURESS_THRESHOLD, Ordering::Relaxed);
        assert_eq!(client.max_attempts(), IPFS_MAX_ATTEMPTS);
    }

    #[test]
    fn max_attempts_drops_to_one_above_threshold() {
        // Arrange
        let inflight = Arc::new(AtomicUsize::new(IPFS_DURESS_THRESHOLD + 1));
        let client = IpfsClient::new("http://localhost:5001", inflight.clone()).unwrap();

        // Act + Assert
        assert_eq!(client.max_attempts(), 1);

        // And recovers when the counter falls back.
        inflight.store(0, Ordering::Relaxed);
        assert_eq!(client.max_attempts(), IPFS_MAX_ATTEMPTS);
    }

    #[tokio::test(start_paused = true)]
    async fn with_retries_does_not_retry_a_file_over_the_size_cap() {
        // Arrange: IPFS content never changes, so a file over the cap is over it every time.
        let client =
            IpfsClient::new("http://localhost:5001", Arc::new(AtomicUsize::new(0))).unwrap();
        let attempts = &AtomicUsize::new(0);

        // Act
        let result: Result<(), _> = client
            .with_retries("QmBig", || async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(crate::DipsError::ManifestTooLarge {
                    file: "QmBig".to_string(),
                    limit_bytes: crate::ipfs::IPFS_MAX_MANIFEST_BYTES,
                })
            })
            .await;

        // Assert
        assert!(result.is_err());
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "{result:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn with_retries_retries_a_failure_that_may_pass_later() {
        // Arrange: a stream cut short can end without an error, so the manifest that
        // failed to parse may parse in full on the next attempt.
        let client =
            IpfsClient::new("http://localhost:5001", Arc::new(AtomicUsize::new(0))).unwrap();
        let may_pass: [fn() -> crate::DipsError; 2] = [
            || crate::DipsError::SubgraphManifestUnavailable("QmFile: timeout".to_string()),
            || crate::DipsError::InvalidSubgraphManifest("QmFile: cut short".to_string()),
        ];

        for make_error in may_pass {
            let attempts = &AtomicUsize::new(0);

            // Act
            let result: Result<(), _> = client
                .with_retries("QmFile", || async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    Err(make_error())
                })
                .await;

            // Assert
            assert!(result.is_err());
            assert_eq!(
                attempts.load(Ordering::SeqCst),
                IPFS_MAX_ATTEMPTS as usize,
                "{result:?}"
            );
        }
    }
}
