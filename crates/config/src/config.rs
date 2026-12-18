// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    num::{NonZeroU64, NonZeroUsize},
    path::PathBuf,
    time::Duration,
};

use bigdecimal::{BigDecimal, ToPrimitive};
use bip39::Mnemonic;
use figment::{
    providers::{Env, Format, Serialized, Toml},
    value::Dict,
    Figment,
};
use ipnet::{IpNet, Ipv4Net};
use regex::Regex;
use serde::{Deserialize, Deserializer};
use serde_repr::Deserialize_repr;
use serde_with::{serde_as, DurationSecondsWithFrac};
use thegraph_core::{
    alloy::primitives::{Address, U256},
    DeploymentId,
};
use url::Url;

use crate::{NonZeroGRT, GRT};

const SHARED_PREFIX: &str = "INDEXER_";
/// Deprecated name of the `GRAPH_TALLY_AGENT_` prefix, from when the agent was tap-agent.
const LEGACY_TAP_AGENT_PREFIX: &str = "TAP_AGENT_";

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct Config {
    pub indexer: IndexerConfig,
    pub database: DatabaseConfig,
    pub graph_node: GraphNodeConfig,
    pub metrics: MetricsConfig,
    pub subgraphs: SubgraphsConfig,
    pub blockchain: BlockchainConfig,
    pub service: ServiceConfig,
    pub graph_tally: TapConfig,
    pub dips: Option<DipsConfig>,
    #[serde(default)]
    pub horizon: HorizonConfig,
}

// Newtype wrapping Config to be able use serde_ignored with Figment
#[derive(Debug)]
#[cfg_attr(test, derive(PartialEq))]
pub struct ConfigWrapper(pub Config);

// Custom Deserializer for ConfigWrapper
// This is needed to warn about unknown fields
impl<'de> Deserialize<'de> for ConfigWrapper {
    fn deserialize<D>(deserializer: D) -> Result<ConfigWrapper, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let config: Config = serde_ignored::deserialize(deserializer, |path| {
            tracing::warn!("Ignoring unknown configuration field: {}", path);
        })?;

        Ok(ConfigWrapper(config))
    }
}

pub enum ConfigPrefix {
    GraphTallyAgent,
    Service,
}

impl ConfigPrefix {
    /// Environment variable prefixes for this component, lowest precedence first.
    fn get_prefixes(&self) -> &'static [&'static str] {
        match self {
            Self::GraphTallyAgent => &[LEGACY_TAP_AGENT_PREFIX, "GRAPH_TALLY_AGENT_"],
            Self::Service => &["INDEXER_SERVICE_"],
        }
    }
}

impl Config {
    pub fn parse(prefix: ConfigPrefix, filename: Option<&PathBuf>) -> Result<Self, String> {
        let config_defaults = include_str!("../default_values.toml");

        // User-provided values are collected apart from the defaults so a legacy `[tap]` section
        // can be told apart from the `[graph_tally]` defaults before the two are merged.
        let mut user_config = Figment::new();

        if let Some(path) = filename {
            let mut config_content = std::fs::read_to_string(path)
                .map_err(|e| format!("Failed to read config file: {e}"))?;
            config_content = Self::substitute_env_vars(config_content)?;
            user_config = user_config.merge(Toml::string(&config_content));
        }

        let prefixes = prefix.get_prefixes();
        if prefixes.contains(&LEGACY_TAP_AGENT_PREFIX)
            && Env::prefixed(LEGACY_TAP_AGENT_PREFIX)
                .iter()
                .any(|(_, value)| !value.is_empty())
        {
            tracing::warn!(
                "The `{LEGACY_TAP_AGENT_PREFIX}` environment variable prefix is deprecated and \
                 will be removed in a future release. Use `GRAPH_TALLY_AGENT_` instead; it takes \
                 precedence when both set the same field."
            );
        }

        // Later merges win, so each prefix overrides the ones before it.
        let mut user_config = prefixes.iter().fold(user_config, |config, prefix| {
            config.merge(Self::from_env_ignore_empty(prefix))
        });
        user_config = user_config.merge(Self::from_env_ignore_empty(SHARED_PREFIX));

        let config: ConfigWrapper = Figment::new()
            .merge(Toml::string(config_defaults))
            .merge(Self::migrate_tap_section(user_config)?)
            .extract()
            .map_err(|e| e.to_string())?;

        config.0.validate()?;
        Ok(config.0)
    }

    /// Move a deprecated `[tap]` section, from the file or `*_TAP__*` environment variables, to
    /// `[graph_tally]`.
    ///
    /// A serde alias is not enough: the defaults already fill `[graph_tally]`, so a user `[tap]`
    /// would arrive as a second copy of the same field and fail to deserialize.
    fn migrate_tap_section(user_config: Figment) -> Result<Figment, String> {
        if !user_config.contains("tap") {
            return Ok(user_config);
        }
        if user_config.contains("graph_tally") {
            return Err(
                "Both `[tap]` and `[graph_tally]` are configured. `[tap]` is a deprecated name \
                 for `[graph_tally]`: move its settings there and remove it."
                    .to_string(),
            );
        }
        tracing::warn!(
            "The `[tap]` configuration section is deprecated and will be removed in a future \
             release. Rename it to `[graph_tally]`, and rename `*_TAP__*` environment variables \
             to `*_GRAPH_TALLY__*`."
        );

        let mut values: Dict = user_config.extract().map_err(|e| e.to_string())?;
        if let Some(tap) = values.remove("tap") {
            values.insert("graph_tally".to_string(), tap);
        }
        Ok(Figment::from(Serialized::defaults(values)))
    }

    fn from_env_ignore_empty(prefix: &str) -> Env {
        let prefixed_env = Env::prefixed(prefix).split("__");
        let ignore_prefixed: Vec<_> = prefixed_env
            .iter()
            .filter_map(|(key, value)| {
                if value.is_empty() {
                    Some(key.into_string())
                } else {
                    None
                }
            })
            .collect();
        let ref_ignore = ignore_prefixed
            .iter()
            .map(|k| k.as_str())
            .collect::<Vec<_>>();
        prefixed_env.ignore(&ref_ignore)
    }

    fn substitute_env_vars(content: String) -> Result<String, String> {
        let reg = Regex::new(r"\$\{([A-Z_][A-Z0-9_]*)\}").map_err(|e| e.to_string())?;
        let mut missing_vars = Vec::new();
        let mut result = String::new();

        for line in content.lines() {
            if !line.trim_start().starts_with('#') {
                let processed_line = reg.replace_all(line, |caps: &regex::Captures| {
                    let var_name = &caps[1];
                    match env::var(var_name) {
                        Ok(value) => value,
                        Err(_) => {
                            missing_vars.push(var_name.to_string());
                            format!("${{{var_name}}}")
                        }
                    }
                });
                result.push_str(&processed_line);
                result.push('\n');
            }
        }

        if !missing_vars.is_empty() {
            return Err(format!(
                "Missing environment variables: {}",
                missing_vars.join(", ")
            ));
        }

        Ok(result.trim_end().to_string())
    }

