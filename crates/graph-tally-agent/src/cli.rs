// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! # Cli
//! Simple [clap] implementation of our Cli.

use std::path::PathBuf;

use clap::Parser;
use indexer_config::{Config as IndexerConfig, ConfigPrefix};

/// A [clap::Parser] that contains the path to the configuration
#[derive(Parser)]
#[command(version)]
pub struct Cli {
    /// Path to the configuration file.
    /// See https://github.com/graphprotocol/indexer-rs/tree/main/crates/config for examples.
    #[arg(long, value_name = "FILE", verbatim_doc_comment)]
    pub config: Option<PathBuf>,
}

/// Helper function that parses the Cli and uses the provided arguments to return a [IndexerConfig]
pub fn get_config() -> anyhow::Result<IndexerConfig> {
    let cli = Cli::parse();
    let config =
        IndexerConfig::parse(ConfigPrefix::GraphTallyAgent, cli.config.as_ref()).map_err(|e| {
            tracing::error!(
                "Invalid configuration file `{}`: {}, if a value is missing you can also use \
                --config to fill the rest of the values",
                cli.config.unwrap_or_default().display(),
                e
            );
            anyhow::anyhow!(e)
        })?;

    Ok(config)
}
