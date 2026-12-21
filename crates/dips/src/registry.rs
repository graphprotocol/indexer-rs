// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! Test helpers for the network registry. RCA validation never uses the registry to decide
//! whether a network is allowed (that comes from the indexer's `supported_networks` plus a
//! configured price); it reads the registry afterwards to resolve a chain ID for logging.
//!
//! That describes how the registry is read per proposal, not how load-bearing it is at boot:
//! the service downloads it when DIPs starts and a failed download aborts DIPs initialisation.

use graph_networks_registry::NetworksRegistry;

/// Minimal registry containing "mainnet" and "hardhat" for use in unit tests.
pub fn test_registry() -> NetworksRegistry {
    use graph_networks_registry::{Network, NetworkType, Services};

    NetworksRegistry {
        schema: "".to_string(),
        description: "".to_string(),
        networks: vec![
            Network {
                aliases: None,
                api_urls: None,
                caip2_id: "eip155:1".to_string(),
                docs_url: None,
                explorer_urls: None,
                firehose: None,
                full_name: "".to_string(),
                graph_node: None,
                icon: None,
                id: "mainnet".to_string(),
                indexer_docs_urls: None,
                issuance_rewards: false,
                native_token: None,
                network_type: NetworkType::Mainnet,
                relations: None,
                rpc_urls: None,
                second_name: None,
                services: Services {
                    firehose: None,
                    subgraphs: None,
                    substreams: None,
                    token_api: None,
                },
                short_name: "mainnet".to_string(),
                token_api: None,
            },
            Network {
                aliases: None,
                api_urls: None,
                caip2_id: "eip155:1337".to_string(),
                docs_url: None,
                explorer_urls: None,
                firehose: None,
                full_name: "".to_string(),
                graph_node: None,
                icon: None,
                id: "hardhat".to_string(),
                indexer_docs_urls: None,
                issuance_rewards: false,
                native_token: None,
                network_type: NetworkType::Mainnet,
                relations: None,
                rpc_urls: None,
                second_name: None,
                services: Services {
                    firehose: None,
                    subgraphs: None,
                    substreams: None,
                    token_api: None,
                },
                short_name: "hardhat".to_string(),
                token_api: None,
            },
        ],
        title: "".to_string(),
        updated_at: "".to_string(),
        version: "".to_string(),
    }
}