    // custom validation of the values
    fn validate(&self) -> Result<(), String> {
        // Validate that at least one operator mnemonic is configured
        if self.indexer.operator_mnemonic.is_none()
            && self
                .indexer
                .operator_mnemonics
                .as_ref()
                .is_none_or(|v| v.is_empty())
        {
            return Err("No operator mnemonic configured. \
                Set either `indexer.operator_mnemonic` or `indexer.operator_mnemonics`."
                .to_string());
        }

        // Warn if the same mnemonic appears in both fields (will be deduplicated)
        if let (Some(singular), Some(plural)) = (
            &self.indexer.operator_mnemonic,
            &self.indexer.operator_mnemonics,
        ) {
            if plural.contains(singular) {
                tracing::warn!(
                    "The same mnemonic appears in both `operator_mnemonic` and \
                    `operator_mnemonics`. The duplicate will be ignored."
                );
            }
        }

        match &self.graph_tally.rav_request.trigger_value_divisor {
            x if *x <= 1.into() => {
                return Err("trigger_value_divisor must be greater than 1".to_string())
            }
            x if *x > 1.into() && *x < 10.into() => tracing::warn!(
                "It's recommended that trigger_value_divisor \
                be a value greater than 10."
            ),
            _ => {}
        }
        // 0.1 GRT in wei = 0.1 * 10^18 = 100_000_000_000_000_000
        const MINIMUM_TRIGGER_VALUE_WEI: u128 = 100_000_000_000_000_000;
        if self.graph_tally.get_trigger_value() < MINIMUM_TRIGGER_VALUE_WEI {
            tracing::warn!(
                "Trigger value is too low, currently below 0.1 GRT. \
                Please modify `max_amount_willing_to_lose_grt` or `trigger_value_divisor`. \
                It is best to have a higher trigger value, ideally above 1 GRT. \
                Anything lower and the system may constantly deny the sender. \
                `Trigger value`  is defined by: \
                (max_amount_willing_to_lose_grt / trigger_value_divisor) "
            )
        }

        // 0.001 GRT in wei = 0.001 * 10^18 = 1_000_000_000_000_000
        // This represents approximately 100x a typical query price (0.00001 GRT)
        const MINIMUM_MAX_WILLING_TO_LOSE_WEI: u128 = 1_000_000_000_000_000;
        if self.graph_tally.max_amount_willing_to_lose_grt.wei() < MINIMUM_MAX_WILLING_TO_LOSE_WEI {
            tracing::warn!(
                "Your `max_amount_willing_to_lose_grt` value is too close to zero. \
                This may deny the sender too often or even break the whole system. \
                It's recommended it to be a value greater than 100x an usual query price."
            );
        }

        // Validate syncing_interval_secs is not zero
        if self.subgraphs.network.config.syncing_interval_secs == Duration::ZERO {
            return Err(
                "subgraphs.network.syncing_interval_secs must be greater than 0".to_string(),
            );
        }

        if self.subgraphs.network.config.syncing_interval_secs < Duration::from_secs(10) {
            tracing::warn!(
                "Your `syncing_interval_secs` value it too low. \
                This may overload your graph-node instance, \
                a recommended value is about 60 seconds."
            );
        }

        if self.subgraphs.network.config.syncing_interval_secs > Duration::from_secs(600) {
            tracing::warn!(
                "Your `syncing_interval_secs` value it too high. \
                This may cause issues while reacting to updates in the blockchain. \
                a recommended value is about 60 seconds."
            );
        }

        if self.graph_tally.rav_request.timestamp_buffer_secs < Duration::from_secs(10) {
            tracing::warn!(
                "Your `tap.rav_request.timestamp_buffer_secs` value it too low. \
                You may discart receipts in case of any synchronization issues, \
                a recommended value is about 30 seconds."
            );
        }

        // Validate request_timeout_secs is not zero
        if self.graph_tally.rav_request.request_timeout_secs == Duration::ZERO {
            return Err("tap.rav_request.request_timeout_secs must be greater than 0".to_string());
        }

        // Validate sender_timeout_secs is not zero
        if self.graph_tally.sender_timeout_secs == Duration::ZERO {
            return Err("tap.sender_timeout_secs must be greater than 0".to_string());
        }

        // Validate recently_closed_allocation_buffer_secs is not zero
        if self
            .subgraphs
            .network
            .recently_closed_allocation_buffer_secs
            == Duration::ZERO
        {
            return Err(
                "subgraphs.network.recently_closed_allocation_buffer_secs must be greater than 0"
                    .to_string(),
            );
        }

        if self.graph_tally.allocation_reconciliation_interval_secs == Duration::ZERO {
            return Err(
                "tap.allocation_reconciliation_interval_secs must be greater than 0".to_string(),
            );
        }

        // The escrow dust floor is sent to the subgraph as an integer; reject a
        // non-numeric value at load rather than failing later at query time.
        if self
            .subgraphs
            .network
            .escrow_min_balance_grt_wei
            .parse::<U256>()
            .is_err()
        {
            return Err(
                "subgraphs.network.escrow_min_balance_grt_wei must be a non-negative integer (wei)"
                    .to_string(),
            );
        }

        // Reject zero for limits where it is nonsensical: a metrics port of 0 binds a
        // random OS port the scraper can't find, and a zero batch/body size rejects all work.
        if self.metrics.port == 0 {
            return Err("metrics.port must be greater than 0".to_string());
        }
        if self.service.max_cost_model_batch_size == 0 {
            return Err("service.max_cost_model_batch_size must be greater than 0".to_string());
        }
        if self.service.max_request_body_size == 0 {
            return Err("service.max_request_body_size must be greater than 0".to_string());
        }
        if self.service.max_status_request_body_size == 0 {
            return Err("service.max_status_request_body_size must be greater than 0".to_string());
        }
        if let Some(min_query_fee) = &self.service.min_query_fee {
            min_query_fee.validate(self.blockchain.chain_id)?;
        }
        if self.service.max_status_request_body_size > self.service.max_request_body_size {
            tracing::warn!(
                "`service.max_status_request_body_size` ({}) is larger than \
                `service.max_request_body_size` ({}), which applies to every request, so status \
                queries are limited to the smaller size.",
                self.service.max_status_request_body_size,
                self.service.max_request_body_size
            );
        }

        if self.graph_tally.allocation_reconciliation_interval_secs < Duration::from_secs(60) {
            tracing::warn!(
                "Your `tap.allocation_reconciliation_interval_secs` value is too low. \
                This may cause unnecessary load on the system. \
                A recommended value is at least 60 seconds."
            );
        }

        // `validate_dips` checks the DIPs settings when the service starts DIPs, so a DIPs
        // problem turns DIPs off instead of also stopping graph-tally-agent, which shares this.

        // Warn about auth tokens over cleartext HTTP (TRST-L-3)
        // This is a security risk as tokens can be intercepted
        Self::warn_if_token_over_http(
            &self.subgraphs.network.config.query_url,
            self.subgraphs.network.config.query_auth_token.as_ref(),
            "subgraphs.network",
        );

        // Warn about deprecated escrow config
        #[allow(deprecated)]
        if self.subgraphs.escrow.is_some() {
            tracing::warn!(
                "The `subgraphs.escrow` configuration is deprecated and will be ignored. \
                V2 escrow accounts are now sourced from the network subgraph. \
                You can safely remove the `[subgraphs.escrow]` section from your config."
            );
        }

        // Warn about deprecated serve_escrow_subgraph
        #[allow(deprecated)]
        if self.service.serve_escrow_subgraph.is_some() {
            tracing::warn!(
                "The `service.serve_escrow_subgraph` configuration is deprecated and will be ignored. \
                The escrow subgraph endpoint is no longer served. \
                You can safely remove this setting from your config."
            );
        }

        // Warn about deprecated receipts_verifier_address (V1)
        #[allow(deprecated)]
        if self.blockchain.receipts_verifier_address.is_some() {
            tracing::warn!(
                "The `blockchain.receipts_verifier_address` configuration is deprecated and will be ignored. \
                Horizon (V2) is now always enabled and uses `receipts_verifier_address_v2`. \
                You can safely remove `receipts_verifier_address` from your config."
            );
        }

        // Warn about deprecated horizon.enabled
        #[allow(deprecated)]
        if self.horizon.enabled.is_some() {
            tracing::warn!(
                "The `horizon.enabled` configuration is deprecated and will be ignored. \
                Horizon is now always enabled. \
                You can safely remove the `[horizon]` section from your config."
            );
        }

        Ok(())
    }

