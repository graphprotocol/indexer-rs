// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;
use std::collections::BTreeMap;
use tokio::sync::watch;

/// State for the /dips/info endpoint. `Failed` covers a DIPs that failed to start or whose
/// server stopped later, and carries no detail: the cause can include the operator's RPC
/// endpoint (which may embed credentials), so it stays in logs and metrics only.
#[derive(Clone, Debug)]
pub enum DipsInfoState {
    Available {
        min_grt_per_30_days: BTreeMap<String, String>,
        min_grt_per_billion_entities_per_30_days: String,
    },
    Failed,
}

#[derive(Serialize)]
pub struct DipsInfoPricing {
    pub min_grt_per_30_days: BTreeMap<String, String>,
    pub min_grt_per_billion_entities_per_30_days: String,
}

#[derive(Serialize)]
pub struct DipsInfoResponse {
    pub pricing: DipsInfoPricing,
    pub supported_networks: Vec<String>,
}

#[derive(Serialize)]
pub struct DipsInfoUnavailable {
    pub status: &'static str,
    pub error: &'static str,
}

pub async fn dips_info(State(state): State<watch::Receiver<DipsInfoState>>) -> Response {
    let state = state.borrow().clone();
    match state {
        DipsInfoState::Available {
            min_grt_per_30_days,
            min_grt_per_billion_entities_per_30_days,
        } => {
            let supported_networks: Vec<String> = min_grt_per_30_days.keys().cloned().collect();

            Json(DipsInfoResponse {
                pricing: DipsInfoPricing {
                    min_grt_per_30_days,
                    min_grt_per_billion_entities_per_30_days,
                },
                supported_networks,
            })
            .into_response()
        }
        DipsInfoState::Failed => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(DipsInfoUnavailable {
                status: "unavailable",
                error: "DIPs is not running; check the indexer-service logs",
            }),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_dips_info_available_returns_pricing() {
        // Arrange
        let state = DipsInfoState::Available {
            min_grt_per_30_days: BTreeMap::from([("mainnet".to_string(), "450".to_string())]),
            min_grt_per_billion_entities_per_30_days: "200".to_string(),
        };

        // Act
        let response = dips_info(State(watch::channel(state).1)).await;

        // Assert
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_dips_info_failed_returns_service_unavailable() {
        // Arrange
        let state = DipsInfoState::Failed;

        // Act
        let response = dips_info(State(watch::channel(state).1)).await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// A DIPs server that stops after starting must stop being advertised as available.
    #[tokio::test]
    async fn test_dips_info_reports_unavailable_once_dips_stops() {
        // Arrange
        let (state_tx, state_rx) = watch::channel(DipsInfoState::Available {
            min_grt_per_30_days: BTreeMap::from([("mainnet".to_string(), "450".to_string())]),
            min_grt_per_billion_entities_per_30_days: "200".to_string(),
        });

        // Act
        state_tx.send_replace(DipsInfoState::Failed);
        let response = dips_info(State(state_rx)).await;

        // Assert
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
