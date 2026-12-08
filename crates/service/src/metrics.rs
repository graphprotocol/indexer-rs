// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::{net::SocketAddr, sync::LazyLock};

use axum::{routing::get, serve, Router};
use prometheus::{
    register_counter_vec, register_histogram, register_histogram_vec, register_int_counter,
    register_int_gauge, CounterVec, Histogram, HistogramVec, IntCounter, IntGauge, TextEncoder,
};
use reqwest::StatusCode;
use tokio::net::TcpListener;

/// Metric registered in global registry for
/// indexer query handler
///
/// Labels: "deployment", "allocation", "sender"
pub static HANDLER_HISTOGRAM: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        "indexer_query_handler_seconds",
        "Histogram for default indexer query handler",
        &["deployment", "allocation", "sender", "status_code"]
    )
    .unwrap()
});

/// Metric registered in global registry for
/// Failed receipt checks
///
/// Labels: "deployment", "allocation", "sender"
pub static FAILED_RECEIPT: LazyLock<CounterVec> = LazyLock::new(|| {
    register_counter_vec!(
        "indexer_receipt_failed_total",
        "Failed receipt checks",
        &["deployment", "allocation", "sender"]
    )
    .unwrap()
});

/// Buckets from 1 ms to the 5-second receipt store bound
const RECEIPT_STORE_BUCKETS: [f64; 12] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
];

/// Time a paid query waits for its receipt to be stored
///
/// Labels: "outcome" (ok, timeout or error)
pub static RECEIPT_STORE_SECONDS: LazyLock<HistogramVec> = LazyLock::new(|| {
    register_histogram_vec!(
        "indexer_receipt_store_seconds",
        "Time a paid query waits for its receipt to be stored",
        &["outcome"],
        RECEIPT_STORE_BUCKETS.to_vec()
    )
    .unwrap()
});

/// Receipts queued for the writer
pub static RECEIPT_STORE_QUEUE_DEPTH: LazyLock<IntGauge> = LazyLock::new(|| {
    register_int_gauge!(
        "indexer_receipt_store_queue_depth",
        "Receipts queued for the writer"
    )
    .unwrap()
});

/// Duration of each receipt INSERT attempt
pub static RECEIPT_INSERT_SECONDS: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(
        "indexer_receipt_insert_seconds",
        "Duration of each receipt INSERT attempt",
        RECEIPT_STORE_BUCKETS.to_vec()
    )
    .unwrap()
});

/// Receipts in each INSERT attempt
pub static RECEIPT_INSERT_BATCH_SIZE: LazyLock<Histogram> = LazyLock::new(|| {
    register_histogram!(
        "indexer_receipt_insert_batch_size",
        "Receipts in each INSERT attempt",
        vec![1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0]
    )
    .unwrap()
});

/// Failed receipt writes that are retried
pub static RECEIPT_STORE_RETRIES: LazyLock<IntCounter> = LazyLock::new(|| {
    register_int_counter!(
        "indexer_receipt_store_retries_total",
        "Failed receipt writes that are retried"
    )
    .unwrap()
});

pub fn serve_metrics(host_and_port: SocketAddr) {
    tracing::info!(address = %host_and_port, "Serving prometheus metrics");

    tokio::spawn(async move {
        let router = Router::new().route(
            "/metrics",
            get(|| async {
                let metric_families = prometheus::gather();
                let encoder = TextEncoder::new();

                match encoder.encode_to_string(&metric_families) {
                    Ok(s) => (StatusCode::OK, s),
                    Err(e) => {
                        tracing::error!(error = %e, "Error encoding metrics");
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("Error encoding metrics: {e}"),
                        )
                    }
                }
            }),
        );

        serve(
            TcpListener::bind(host_and_port)
                .await
                .expect("Failed to bind to metrics port"),
            router.into_make_service(),
        )
        .await
        .expect("Failed to serve metrics")
    });
}