    /// Warns if an authentication token is configured with a non-HTTPS URL, since a bearer
    /// token sent over cleartext HTTP can be intercepted.
    fn warn_if_token_over_http(url: &Url, token: Option<&String>, config_path: &str) {
        if let Some(token) = token {
            if !token.is_empty() && url.scheme() != "https" {
                // Allow localhost/127.0.0.1 for development without warning
                let is_localhost = url
                    .host_str()
                    .is_some_and(|h| h == "localhost" || h == "127.0.0.1" || h == "::1");

                if !is_localhost {
                    tracing::warn!(
                        config_path,
                        url = %url,
                        "Authentication token configured with non-HTTPS URL. \
                        This may expose credentials to interception. \
                        Use HTTPS for production deployments."
                    );
                }
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct IndexerConfig {
    pub indexer_address: Address,
    /// Single operator mnemonic.
    /// Use `operator_mnemonics` for multiple mnemonics.
    #[serde(default)]
    pub operator_mnemonic: Option<Mnemonic>,
    /// Multiple operator mnemonics for supporting allocations created
    /// with different operator keys (e.g., after key rotation or migration).
    #[serde(default)]
    pub operator_mnemonics: Option<Vec<Mnemonic>>,
}

impl IndexerConfig {
    /// Get all configured operator mnemonics, from both `operator_mnemonic` and
    /// `operator_mnemonics`. Empty only on a config that has not been validated, since
    /// validation requires at least 1.
    pub fn get_operator_mnemonics(&self) -> Vec<Mnemonic> {
        let mut mnemonics = Vec::new();

        if let Some(ref mnemonic) = self.operator_mnemonic {
            mnemonics.push(mnemonic.clone());
        }

        if let Some(ref additional) = self.operator_mnemonics {
            for m in additional {
                // Avoid duplicates if the same mnemonic is in both fields
                if !mnemonics.iter().any(|existing| existing == m) {
                    mnemonics.push(m.clone());
                }
            }
        }

        mnemonics
    }
}

#[derive(Debug, Deserialize, Clone)]
#[cfg_attr(test, derive(PartialEq))]
#[serde(untagged)]
#[serde(deny_unknown_fields)]
pub enum DatabaseConfig {
    PostgresUrl {
        postgres_url: Url,
    },
    PostgresVars {
        host: String,
        port: Option<u16>,
        user: String,
        password: Option<String>,
        database: String,
    },
}
impl DatabaseConfig {
    pub fn get_formated_postgres_url(self) -> Url {
        match self {
            DatabaseConfig::PostgresUrl { postgres_url } => postgres_url,
            DatabaseConfig::PostgresVars {
                host,
                port,
                user,
                password,
                database,
            } => {
                let postgres_url_str = format!("postgres://{user}@{host}/{database}");
                let mut postgres_url =
                    Url::parse(&postgres_url_str).expect("Failed to parse database_url");
                postgres_url
                    .set_password(password.as_deref())
                    .expect("Failed to set password for database");
                postgres_url
                    .set_port(port)
                    .expect("Failed to set port for database");
                postgres_url
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct GraphNodeConfig {
    pub query_url: Url,
    pub status_url: Url,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct MetricsConfig {
    pub port: u16,
}

impl MetricsConfig {
    pub fn get_socket_addr(&self) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(0, 0, 0, 0), self.port))
    }
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
#[allow(deprecated)] // Allow using deprecated EscrowSubgraphConfig type
pub struct SubgraphsConfig {
    pub network: NetworkSubgraphConfig,
    /// Indexing-payments subgraph, read for the DIPs agreement-manager role set.
    /// Required when DIPs is enabled.
    #[serde(default)]
    pub indexing_payments: Option<SubgraphConfig>,
    #[deprecated(note = "V2 escrow accounts are in the network subgraph; this field is ignored.")]
    #[serde(default)]
    pub escrow: Option<EscrowSubgraphConfig>,
}

#[serde_as]
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct NetworkSubgraphConfig {
    #[serde(flatten)]
    pub config: SubgraphConfig,

    #[serde_as(as = "DurationSecondsWithFrac<f64>")]
    pub recently_closed_allocation_buffer_secs: Duration,

    /// Maximum allowed age of network subgraph data in minutes; responses older than
    /// this are rejected so stale data can't replace fresh data or hide an indexer
    /// that is significantly behind. Must be positive. Default: 30 (minutes).
    #[serde(
        default = "default_max_data_staleness_mins",
        deserialize_with = "deserialize_max_data_staleness_mins"
    )]
    pub max_data_staleness_mins: NonZeroU64,

    /// Minimum escrow balance (GRT wei) for the V2 escrow query. Filters dust
    /// deposits to raise the cost of crowding attacks. Default: 0.1 GRT.
    #[serde(default = "default_escrow_min_balance_grt_wei")]
    pub escrow_min_balance_grt_wei: String,

    /// Maximum signers to fetch per payer. Leave unset for no limit (recommended);
    /// a positive cap lets attackers crowd out legitimate signers, orphaning
    /// receipts and enabling free queries.
    #[serde(default, deserialize_with = "deserialize_max_signers_per_payer")]
    pub max_signers_per_payer: Option<NonZeroUsize>,
}

// Older configs used 0 to turn the staleness check off or to mean no signer limit. Both are
// now rejected, so the errors say what to write instead.
fn deserialize_max_data_staleness_mins<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<NonZeroU64, D::Error> {
    NonZeroU64::new(u64::deserialize(deserializer)?).ok_or_else(|| {
        serde::de::Error::custom(
            "max_data_staleness_mins = 0 no longer turns the staleness check off. Remove the \
             setting (config line or environment variable) for the default of 30 minutes, or \
             set a positive number of minutes. max_signers_per_payer no longer accepts 0 either",
        )
    })
}

fn deserialize_max_signers_per_payer<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<NonZeroUsize>, D::Error> {
    match Option::<usize>::deserialize(deserializer)? {
        Some(0) => Err(serde::de::Error::custom(
            "max_signers_per_payer = 0 no longer means no limit. Remove the setting (config \
             line or environment variable) for no limit, or set a positive cap. \
             max_data_staleness_mins no longer accepts 0 either",
        )),
        other => Ok(other.and_then(NonZeroUsize::new)),
    }
}

fn default_max_data_staleness_mins() -> NonZeroU64 {
    NonZeroU64::new(30).expect("30 is non-zero")
}

fn default_escrow_min_balance_grt_wei() -> String {
    "100000000000000000".to_string() // 0.1 GRT
}

#[deprecated(note = "V2 escrow accounts are in the network subgraph; escrow config is ignored.")]
#[derive(Debug, Deserialize, Default)]
#[cfg_attr(test, derive(PartialEq))]
pub struct EscrowSubgraphConfig {
    #[serde(flatten, default)]
    pub config: Option<SubgraphConfig>,
}

#[serde_as]
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct SubgraphConfig {
    pub query_url: Url,
    pub query_auth_token: Option<String>,
    pub deployment_id: Option<DeploymentId>,
    #[serde_as(as = "DurationSecondsWithFrac<f64>")]
    pub syncing_interval_secs: Duration,
}

#[derive(Debug, Deserialize_repr, Clone, Copy)]
#[cfg_attr(test, derive(PartialEq))]
#[repr(u64)]
pub enum TheGraphChainId {
    Ethereum = 1,
    Goerli = 5,
    Sepolia = 11155111,
    Arbitrum = 42161,
    ArbitrumGoerli = 421613,
    ArbitrumSepolia = 421614,
    Test = 1337,
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct BlockchainConfig {
    pub chain_id: TheGraphChainId,
    /// Legacy verifier address
    #[deprecated(note = "Use `receipts_verifier_address_v2` for Horizon receipts.")]
    pub receipts_verifier_address: Option<Address>,
    /// Verifier address for Horizon receipts.
    pub receipts_verifier_address_v2: Address,
    /// Address of the SubgraphService contract used for Horizon operations.
    pub subgraph_service_address: Address,
}

impl BlockchainConfig {
    pub fn horizon_receipts_verifier_address(&self) -> Address {
        self.receipts_verifier_address_v2
    }
}

#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct ServiceConfig {
    pub ipfs_url: Url,
    pub serve_network_subgraph: bool,
    #[deprecated(note = "Escrow subgraph is no longer used; this field is ignored.")]
    #[serde(default)]
    pub serve_escrow_subgraph: Option<bool>,
    pub serve_auth_token: Option<String>,
    pub host_and_port: SocketAddr,
    pub url_prefix: String,
    pub tap: ServiceTapConfig,
    pub free_query_auth_token: Option<String>,
    /// Maximum number of deployments allowed in a single costModels batch query. Gateways ask
    /// about every deployment an indexer serves at once. Default: 10,000
    #[serde(default = "default_max_cost_model_batch_size")]
    pub max_cost_model_batch_size: usize,
    /// Maximum request body size in bytes for every HTTP endpoint.
    /// Prevents DoS attacks via unbounded request buffering (TRST-M-6).
    /// Default: 2MB (2_097_152 bytes)
    #[serde(default = "default_max_request_body_size")]
    pub max_request_body_size: usize,
    /// Maximum request body size in bytes for status queries.
    /// Prevents DoS attacks via query complexity.
    /// Default: 32KB (32_768 bytes)
    #[serde(default = "default_max_status_request_body_size")]
    pub max_status_request_body_size: usize,
    /// The lowest fee to accept for a paid query. Unset accepts any fee.
    pub min_query_fee: Option<MinQueryFeeConfig>,
}

/// The lowest fee to accept for a paid query, set in US dollars and turned into GRT with the
/// price of GRT. Exactly 1 of `rpc_url` and `fixed_grt_price_usd` sets that price.
#[derive(Debug, Deserialize, Clone)]
#[cfg_attr(test, derive(PartialEq))]
pub struct MinQueryFeeConfig {
    /// US dollars per query.
    #[serde(deserialize_with = "deserialize_decimal")]
    pub usd: BigDecimal,
    /// An Arbitrum One RPC, to read Chainlink's GRT/USD price feed through.
    pub rpc_url: Option<Url>,
    /// A fixed price of 1 GRT in US dollars, for a network without that price feed.
    #[serde(default, deserialize_with = "deserialize_optional_decimal")]
    pub fixed_grt_price_usd: Option<BigDecimal>,
}

/// A decimal written as text or as a number. A number is read through its shortest decimal
/// form, so `0.00001` stays 0.00001 rather than the binary value a float holds.
#[derive(Deserialize)]
#[serde(untagged)]
enum DecimalInput {
    Text(String),
    Integer(i64),
    Float(f64),
}

impl DecimalInput {
    fn parse<E: serde::de::Error>(self) -> Result<BigDecimal, E> {
        let text = match self {
            DecimalInput::Text(text) => text,
            DecimalInput::Integer(integer) => integer.to_string(),
            DecimalInput::Float(float) => float.to_string(),
        };
        text.trim()
            .parse()
            .map_err(|error| E::custom(format!("{text:?} is not a decimal number: {error}")))
    }
}

fn deserialize_decimal<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BigDecimal, D::Error> {
    DecimalInput::deserialize(deserializer)?.parse()
}

fn deserialize_optional_decimal<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<BigDecimal>, D::Error> {
    Option::<DecimalInput>::deserialize(deserializer)?
        .map(DecimalInput::parse)
        .transpose()
}

impl MinQueryFeeConfig {
    fn validate(&self, chain_id: TheGraphChainId) -> Result<(), String> {
        // Turning a number written with a huge exponent into GRT wei would take minutes.
        let written_plainly = |value: &BigDecimal| value.as_bigint_and_exponent().1.abs() <= 40;
        if !written_plainly(&self.usd)
            || !self
                .fixed_grt_price_usd
                .as_ref()
                .is_none_or(written_plainly)
        {
            return Err(
                "service.min_query_fee values may have at most 40 decimal places".to_string(),
            );
        }
        if self.usd <= BigDecimal::from(0) {
            return Err(
                "service.min_query_fee.usd must be greater than 0. Leave the section out to \
                accept any fee"
                    .to_string(),
            );
        }
        match (&self.rpc_url, &self.fixed_grt_price_usd) {
            // The local test chain is let through for development setups.
            (Some(_), None)
                if !matches!(chain_id, TheGraphChainId::Arbitrum | TheGraphChainId::Test) =>
            {
                Err(
                    "service.min_query_fee.rpc_url reads a price feed that exists only on \
                    Arbitrum One. Set service.min_query_fee.fixed_grt_price_usd on other networks"
                        .to_string(),
                )
            }
            (Some(_), None) => Ok(()),
            (None, Some(price)) if *price <= BigDecimal::from(0) => {
                Err("service.min_query_fee.fixed_grt_price_usd must be greater than 0".to_string())
            }
            (None, Some(_)) => Ok(()),
            (Some(_), Some(_)) => Err("Set only 1 of service.min_query_fee.rpc_url and \
                service.min_query_fee.fixed_grt_price_usd"
                .to_string()),
            (None, None) => Err(
                "service.min_query_fee needs rpc_url, an Arbitrum One RPC, or \
                fixed_grt_price_usd"
                    .to_string(),
            ),
        }
    }
}

fn default_max_cost_model_batch_size() -> usize {
    10_000
}

/// Default max request body size: 2MB
/// GraphQL queries are typically small, but can include large variable payloads.
fn default_max_request_body_size() -> usize {
    2 * 1024 * 1024
}

/// Default max status request body size: 32KB
fn default_max_status_request_body_size() -> usize {
    32 * 1024
}

#[serde_as]
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct ServiceTapConfig {
    /// what's the maximum value we accept in a receipt
    pub max_receipt_value_grt: NonZeroGRT,
}

#[serde_as]
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct TapConfig {
    /// what is the maximum amount the indexer is willing to lose in grt
    pub max_amount_willing_to_lose_grt: NonZeroGRT,
    pub rav_request: RavRequestConfig,

    #[serde_as(as = "DurationSecondsWithFrac<f64>")]
    pub sender_timeout_secs: Duration,

    pub sender_aggregator_endpoints: HashMap<Address, Url>,

    /// Senders that are allowed to spend up to `max_amount_willing_to_lose_grt`
    /// over the escrow balance
    #[serde(default)]
    pub trusted_senders: HashSet<Address>,

    /// Seconds between full re-checks of allocations against the network subgraph, so that
    /// closures missed while the subgraph was unreachable are still processed.
    /// Default: 300 (5 minutes).
    #[serde(default = "default_allocation_reconciliation_interval_secs")]
    #[serde_as(as = "DurationSecondsWithFrac<f64>")]
    pub allocation_reconciliation_interval_secs: Duration,
}

fn default_allocation_reconciliation_interval_secs() -> Duration {
    Duration::from_secs(300)
}

/// Port the DIPs gRPC server listens on. The payer delivers agreement proposals here, at the
/// URL the indexer registered on chain, and dials this port whatever an indexer configures,
/// so it is fixed rather than settable.
pub const DIPS_GRPC_PORT: u16 = 7602;

/// DIPs configuration. Authorises proposal senders by recovering each agreement's EIP-712
/// signer and requiring it to hold the agreement-manager role (read from the indexing-payments
/// subgraph), then validates accepted proposals before storing them for the indexer-agent.
#[derive(Debug, Deserialize)]
#[serde(default)]
#[cfg_attr(test, derive(PartialEq))]
pub struct DipsConfig {
    /// Network interface the DIPs gRPC server binds to (e.g. `"0.0.0.0"` for all interfaces).
    pub host: String,
    /// Removed: the port is half of a wire contract, not a local choice, so it is now fixed
    /// at [`DIPS_GRPC_PORT`]. Kept only so a config that still sets it turns DIPs off with
    /// an explanation instead of binding somewhere the payer never dials.
    pub port: Option<String>,
    /// Networks this indexer explicitly supports. A network is accepted only when it
    /// appears here AND has a `min_grt_per_30_days` entry; listing it without a price
    /// still rejects every proposal. Proposals for other networks are rejected.
    pub supported_networks: HashSet<String>,
    /// Minimum acceptable GRT per 30 days, per network. Converted to wei/second internally.
    /// A network priced here is still rejected unless it also appears in `supported_networks`.
    pub min_grt_per_30_days: BTreeMap<String, GRT>,
    /// Minimum acceptable GRT per billion entities per 30 days.
    pub min_grt_per_billion_entities_per_30_days: GRT,
    /// CAIP-2 chain id per network name, for chains the global networks registry does not
    /// cover. Used only to resolve the chain id logged with a price rejection; it grants no
    /// network access on its own.
    pub additional_networks: BTreeMap<String, String>,
    /// RecurringCollector address: the EIP-712 verifying contract used to recover
    /// the signer of incoming RCA proposals. Required when DIPs is enabled.
    pub recurring_collector: Option<Address>,
    /// How often to re-pull the agreement-manager role set from the subgraph. A revoked
    /// sender stays accepted until the first pull after the subgraph has indexed the revocation.
    pub role_refresh_interval_secs: u64,
    /// Extra time past the refresh interval that a cached role set stays trusted
    /// while refreshes fail, before the gate fails closed (the fail-open window).
    pub role_failopen_grace_secs: u64,
    /// Max seconds the role subgraph head may lag wall-clock before its data is
    /// treated as unreliable. Must be positive.
    pub role_subgraph_max_lag_secs: NonZeroU64,
    /// Ethereum JSON-RPC endpoint used to fetch the EIP-712 domain from the
    /// RecurringCollector at startup (EIP-5267). Unset: built-in domain constants.
    pub rpc_url: Option<Url>,
    /// Max live DIPs agreements (awaiting acceptance or accepted) per rolling 24h
    /// window; rejected and expired proposals don't count. None (unset) disables the
    /// cap; a best-effort safeguard, not a security control.
    pub max_new_agreements_per_24h: Option<u64>,
    /// Addresses or CIDR ranges of reverse proxies in front of the DIPs port. For a connection
    /// from one, the per-IP rate limit counts the caller it names in `X-Forwarded-For` instead
    /// of the proxy. Empty (the default): every connection counts as its own address.
    #[serde(deserialize_with = "deserialize_one_or_many")]
    pub trusted_proxies: Vec<String>,
}

impl Default for DipsConfig {
    fn default() -> Self {
        DipsConfig {
            host: "0.0.0.0".to_string(),
            port: None,
            supported_networks: HashSet::new(),
            min_grt_per_30_days: BTreeMap::new(),
            min_grt_per_billion_entities_per_30_days: GRT::ZERO,
            additional_networks: BTreeMap::new(),
            recurring_collector: None,
            role_refresh_interval_secs: 300,
            role_failopen_grace_secs: 3_600,
            role_subgraph_max_lag_secs: NonZeroU64::new(1_800).expect("1800 is non-zero"),
            rpc_url: None,
            max_new_agreements_per_24h: None,
            trusted_proxies: Vec::new(),
        }
    }
}

/// The DIPs settings once [`Config::validate_dips`] has found everything DIPs needs.
#[derive(Debug)]
pub struct DipsSettings<'a> {
    pub dips: &'a DipsConfig,
    pub recurring_collector: Address,
    pub indexing_payments: &'a SubgraphConfig,
    /// [`DipsConfig::trusted_proxies`], read as address ranges.
    pub trusted_proxies: Vec<IpNet>,
}

impl Config {
    /// Checks the settings DIPs needs and reports every problem at once; `None` when DIPs is
    /// off. The service runs this before starting DIPs and runs without DIPs if it fails.
    pub fn validate_dips(&self) -> Option<Result<DipsSettings<'_>, String>> {
        let dips = self.dips.as_ref()?;
        let mut problems = Vec::new();
        if dips.port.is_some() {
            problems.push(format!(
                "dips.port is no longer configurable. The payer delivers agreement proposals \
                     to port {DIPS_GRPC_PORT}, so setting a different one here only makes this \
                     indexer unreachable, with no error on either side. Remove the line. If a \
                     proxy fronts this service, forward port {DIPS_GRPC_PORT} to it and bind \
                     where you like with dips.host."
            ));
        }
        if dips.recurring_collector.is_none() {
            problems.push("dips.recurring_collector must be set when DIPs is enabled.".to_string());
        }
        if self.subgraphs.indexing_payments.is_none() {
            problems
                .push("subgraphs.indexing_payments must be set when DIPs is enabled.".to_string());
        }
        // A zero period panics the role refresh task, since tokio rejects it.
        if dips.role_refresh_interval_secs == 0 {
            problems.push("dips.role_refresh_interval_secs must be greater than 0.".to_string());
        }
        let trusted_proxies: Vec<IpNet> = dips
            .trusted_proxies
            .iter()
            .filter_map(|entry| {
                parse_trusted_proxy(entry)
                    .map_err(|problem| problems.push(problem))
                    .ok()
            })
            .collect();
        Some(
            match (dips.recurring_collector, &self.subgraphs.indexing_payments) {
                (Some(recurring_collector), Some(indexing_payments)) if problems.is_empty() => {
                    Ok(DipsSettings {
                        dips,
                        recurring_collector,
                        indexing_payments,
                        trusted_proxies,
                    })
                }
                _ => Err(problems.join(" ")),
            },
        )
    }
}

/// Reads a list, or 1 string of comma-separated entries as an environment variable gives.
fn deserialize_one_or_many<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(entries) => entries
            .split(',')
            .map(|entry| entry.trim().to_string())
            .filter(|entry| !entry.is_empty())
            .collect(),
        OneOrMany::Many(entries) => entries,
    })
}

/// Reads a `dips.trusted_proxies` entry: 1 address (`10.0.0.5`) or a range (`10.0.0.0/8`).
fn parse_trusted_proxy(entry: &str) -> Result<IpNet, String> {
    let entry = entry.trim();
    let net = entry
        .parse::<IpNet>()
        .ok()
        .or_else(|| entry.parse::<IpAddr>().ok().map(IpNet::from))
        .ok_or_else(|| {
            format!(
                "dips.trusted_proxies has \"{entry}\", which is not an IP address or a CIDR range \
                 such as \"10.0.0.0/8\"."
            )
        })?;
    // Host bits would quietly widen an entry like 10.0.0.5/24 to all of 10.0.0.0/24.
    if net.addr() != net.network() {
        return Err(format!(
            "dips.trusted_proxies has \"{entry}\", which would trust all of {range}. List the \
             proxy as \"{proxy}\", or the range as \"{range}\".",
            range = net.trunc(),
            proxy = net.addr(),
        ));
    }
    Ok(ipv4_form(net))
}

/// A peer on a dual-stack socket is compared in its IPv4 form, so an IPv4-mapped entry
/// (`::ffff:10.0.0.5`) is turned into IPv4 too, or it would never match.
fn ipv4_form(net: IpNet) -> IpNet {
    match net {
        IpNet::V6(v6) if v6.prefix_len() >= 96 => match v6.addr().to_ipv4_mapped() {
            Some(v4) => Ipv4Net::new(v4, v6.prefix_len() - 96).map_or(net, IpNet::V4),
            None => net,
        },
        _ => net,
    }
}

impl TapConfig {
    pub fn get_trigger_value(&self) -> u128 {
        let wei = BigDecimal::from(self.max_amount_willing_to_lose_grt.wei());
        (wei / &self.rav_request.trigger_value_divisor)
            .to_u128()
            .expect("Could not represent the trigger value in u128")
    }
}

#[serde_as]
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct RavRequestConfig {
    /// what divisor of the amount willing to lose to trigger the rav request
    pub trigger_value_divisor: BigDecimal,
    /// timestamp buffer
    #[serde_as(as = "DurationSecondsWithFrac<f64>")]
    pub timestamp_buffer_secs: Duration,
    /// timeout duration while requesting a rav
    #[serde_as(as = "DurationSecondsWithFrac<f64>")]
    pub request_timeout_secs: Duration,
    /// how many receipts are sent in a single rav requests
    pub max_receipts_per_request: u64,
}

/// Configuration for Horizon support.
///
/// Note: This struct is kept for backwards compatibility.
#[derive(Debug, Default, Deserialize)]
#[cfg_attr(test, derive(PartialEq))]
pub struct HorizonConfig {
    #[deprecated(note = "Horizon is always enabled; this field is ignored.")]
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashSet},
        env, fs,
        path::PathBuf,
        str::FromStr,
    };

    use bip39::Mnemonic;
    use figment::value::Uncased;
    use sealed_test::prelude::*;
    use thegraph_core::alloy::primitives::{address, Address};
    use tracing_test::traced_test;

    use super::{DatabaseConfig, IndexerConfig, SHARED_PREFIX};
    use crate::{Config, ConfigPrefix};

    /// The suggested minimum prices are published twice: commented out in the maximal example,
    /// for operators to copy, and in a data file that dipper reads to set its price ceilings.
    #[test]
    fn test_suggested_min_prices_file_matches_maximal_config_example() {
        const DATA_FILE: &str = "suggested-min-grt-per-30-days.json";
        let example = fs::read_to_string("maximal-config-example.toml").unwrap();
        assert!(
            example.contains(DATA_FILE),
            "the example should point operators at {DATA_FILE}"
        );

        let in_example = commented_out_prices(&example).unwrap();
        assert!(!in_example.is_empty(), "no prices found in the example");
        let in_file = published_prices(&fs::read_to_string(DATA_FILE).unwrap()).unwrap();

        // Dipper refuses the whole table over 1 such figure, and then follows no later change.
        for (chain, price) in &in_file {
            assert!(
                !chain.is_empty() && price.is_finite() && *price > 0.0,
                "{chain:?} = {price}: dipper takes only a named chain with a positive price"
            );
        }

        assert_eq!(
            in_file, in_example,
            "{DATA_FILE} (left) and maximal-config-example.toml (right) disagree"
        );
    }

    /// The prices commented out under `[dips.min_grt_per_30_days]` in the example: every line
    /// from that header to the next one or the end of the file. Blank lines are skipped, and
    /// any other line that is not a commented-out price is an error, as is a chain given twice.
    fn commented_out_prices(example: &str) -> Result<BTreeMap<String, f64>, String> {
        let table = example
            .lines()
            .skip_while(|line| !line.starts_with("[dips.min_grt_per_30_days]"))
            .skip(1)
            .map(str::trim)
            .take_while(|line| !line.starts_with('['));
        let mut prices = BTreeMap::new();
        for line in table.filter(|line| !line.is_empty()) {
            let not_a_price = || format!("not a commented-out price: {line}");
            let entry = line.strip_prefix('#').ok_or_else(not_a_price)?;
            let entry: BTreeMap<String, String> =
                toml::from_str(entry).map_err(|_| not_a_price())?;
            let mut entry = entry.into_iter();
            let (Some((chain, price)), None) = (entry.next(), entry.next()) else {
                return Err(not_a_price());
            };
            let price = price.parse().map_err(|_| not_a_price())?;
            if prices.insert(chain.clone(), price).is_some() {
                return Err(format!("{chain} is listed twice in the example"));
            }
        }
        Ok(prices)
    }

    /// The prices in the data file, by chain. A chain given twice is an error.
    fn published_prices(file: &str) -> Result<BTreeMap<String, f64>, String> {
        #[derive(serde::Deserialize)]
        struct Published {
            min_grt_per_30_days: Listed,
        }
        /// The entries in the order written, where a map would keep only the last of 2.
        struct Listed(Vec<(String, f64)>);
        impl<'de> serde::Deserialize<'de> for Listed {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct Entries;
                impl<'de> serde::de::Visitor<'de> for Entries {
                    type Value = Listed;

                    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                        formatter.write_str("a price for each chain")
                    }

                    fn visit_map<A: serde::de::MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> Result<Listed, A::Error> {
                        let mut entries = Vec::new();
                        while let Some(entry) = map.next_entry::<String, f64>()? {
                            entries.push(entry);
                        }
                        Ok(Listed(entries))
                    }
                }
                deserializer.deserialize_map(Entries)
            }
        }

        let published: Published = serde_json::from_str(file).map_err(|error| error.to_string())?;
        let mut prices = BTreeMap::new();
        for (chain, price) in published.min_grt_per_30_days.0 {
            if prices.insert(chain.clone(), price).is_some() {
                return Err(format!("{chain} is listed twice in the data file"));
            }
        }
        Ok(prices)
    }

    fn prices(listed: &[(&str, f64)]) -> BTreeMap<String, f64> {
        listed
            .iter()
            .map(|(chain, price)| ((*chain).to_string(), *price))
            .collect()
    }

    /// A chain added to the example below a blank line, or commented out with no space after
    /// the hash, is still a suggested price, so the comparison with the data file reads it.
    #[test]
    fn test_commented_out_prices_are_read_to_the_end_of_their_table() {
        let example = r#"
[dips]
# min_grt_per_billion_entities_per_30_days = "200"

[dips.min_grt_per_30_days]  # base rate component (per-network)
# mainnet = "45"
# sepolia = "5"

#gnosis = "100"
  # base = "80"

[dips.something_else]
# fantom = "300"
"#;

        assert_eq!(
            commented_out_prices(example),
            Ok(prices(&[
                ("mainnet", 45.0),
                ("sepolia", 5.0),
                ("gnosis", 100.0),
                ("base", 80.0)
            ]))
        );
    }

    /// Anything else between the header and the next one could hide a price from the
    /// comparison, so the table may hold nothing but commented-out prices and blank lines.
    #[test]
    fn test_a_line_under_the_prices_header_that_is_not_a_commented_out_price_fails() {
        let not_prices = [
            "#",
            "# testnets",
            "gnosis = \"100\"",
            "# gnosis = 100",
            "# gnosis = \"cheap\"",
            "# gnosis = \"100\", base = \"80\"",
        ];
        for line in not_prices {
            let example = format!("[dips.min_grt_per_30_days]\n# mainnet = \"45\"\n{line}\n");

            let read = commented_out_prices(&example);

            assert!(read.is_err(), "{line}: {read:?}");
        }
    }

    /// JSON lets a name appear twice and most readers keep the last, so a stale entry could
    /// sit above a current one unseen. Dipper refuses such a file outright.
    #[test]
    fn test_a_chain_listed_twice_fails() {
        let file = r#"{"min_grt_per_30_days": {"mainnet": 45, "sepolia": 5, "mainnet": 60}}"#;
        let example = "[dips.min_grt_per_30_days]\n# mainnet = \"45\"\n# mainnet = \"60\"\n";

        let (in_file, in_example) = (published_prices(file), commented_out_prices(example));

        assert!(in_file.is_err(), "{in_file:?}");
        assert!(in_example.is_err(), "{in_example:?}");
    }

    #[test]
    fn test_the_data_file_is_read_as_published() {
        let file = r#"{"about": ["Notes."], "min_grt_per_30_days": {"mainnet": 45, "base": 80.5}}"#;

        assert_eq!(
            published_prices(file),
            Ok(prices(&[("mainnet", 45.0), ("base", 80.5)]))
        );
        assert!(published_prices(r#"{"min_grt_per_30_days": {"mainnet": "45"}}"#).is_err());
        assert!(published_prices(r#"{"about": []}"#).is_err());
    }

    #[test]
    fn test_minimal_config() {
        Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();
    }

    /// Writes the minimal example with its `[graph_tally.*]` tables renamed to `[tap.*]`.
    fn write_legacy_tap_config() -> PathBuf {
        let legacy = fs::read_to_string("minimal-config-example.toml")
            .unwrap()
            .replace("[graph_tally.", "[tap.");
        let path = PathBuf::from("legacy-tap-config.toml");
        fs::write(&path, legacy).unwrap();
        path
    }

    #[sealed_test(files = ["minimal-config-example.toml"])]
    #[traced_test]
    fn test_legacy_tap_section_is_read_as_graph_tally() {
        let current = Config::parse(
            ConfigPrefix::GraphTallyAgent,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();
        let legacy = Config::parse(
            ConfigPrefix::GraphTallyAgent,
            Some(&write_legacy_tap_config()),
        )
        .unwrap();

        assert_eq!(legacy, current);
        assert!(logs_contain(
            "The `[tap]` configuration section is deprecated"
        ));
    }

    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_legacy_tap_env_var_is_read_as_graph_tally() {
        env::set_var("TAP_AGENT_TAP__SENDER_TIMEOUT_SECS", "123");
        let config = Config::parse(
            ConfigPrefix::GraphTallyAgent,
            Some(&write_legacy_tap_config()),
        )
        .unwrap();

        assert_eq!(
            config.graph_tally.sender_timeout_secs,
            std::time::Duration::from_secs(123)
        );
    }

    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_tap_and_graph_tally_together_is_an_error() {
        // The file uses `[graph_tally]`, the variable the deprecated `[tap]`.
        env::set_var("TAP_AGENT_TAP__SENDER_TIMEOUT_SECS", "123");
        let err = Config::parse(
            ConfigPrefix::GraphTallyAgent,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap_err();

        assert!(err.contains("Both `[tap]` and `[graph_tally]`"), "{err}");
    }

    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_graph_tally_agent_env_prefix() {
        env::set_var("GRAPH_TALLY_AGENT_GRAPH_TALLY__SENDER_TIMEOUT_SECS", "45");
        let config = Config::parse(
            ConfigPrefix::GraphTallyAgent,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();

        assert_eq!(
            config.graph_tally.sender_timeout_secs,
            std::time::Duration::from_secs(45)
        );
    }

    #[sealed_test(files = ["minimal-config-example.toml"])]
    #[traced_test]
    fn test_graph_tally_agent_env_prefix_wins_over_tap_agent() {
        env::set_var("TAP_AGENT_GRAPH_TALLY__SENDER_TIMEOUT_SECS", "123");
        env::set_var("GRAPH_TALLY_AGENT_GRAPH_TALLY__SENDER_TIMEOUT_SECS", "45");
        let config = Config::parse(
            ConfigPrefix::GraphTallyAgent,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();

        assert_eq!(
            config.graph_tally.sender_timeout_secs,
            std::time::Duration::from_secs(45)
        );
        assert!(logs_contain(
            "The `TAP_AGENT_` environment variable prefix is deprecated"
        ));
    }

    #[cfg(unix)]
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_non_utf8_environment_variable_does_not_stop_config_parsing() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        // An unrelated variable holding a Latin-1 path, which is not valid UTF-8.
        env::set_var("UNRELATED_LATIN1_PATH", OsStr::from_bytes(b"/data/caf\xe9"));
        Config::parse(
            ConfigPrefix::GraphTallyAgent,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[sealed_test(files = ["minimal-config-example.toml"])]
    #[traced_test]
    fn test_tap_agent_variable_that_is_not_utf8_still_warns() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        // The loader reads this variable, so its user needs the deprecation warning.
        env::set_var(
            OsStr::from_bytes(b"TAP_AGENT_UNUSED_\xe9"),
            OsStr::from_bytes(b"caf\xe9"),
        );
        Config::parse(
            ConfigPrefix::GraphTallyAgent,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();

        assert!(logs_contain(
            "The `TAP_AGENT_` environment variable prefix is deprecated"
        ));
    }

    #[sealed_test(files = ["minimal-config-example.toml"])]
    #[traced_test]
    fn test_lowercase_tap_agent_prefix_still_warns() {
        env::set_var("tap_agent_graph_tally__sender_timeout_secs", "123");
        let config = Config::parse(
            ConfigPrefix::GraphTallyAgent,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();

        assert_eq!(
            config.graph_tally.sender_timeout_secs,
            std::time::Duration::from_secs(123)
        );
        assert!(logs_contain(
            "The `TAP_AGENT_` environment variable prefix is deprecated"
        ));
    }

    #[sealed_test(files = ["minimal-config-example.toml"])]
    #[traced_test]
    fn test_status_body_limit_above_the_overall_limit_warns() {
        env::set_var(
            "INDEXER_SERVICE_SERVICE__MAX_STATUS_REQUEST_BODY_SIZE",
            "4194304",
        );
        Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();

        assert!(logs_contain(
            "is larger than `service.max_request_body_size`"
        ));
    }

    /// Environment variables and unquoted TOML give numbers, which must keep the value as written.
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_min_query_fee_written_as_a_number_keeps_its_value() {
        env::set_var("INDEXER_SERVICE_SERVICE__MIN_QUERY_FEE__USD", "0.00001");
        env::set_var(
            "INDEXER_SERVICE_SERVICE__MIN_QUERY_FEE__FIXED_GRT_PRICE_USD",
            "2",
        );
        let config = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();

        let min_query_fee = config.service.min_query_fee.unwrap();
        assert_eq!(
            min_query_fee.usd,
            "0.00001".parse::<bigdecimal::BigDecimal>().unwrap()
        );
        assert_eq!(
            min_query_fee.fixed_grt_price_usd,
            Some(bigdecimal::BigDecimal::from(2))
        );

        let unquoted: crate::MinQueryFeeConfig =
            toml::from_str("usd = 0.0135\nfixed_grt_price_usd = \"0.5\"").unwrap();
        assert_eq!(
            unquoted.usd,
            "0.0135".parse::<bigdecimal::BigDecimal>().unwrap()
        );
        assert_eq!(unquoted.fixed_grt_price_usd, Some("0.5".parse().unwrap()));
    }

    /// Gateways ask /cost about every deployment an indexer serves in 1 request, so the default
    /// limit must cover the largest indexers.
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_default_cost_model_batch_size_covers_large_indexers() {
        let config = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();
        assert!(config.service.max_cost_model_batch_size >= 10_000);
    }

    fn min_query_fee_problem(
        chain_id: crate::TheGraphChainId,
        usd: &str,
        rpc_url: Option<&str>,
        fixed_grt_price_usd: Option<&str>,
    ) -> Option<String> {
        let config = crate::MinQueryFeeConfig {
            usd: usd.parse().unwrap(),
            rpc_url: rpc_url.map(|url| url.parse().unwrap()),
            fixed_grt_price_usd: fixed_grt_price_usd.map(|price| price.parse().unwrap()),
        };
        config.validate(chain_id).err()
    }

    #[test]
    fn test_min_query_fee_needs_exactly_1_source_for_the_price_of_grt() {
        let rpc = Some("https://arb1.arbitrum.io/rpc");
        let arbitrum = || crate::TheGraphChainId::Arbitrum;
        assert_eq!(
            min_query_fee_problem(arbitrum(), "0.00001", rpc, None),
            None
        );
        assert_eq!(
            min_query_fee_problem(
                crate::TheGraphChainId::ArbitrumSepolia,
                "0.00001",
                None,
                Some("0.01")
            ),
            None
        );

        let problems = [
            min_query_fee_problem(
                crate::TheGraphChainId::ArbitrumSepolia,
                "0.00001",
                rpc,
                None,
            ),
            min_query_fee_problem(arbitrum(), "0.00001", rpc, Some("0.01")),
            min_query_fee_problem(arbitrum(), "0.00001", None, None),
            min_query_fee_problem(arbitrum(), "0", rpc, None),
            min_query_fee_problem(arbitrum(), "0.00001", None, Some("0")),
            min_query_fee_problem(arbitrum(), "1e-1000000000", rpc, None),
        ];
        for problem in problems {
            assert!(problem.is_some_and(|problem| problem.contains("service.min_query_fee")));
        }
    }

    #[test]
    fn test_maximal_config() {
        // Generate full config by deserializing the minimal config and let the code fill in the defaults.
        let mut max_config = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();
        max_config.graph_tally.trusted_senders =
            HashSet::from([address!("deadbeefcafebabedeadbeefcafebabedeadbeef")]);
        max_config.dips = Some(crate::DipsConfig {
            min_grt_per_billion_entities_per_30_days: crate::GRT::from_grt("200"),
            recurring_collector: Some(address!("cccccccccccccccccccccccccccccccccccccccc")),
            ..Default::default()
        });
        max_config.subgraphs.indexing_payments = Some(crate::SubgraphConfig {
            query_url: "http://example.com/indexing-payments-subgraph"
                .parse()
                .unwrap(),
            query_auth_token: None,
            deployment_id: None,
            syncing_interval_secs: std::time::Duration::from_secs(60),
        });
        max_config.service.min_query_fee = Some(crate::MinQueryFeeConfig {
            usd: "0.00001".parse().unwrap(),
            rpc_url: Some("https://arb1.arbitrum.io/rpc".parse().unwrap()),
            fixed_grt_price_usd: None,
        });

        let max_config_file: Config = toml::from_str(
            fs::read_to_string("maximal-config-example.toml")
                .unwrap()
                .as_str(),
        )
        .unwrap();

        assert_eq!(max_config, max_config_file);
    }

    /// Test backwards compatibility: configs with deprecated [horizon] section should still work
    #[sealed_test(files = ["minimal-config-example.toml", "default_values.toml"])]
    #[allow(deprecated)]
    fn test_horizon_enabled_backwards_compatibility() {
        // Test with horizon.enabled = true via environment variable
        env::set_var("INDEXER_SERVICE_HORIZON__ENABLED", "true");
        let config_with_horizon_true = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();
        assert_eq!(config_with_horizon_true.horizon.enabled, Some(true));
        env::remove_var("INDEXER_SERVICE_HORIZON__ENABLED");

        // Test with horizon.enabled = false via environment variable
        env::set_var("INDEXER_SERVICE_HORIZON__ENABLED", "false");
        let config_with_horizon_false = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();
        assert_eq!(config_with_horizon_false.horizon.enabled, Some(false));
        env::remove_var("INDEXER_SERVICE_HORIZON__ENABLED");

        // Test without horizon section (uses default)
        let config_without_horizon = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();
        // Default is None since #[serde(default)] on Option<bool> defaults to None
        assert_eq!(config_without_horizon.horizon.enabled, None);
    }

    // Test that we can load config with unknown fields, in particular coming from environment variables
    #[sealed_test(files = ["minimal-config-example.toml"])]
    #[traced_test]
    fn test_unknown_fields() {
        // Add environment variable that would correspond to an unknown field
        std::env::set_var("INDEXER_SERVICE_PLUMBUS", "howisitmade?");

        Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();

        assert!(logs_contain(
            "Ignoring unknown configuration field: plumbus"
        ));
    }

    // Test that we can fill in mandatory config fields missing from the config file with
    // environment variables
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_fill_in_missing_with_env() {
        let mut minimal_config: toml::Value = toml::from_str(
            fs::read_to_string("minimal-config-example.toml")
                .unwrap()
                .as_str(),
        )
        .unwrap();
        // Remove the subgraphs.network.query_url field from minimal config
        minimal_config
            .get_mut("subgraphs")
            .unwrap()
            .get_mut("network")
            .unwrap()
            .as_table_mut()
            .unwrap()
            .remove("query_url");

        // Save the modified minimal config to a named temporary file using tempfile
        let temp_minimal_config_path = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            temp_minimal_config_path.path(),
            toml::to_string(&minimal_config).unwrap(),
        )
        .unwrap();

        // This should fail because the subgraphs.network.query_url field is missing
        Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from(temp_minimal_config_path.path())).as_ref(),
        )
        .unwrap_err();

        let test_value = "http://localhost:8000/testvalue";
        env::set_var("INDEXER_SERVICE_SUBGRAPHS__NETWORK__QUERY_URL", test_value);

        let config = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from(temp_minimal_config_path.path())).as_ref(),
        )
        .unwrap();

        assert_eq!(
            config.subgraphs.network.config.query_url.as_str(),
            test_value
        );
    }

    // Test that we can override nested config values with environment variables
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_override_with_env() {
        let test_value = "http://localhost:8000/testvalue";
        env::set_var("INDEXER_SERVICE_SUBGRAPHS__NETWORK__QUERY_URL", test_value);

        let config = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();

        assert_eq!(
            config.subgraphs.network.config.query_url.as_str(),
            test_value
        );
    }

    #[test]
    fn test_ignore_empty_values() {
        env::set_var("INDEXER_TEST1", "123");
        env::set_var("INDEXER_TEST2", "");
        env::set_var("INDEXER_TEST3__TEST1", "123");
        env::set_var("INDEXER_TEST3__TEST2", "");

        let env = Config::from_env_ignore_empty(SHARED_PREFIX);

        let values: Vec<_> = env.iter().collect();

        assert_eq!(values.len(), 2);

        assert_eq!(values[0], (Uncased::new("test1"), "123".to_string()));
        assert_eq!(values[1], (Uncased::new("test3.test1"), "123".to_string()));
    }

    // Test to check substitute_env_vars function is substituting env variables
    // indexers can use ${ENV_VAR_NAME} to point to the required env variable
    #[test]
    fn test_substitution_using_regex() {
        // Set up environment variables
        env::set_var("TEST_VAR1", "changed_value_1");

        let input = r#"
            [section1]
            key1 = "${TEST_VAR1}"
            key2 = "${TEST_VAR-default}"
            key3 = "{{TEST_VAR3}}"

            [section2]
            key4 = "prefix_${TEST_VAR1}_${TEST_VAR-default}_suffix"
            key5 = "a_key_without_substitution"
        "#
        .to_string();

        let expected_output = r#"
            [section1]
            key1 = "changed_value_1"
            key2 = "${TEST_VAR-default}"
            key3 = "{{TEST_VAR3}}"

            [section2]
            key4 = "prefix_changed_value_1_${TEST_VAR-default}_suffix"
            key5 = "a_key_without_substitution"
        "#
        .to_string();

        let result = Config::substitute_env_vars(input).expect("error substiting env variables");

        assert_eq!(
            result.trim(),
            expected_output.trim(),
            "Environment variable substitution failed"
        );

        // Clean up environment variables
        env::remove_var("TEST_VAR1");
    }
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_parse_with_env_substitution_and_overrides() {
        let mut minimal_config: toml::Value = toml::from_str(
            fs::read_to_string("minimal-config-example.toml")
                .unwrap()
                .as_str(),
        )
        .unwrap();
        // Change the subgraphs query_url to an env variable
        minimal_config
            .get_mut("subgraphs")
            .unwrap()
            .get_mut("network")
            .unwrap()
            .as_table_mut()
            .unwrap()
            .insert(
                String::from("query_url"),
                toml::Value::String("${QUERY_URL}".to_string()),
            );

        // Save the modified minimal config to a named temporary file using tempfile
        let temp_minimal_config_path = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            temp_minimal_config_path.path(),
            toml::to_string(&minimal_config).unwrap(),
        )
        .unwrap();

        // This should fail because the QUERY_URL env variable is not setup
        Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from(temp_minimal_config_path.path())).as_ref(),
        )
        .unwrap_err();

        let test_value = "http://localhost:8000/testvalue";
        env::set_var("QUERY_URL", test_value);

        let config = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from(temp_minimal_config_path.path())).as_ref(),
        )
        .unwrap();

        assert_eq!(
            config.subgraphs.network.config.query_url.as_str(),
            test_value
        );
    }
    #[test]
    fn test_url_format() {
        let data = DatabaseConfig::PostgresVars {
            host: String::from("postgres"),
            port: Some(1234),
            user: String::from("postgres"),
            password: Some(String::from("postgres")),
            database: String::from("postgres"),
        };
        let formated_data = data.get_formated_postgres_url();
        assert_eq!(
            formated_data.as_str(),
            "postgres://postgres:postgres@postgres:1234/postgres"
        );

        let data = DatabaseConfig::PostgresVars {
            host: String::from("postgres"),
            port: None,
            user: String::from("postgres"),
            password: None,
            database: String::from("postgres"),
        };
        let formated_data = data.get_formated_postgres_url();
        assert_eq!(
            formated_data.as_str(),
            "postgres://postgres@postgres/postgres"
        );
    }

    // Test that we can fill in mandatory config fields missing from the config file with
    // environment variables
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_change_db_config_with_individual_vars() {
        let mut minimal_config: toml::Value = toml::from_str(
            fs::read_to_string("minimal-config-example.toml")
                .unwrap()
                .as_str(),
        )
        .unwrap();
        // Remove the database.postgres_url field from minimal config
        minimal_config
            .get_mut("database")
            .unwrap()
            .as_table_mut()
            .unwrap()
            .remove("postgres_url");

        let database_table = minimal_config
            .get_mut("database")
            .unwrap()
            .as_table_mut()
            .unwrap();
        database_table.insert(
            "host".to_string(),
            toml::Value::String("postgres".to_string()),
        );
        database_table.insert(
            "user".to_string(),
            toml::Value::String("postgres".to_string()),
        );
        database_table.insert(
            "database".to_string(),
            toml::Value::String("postgres".to_string()),
        );

        // Save the modified minimal config to a named temporary file using tempfile
        let temp_minimal_config_path = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            temp_minimal_config_path.path(),
            toml::to_string(&minimal_config).unwrap(),
        )
        .unwrap();

        // Parse the config with new datbase vars
        let config = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from(temp_minimal_config_path.path())).as_ref(),
        )
        .unwrap();

        assert_eq!(
            config.database.get_formated_postgres_url().as_str(),
            "postgres://postgres@postgres/postgres"
        );
    }

    // Test that we can fill in mandatory config fields missing from the config file with
    // environment variables
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_fill_in_missing_with_shared_env() {
        let mut minimal_config: toml::Value = toml::from_str(
            fs::read_to_string("minimal-config-example.toml")
                .unwrap()
                .as_str(),
        )
        .unwrap();
        // Remove the database.postgres_url field from minimal config
        minimal_config
            .get_mut("database")
            .unwrap()
            .as_table_mut()
            .unwrap()
            .remove("postgres_url");

        // Save the modified minimal config to a named temporary file using tempfile
        let temp_minimal_config_path = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            temp_minimal_config_path.path(),
            toml::to_string(&minimal_config).unwrap(),
        )
        .unwrap();

        // No need to parse since from another test we know parsing at this point it will fail

        let test_value = "postgres://postgres@postgres:5432/postgres";
        env::set_var("INDEXER_DATABASE__POSTGRES_URL", test_value);

        let config = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from(temp_minimal_config_path.path())).as_ref(),
        )
        .unwrap();

        assert_eq!(
            config.database.get_formated_postgres_url().as_str(),
            test_value
        );
    }

    const MNEMONIC_1: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    const MNEMONIC_2: &str = "zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo zoo wrong";
    const MNEMONIC_3: &str =
        "legal winner thank year wave sausage worth useful legal winner thank yellow";

    /// Test that duplicate mnemonics in both operator_mnemonic and operator_mnemonics
    /// are deduplicated.
    #[test]
    fn test_get_operator_mnemonics_deduplication() {
        let mnemonic = Mnemonic::from_str(MNEMONIC_1).unwrap();

        // Same mnemonic in both fields
        let config = IndexerConfig {
            indexer_address: Address::ZERO,
            operator_mnemonic: Some(mnemonic.clone()),
            operator_mnemonics: Some(vec![mnemonic.clone()]),
        };

        let result = config.get_operator_mnemonics();

        assert_eq!(
            result.len(),
            1,
            "Duplicate mnemonics should be deduplicated"
        );
        assert_eq!(result[0], mnemonic);
    }

    /// Test that order is preserved: singular field first, then plural field entries.
    #[test]
    fn test_get_operator_mnemonics_order_preserved() {
        let mnemonic_1 = Mnemonic::from_str(MNEMONIC_1).unwrap();
        let mnemonic_2 = Mnemonic::from_str(MNEMONIC_2).unwrap();
        let mnemonic_3 = Mnemonic::from_str(MNEMONIC_3).unwrap();

        let config = IndexerConfig {
            indexer_address: Address::ZERO,
            operator_mnemonic: Some(mnemonic_1.clone()),
            operator_mnemonics: Some(vec![mnemonic_2.clone(), mnemonic_3.clone()]),
        };

        let result = config.get_operator_mnemonics();

        assert_eq!(result.len(), 3, "Should have 3 distinct mnemonics");
        assert_eq!(
            result[0], mnemonic_1,
            "First should be from operator_mnemonic"
        );
        assert_eq!(
            result[1], mnemonic_2,
            "Second should be first from operator_mnemonics"
        );
        assert_eq!(
            result[2], mnemonic_3,
            "Third should be second from operator_mnemonics"
        );
    }

    /// Test combining both fields with partial overlap produces correct merged result.
    #[test]
    fn test_get_operator_mnemonics_combined_with_overlap() {
        let mnemonic_1 = Mnemonic::from_str(MNEMONIC_1).unwrap();
        let mnemonic_2 = Mnemonic::from_str(MNEMONIC_2).unwrap();
        let mnemonic_3 = Mnemonic::from_str(MNEMONIC_3).unwrap();

        // mnemonic_1 is in both fields (should be deduplicated)
        // mnemonic_2 and mnemonic_3 are only in operator_mnemonics
        let config = IndexerConfig {
            indexer_address: Address::ZERO,
            operator_mnemonic: Some(mnemonic_1.clone()),
            operator_mnemonics: Some(vec![
                mnemonic_1.clone(), // duplicate
                mnemonic_2.clone(),
                mnemonic_3.clone(),
            ]),
        };

        let result = config.get_operator_mnemonics();

        assert_eq!(
            result.len(),
            3,
            "Should have 3 mnemonics after deduplication"
        );
        assert_eq!(result[0], mnemonic_1, "First should be mnemonic_1");
        assert_eq!(result[1], mnemonic_2, "Second should be mnemonic_2");
        assert_eq!(result[2], mnemonic_3, "Third should be mnemonic_3");
    }

    /// Test that only operator_mnemonic (singular) works correctly.
    #[test]
    fn test_get_operator_mnemonics_singular_only() {
        let mnemonic = Mnemonic::from_str(MNEMONIC_1).unwrap();

        let config = IndexerConfig {
            indexer_address: Address::ZERO,
            operator_mnemonic: Some(mnemonic.clone()),
            operator_mnemonics: None,
        };

        let result = config.get_operator_mnemonics();

        assert_eq!(result.len(), 1);
        assert_eq!(result[0], mnemonic);
    }

    /// Test that only operator_mnemonics (plural) works correctly.
    #[test]
    fn test_get_operator_mnemonics_plural_only() {
        let mnemonic_1 = Mnemonic::from_str(MNEMONIC_1).unwrap();
        let mnemonic_2 = Mnemonic::from_str(MNEMONIC_2).unwrap();

        let config = IndexerConfig {
            indexer_address: Address::ZERO,
            operator_mnemonic: None,
            operator_mnemonics: Some(vec![mnemonic_1.clone(), mnemonic_2.clone()]),
        };

        let result = config.get_operator_mnemonics();

        assert_eq!(result.len(), 2);
        assert_eq!(result[0], mnemonic_1);
        assert_eq!(result[1], mnemonic_2);
    }

    /// Test that config validation rejects when no operator mnemonics are configured.
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_validation_rejects_missing_operator_mnemonics() {
        let mut minimal_config: toml::Value = toml::from_str(
            fs::read_to_string("minimal-config-example.toml")
                .unwrap()
                .as_str(),
        )
        .unwrap();

        // Remove operator_mnemonic from the config
        minimal_config
            .get_mut("indexer")
            .unwrap()
            .as_table_mut()
            .unwrap()
            .remove("operator_mnemonic");

        // Save to temp file
        let temp_config_path = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            temp_config_path.path(),
            toml::to_string(&minimal_config).unwrap(),
        )
        .unwrap();

        // Parse should fail due to validation
        let result = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from(temp_config_path.path())).as_ref(),
        );

        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .contains("No operator mnemonic configured"));
    }

    fn parse_with_network_setting(key: &str, value: i64) -> Result<Config, String> {
        let mut minimal_config: toml::Value = toml::from_str(
            fs::read_to_string("minimal-config-example.toml")
                .unwrap()
                .as_str(),
        )
        .unwrap();
        minimal_config
            .get_mut("subgraphs")
            .unwrap()
            .get_mut("network")
            .unwrap()
            .as_table_mut()
            .unwrap()
            .insert(key.to_string(), toml::Value::Integer(value));
        let temp_config_path = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            temp_config_path.path(),
            toml::to_string(&minimal_config).unwrap(),
        )
        .unwrap();
        Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from(temp_config_path.path())).as_ref(),
        )
    }

    /// Older example configs set 0 for no limit; the error must say how to get that now.
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_max_signers_per_payer_zero_says_to_remove_the_line() {
        // Arrange & Act
        let result = parse_with_network_setting("max_signers_per_payer", 0);

        // Assert
        let err = result.expect_err("0 should be rejected");
        assert!(
            err.contains("max_signers_per_payer = 0 no longer means no limit")
                && err.contains(
                    "Remove the setting (config line or environment variable) for no limit"
                )
                && err.contains("max_data_staleness_mins no longer accepts 0 either"),
            "got: {err}"
        );
    }

    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_max_signers_per_payer_positive_is_a_cap() {
        // Arrange & Act
        let config = parse_with_network_setting("max_signers_per_payer", 5).unwrap();

        // Assert
        assert_eq!(
            config.subgraphs.network.max_signers_per_payer,
            std::num::NonZeroUsize::new(5)
        );
    }

    /// Older configs set 0 to turn the staleness check off, which is no longer possible.
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_max_data_staleness_mins_zero_says_to_remove_the_line() {
        // Arrange & Act
        let result = parse_with_network_setting("max_data_staleness_mins", 0);

        // Assert
        let err = result.expect_err("0 should be rejected");
        assert!(
            err.contains("max_data_staleness_mins = 0 no longer turns the staleness check off")
                && err.contains("Remove the setting")
                && err.contains("max_signers_per_payer no longer accepts 0 either"),
            "got: {err}"
        );
    }

    /// Test that config validation rejects a non-numeric escrow dust floor.
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_validation_rejects_non_numeric_escrow_min_balance() {
        let mut minimal_config: toml::Value = toml::from_str(
            fs::read_to_string("minimal-config-example.toml")
                .unwrap()
                .as_str(),
        )
        .unwrap();

        minimal_config
            .get_mut("subgraphs")
            .unwrap()
            .get_mut("network")
            .unwrap()
            .as_table_mut()
            .unwrap()
            .insert(
                "escrow_min_balance_grt_wei".to_string(),
                toml::Value::String("not-a-number".to_string()),
            );

        let temp_config_path = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            temp_config_path.path(),
            toml::to_string(&minimal_config).unwrap(),
        )
        .unwrap();

        let result = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from(temp_config_path.path())).as_ref(),
        );

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("escrow_min_balance_grt_wei"));
    }

    /// Test that config validation rejects a metrics port of 0.
    #[sealed_test(files = ["minimal-config-example.toml"])]
    fn test_validation_rejects_zero_metrics_port() {
        let mut minimal_config: toml::Value = toml::from_str(
            fs::read_to_string("minimal-config-example.toml")
                .unwrap()
                .as_str(),
        )
        .unwrap();

        let mut metrics = toml::value::Table::new();
        metrics.insert("port".to_string(), toml::Value::Integer(0));
        minimal_config
            .as_table_mut()
            .unwrap()
            .insert("metrics".to_string(), toml::Value::Table(metrics));

        let temp_config_path = tempfile::NamedTempFile::new().unwrap();
        fs::write(
            temp_config_path.path(),
            toml::to_string(&minimal_config).unwrap(),
        )
        .unwrap();

        let result = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from(temp_config_path.path())).as_ref(),
        );

        assert!(result.is_err());
        assert!(result.unwrap_err().contains("metrics.port"));
    }

    // === DIPS Startup Validation Tests ===

    /// Test that minimal config has no DIPS section (safe default for existing indexers).
    #[test]
    fn test_dips_absent_in_minimal_config() {
        // Arrange & Act
        let config = Config::parse(
            ConfigPrefix::Service,
            Some(PathBuf::from("minimal-config-example.toml")).as_ref(),
        )
        .unwrap();

        // Assert
        assert!(
            config.dips.is_none(),
            "Minimal config should not have DIPS enabled"
        );
    }

    /// Test that DipsConfig defaults have empty supported_networks.
    /// This triggers a warning at startup that all proposals will be rejected.
    #[test]
    fn test_dips_config_defaults_empty_supported_networks() {
        // Arrange & Act
        let dips_config = crate::DipsConfig::default();

        // Assert
        assert!(
            dips_config.supported_networks.is_empty(),
            "Default supported_networks should be empty"
        );
        assert!(
            dips_config.min_grt_per_30_days.is_empty(),
            "Default min_grt_per_30_days should be empty"
        );
    }

    fn maximal_config() -> Config {
        toml::from_str(
            fs::read_to_string("maximal-config-example.toml")
                .unwrap()
                .as_str(),
        )
        .unwrap()
    }

    /// A `[dips]` section written before `dips.port` was removed, and before the collector
    /// and indexing-payments settings existed, must still load. Config loading is shared with
    /// graph-tally-agent, which does not use DIPs, so a DIPs problem here would stop fee collection.
    #[test]
    fn test_old_dips_section_still_loads() {
        // Arrange
        let mut config = maximal_config();
        let dips = config.dips.as_mut().unwrap();
        dips.port = Some("7601".to_string());
        dips.recurring_collector = None;
        config.subgraphs.indexing_payments = None;

        // Act
        let result = config.validate();

        // Assert
        assert!(
            result.is_ok(),
            "an old [dips] section should not stop the config loading, got: {result:?}"
        );
    }

    /// An old `[dips]` section gets every problem in 1 message, the port first, so the operator
    /// can fix them all before the next restart instead of 1 per restart.
    #[test]
    fn test_validate_dips_reports_every_problem_at_once() {
        // Arrange
        let mut config = maximal_config();
        let dips = config.dips.as_mut().unwrap();
        dips.port = Some("7601".to_string());
        dips.recurring_collector = None;
        dips.role_refresh_interval_secs = 0;
        config.subgraphs.indexing_payments = None;

        // Act
        let err = config
            .validate_dips()
            .expect("DIPs is on")
            .expect_err("these settings should be rejected");

        // Assert
        assert!(
            err.starts_with("dips.port is no longer configurable")
                && err.contains(&super::DIPS_GRPC_PORT.to_string()),
            "the port problem should come first and name the port the payer dials, got: {err}"
        );
        for setting in [
            "dips.recurring_collector",
            "subgraphs.indexing_payments",
            "dips.role_refresh_interval_secs",
        ] {
            assert!(err.contains(setting), "missing {setting} in: {err}");
        }
    }

    /// The example config must give DIPs everything it needs.
    #[test]
    fn test_validate_dips_accepts_example_config() {
        // Arrange
        let config = maximal_config();

        // Act
        let result = config.validate_dips().expect("the example turns DIPs on");

        // Assert
        assert!(
            result.is_ok(),
            "example [dips] should validate, got: {result:?}"
        );
    }

    /// With 1 proxy, an operator may write 1 string, as an environment variable gives. That must
    /// read as a list rather than stop indexer-service and graph-tally-agent from starting.
    #[test]
    fn test_dips_trusted_proxies_accepts_1_string() {
        // Arrange
        let toml = r#"trusted_proxies = "10.0.0.5, 10.1.0.0/16""#;

        // Act
        let dips: crate::DipsConfig = toml::from_str(toml).unwrap();

        // Assert
        assert_eq!(dips.trusted_proxies, ["10.0.0.5", "10.1.0.0/16"]);
    }

    /// Trusted proxies can be single addresses or CIDR ranges, of either IP version.
    #[test]
    fn test_validate_dips_reads_trusted_proxies() {
        // Arrange
        let mut config = maximal_config();
        config.dips.as_mut().unwrap().trusted_proxies = ["10.0.0.5", " 10.1.0.0/16", "fd00::/8"]
            .map(String::from)
            .to_vec();

        // Act
        let settings = config
            .validate_dips()
            .expect("DIPs is on")
            .expect("these settings should be accepted");

        // Assert
        let expected: Vec<ipnet::IpNet> = ["10.0.0.5/32", "10.1.0.0/16", "fd00::/8"]
            .iter()
            .map(|net| net.parse().unwrap())
            .collect();
        assert_eq!(settings.trusted_proxies, expected);
    }

    /// An entry that is not an address must keep DIPs off and say which entry, rather than be
    /// skipped and leave the operator wondering why the proxy is not trusted.
    #[test]
    fn test_validate_dips_rejects_a_trusted_proxy_that_is_not_an_address() {
        // Arrange
        let mut config = maximal_config();
        config.dips.as_mut().unwrap().trusted_proxies = vec!["proxy.internal".to_string()];

        // Act
        let err = config
            .validate_dips()
            .expect("DIPs is on")
            .expect_err("a host name should be rejected");

        // Assert
        assert!(
            err.contains("dips.trusted_proxies") && err.contains("proxy.internal"),
            "got: {err}"
        );
    }

    /// An entry with host bits set, such as 10.0.0.5/24 copied from the proxy's own interface,
    /// would quietly trust its whole subnet, so it must be refused with the 2 likely meanings.
    #[test]
    fn test_validate_dips_rejects_a_trusted_proxy_range_with_host_bits() {
        // Arrange
        let mut config = maximal_config();
        config.dips.as_mut().unwrap().trusted_proxies = vec!["10.0.0.5/24".to_string()];

        // Act
        let err = config
            .validate_dips()
            .expect("DIPs is on")
            .expect_err("a range with host bits should be rejected");

        // Assert
        assert!(
            err.contains("\"10.0.0.5\"") && err.contains("\"10.0.0.0/24\""),
            "got: {err}"
        );
    }

    /// A peer on a dual-stack socket is compared in IPv4 form, so an entry written the way such a
    /// peer is displayed, ::ffff:10.0.0.5, must be read as IPv4 or it would never match.
    #[test]
    fn test_validate_dips_reads_ipv4_mapped_trusted_proxies_as_ipv4() {
        // Arrange
        let mut config = maximal_config();
        config.dips.as_mut().unwrap().trusted_proxies = ["::ffff:10.0.0.5", "::ffff:10.1.0.0/112"]
            .map(String::from)
            .to_vec();

        // Act
        let settings = config
            .validate_dips()
            .expect("DIPs is on")
            .expect("these settings should be accepted");

        // Assert
        let expected: Vec<ipnet::IpNet> = ["10.0.0.5/32", "10.1.0.0/16"]
            .iter()
            .map(|net| net.parse().unwrap())
            .collect();
        assert_eq!(settings.trusted_proxies, expected);
    }

    /// Without a `[dips]` section there is nothing for DIPs to check.
    #[test]
    fn test_validate_dips_is_none_without_dips() {
        // Arrange
        let mut config = maximal_config();
        config.dips = None;

        // Act
        let result = config.validate_dips();

        // Assert
        assert!(result.is_none());
    }

    /// A revoked sender is accepted until the next role refresh, so the default refresh must be
    /// minutes, not a day. The example config shows the default, so the 2 must agree.
    #[test]
    fn test_dips_role_refresh_default_applies_revocations_within_minutes() {
        // Arrange
        let example = maximal_config().dips.expect("the example turns DIPs on");

        // Act
        let default = crate::DipsConfig::default();

        // Assert
        assert_eq!(default.role_refresh_interval_secs, 300);
        assert_eq!(
            example.role_refresh_interval_secs, default.role_refresh_interval_secs,
            "the example config should show the default role refresh interval"
        );
    }

    /// Test that maximal config with DIPS section parses correctly.
    #[test]
    fn test_dips_maximal_config_parses() {
        // Arrange & Act
        let config: Config = toml::from_str(
            fs::read_to_string("maximal-config-example.toml")
                .unwrap()
                .as_str(),
        )
        .unwrap();

        // Assert
        let dips = config.dips.expect("maximal config should have DIPS");
        assert_eq!(
            dips.min_grt_per_billion_entities_per_30_days,
            crate::GRT::from_grt("200"),
            "min_grt_per_billion_entities_per_30_days should be set in maximal config"
        );
        assert_eq!(
            dips.port, None,
            "the example config must not set dips.port: it is fixed at the port the payer \
             dials, and a config that sets it runs without DIPs"
        );
    }
}
