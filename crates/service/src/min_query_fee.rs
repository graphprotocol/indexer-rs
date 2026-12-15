// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! The lowest fee the service accepts for a paid query. The indexer sets it in US dollars, and
//! the service turns it into GRT with the price of GRT, which it reads again every minute.

use std::{
    str::FromStr,
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{ensure, Context};
use bigdecimal::{num_bigint::BigInt, BigDecimal, RoundingMode, ToPrimitive};
use indexer_config::MinQueryFeeConfig;
use prometheus::{register_counter, register_gauge, Counter, Gauge};
use reqwest::Url;
use sqlx::PgPool;
use thegraph_core::alloy::{
    network::TransactionBuilder,
    primitives::{address, Address, Bytes},
    providers::{Provider, RootProvider},
    rpc::types::TransactionRequest,
    sol,
    sol_types::SolCall,
};
use tokio::{
    sync::watch,
    time::{interval, MissedTickBehavior},
};

use crate::constants::{
    GRT_PRICE_READ_INTERVAL, GRT_PRICE_READ_TIMEOUT, MIN_QUERY_FEE_GRACE_PERIOD,
};

/// The lowest value any receipt may carry, in GRT wei.
const MINIMAL_VALUE: u128 = 1;

/// Gateways turn the published minimum into wei with floating-point maths, which can land a few
/// wei short of it. A receipt may therefore fall short of it by up to 1 part in this many.
const TOLERANCE: u128 = 1_000_000;

const WEI_PER_GRT: u128 = 1_000_000_000_000_000_000;

const ARBITRUM_ONE_CHAIN_ID: u64 = 42161;

/// Chainlink's GRT/USD price feed on Arbitrum One, which gateways read as well.
const GRT_USD_PRICE_FEED: Address = address!("0F38D86FceF4955B705F35c9e41d1A16e0637c73");

sol! {
    function decimals() external view returns (uint8);
    function latestRoundData() external view returns (
        uint80 roundId,
        int256 answer,
        uint256 startedAt,
        uint256 updatedAt,
        uint80 answeredInRound
    );
}

static GRT_PRICE_USD: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "indexer_grt_price_usd",
        "Price of 1 GRT in US dollars that sets the minimum query fee, 0 until one is read"
    )
    .unwrap()
});

static GRT_PRICE_READ_FAILURES: LazyLock<Counter> = LazyLock::new(|| {
    register_counter!(
        "indexer_grt_price_read_failures_total",
        "Failed reads of the price of GRT for the minimum query fee"
    )
    .unwrap()
});

static MIN_QUERY_FEE_GRT: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "indexer_min_query_fee_grt",
        "Minimum query fee in GRT served to gateways, 0 until the price of GRT is read"
    )
    .unwrap()
});

/// The minimum fee and the minimums it recently replaced, in GRT wei.
#[derive(Clone, Debug, Default, PartialEq)]
struct Minimum {
    /// `None` until the price of GRT has been read.
    current: Option<u128>,
    /// Each minimum replaced within the last [`MIN_QUERY_FEE_GRACE_PERIOD`], with when.
    replaced: Vec<(u128, Instant)>,
}

impl Minimum {
    fn changed_to(mut self, minimum: u128, now: Instant) -> Self {
        if self.current == Some(minimum) {
            return self;
        }
        self.replaced.retain(|(_, replaced_at)| {
            now.duration_since(*replaced_at) < MIN_QUERY_FEE_GRACE_PERIOD
        });
        // Before the first minimum the service accepted any fee.
        let replaced = self.current.unwrap_or(MINIMAL_VALUE);
        self.replaced.push((replaced, now));
        self.current = Some(minimum);
        self
    }

    /// The lowest receipt value to accept at `now`. A gateway can take up to
    /// [`MIN_QUERY_FEE_GRACE_PERIOD`] to see a change, so the lowest minimum in force at any
    /// time in that period applies.
    fn lowest_accepted(&self, now: Instant) -> u128 {
        let Some(current) = self.current else {
            return MINIMAL_VALUE;
        };
        let lowest = self
            .replaced
            .iter()
            .filter(|(_, replaced_at)| {
                now.duration_since(*replaced_at) < MIN_QUERY_FEE_GRACE_PERIOD
            })
            .map(|(minimum, _)| *minimum)
            .fold(current, u128::min);
        (lowest - lowest / TOLERANCE).max(MINIMAL_VALUE)
    }
}

/// The minimum fee for a paid query, kept up to date in the background.
#[derive(Clone)]
pub struct MinQueryFee(watch::Receiver<Minimum>);

impl MinQueryFee {
    /// Starts keeping the minimum up to date, or sets none if `config` is `None`.
    pub fn start(config: Option<&MinQueryFeeConfig>, max_receipt_value: u128) -> Self {
        let Some(config) = config else {
            tracing::info!("No minimum query fee is set, so the service accepts any fee");
            return Self(watch::channel(Minimum::default()).1);
        };
        // Report 0 until a price is read, so an alert can tell a missing price from a missing series.
        GRT_PRICE_USD.set(0.0);
        MIN_QUERY_FEE_GRT.set(0.0);
        LazyLock::force(&GRT_PRICE_READ_FAILURES);
        let source = match (&config.rpc_url, &config.fixed_grt_price_usd) {
            (Some(rpc_url), None) => PriceSource::Chainlink(ChainlinkFeed::new(rpc_url.clone())),
            (None, Some(usd_per_grt)) => PriceSource::Fixed(usd_per_grt.clone()),
            _ => unreachable!("the config allows exactly 1 source for the price of GRT"),
        };
        let (sender, receiver) = watch::channel(Minimum::default());
        tokio::spawn(keep_up_to_date(
            config.usd.clone(),
            source,
            max_receipt_value,
            sender,
        ));
        Self(receiver)
    }

    /// The lowest receipt value to accept now, in GRT wei.
    pub fn lowest_accepted(&self) -> u128 {
        self.0.borrow().lowest_accepted(Instant::now())
    }

    /// The minimum as a cost model that gateways read, or `None` while no minimum is in force.
    pub fn cost_model(&self) -> Option<String> {
        self.0.borrow().current.map(cost_model)
    }

    #[cfg(test)]
    fn of(minimum: Minimum) -> Self {
        Self(watch::channel(minimum).1)
    }

    /// A minimum of `wei` that applies in full.
    #[cfg(test)]
    pub fn fixed_for_test(wei: u128) -> Self {
        Self::of(Minimum {
            current: Some(wei),
            replaced: Vec::new(),
        })
    }
}

async fn keep_up_to_date(
    usd: BigDecimal,
    mut source: PriceSource,
    max_receipt_value: u128,
    sender: watch::Sender<Minimum>,
) {
    let mut timer = interval(GRT_PRICE_READ_INTERVAL);
    timer.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        timer.tick().await;
        let usd_per_grt = match read_price(&mut source, GRT_PRICE_READ_TIMEOUT).await {
            Ok(usd_per_grt) => usd_per_grt,
            Err(error) => {
                GRT_PRICE_READ_FAILURES.inc();
                if sender.borrow().current.is_none() {
                    tracing::error!(
                        error = format!("{error:#}"),
                        "Could not read the price of GRT, so no minimum query fee is in force \
                        and the service accepts any fee"
                    );
                } else {
                    tracing::warn!(
                        error = format!("{error:#}"),
                        "Could not read the price of GRT; keeping the last minimum query fee"
                    );
                }
                continue;
            }
        };
        GRT_PRICE_USD.set(usd_per_grt.to_f64().unwrap_or_default());
        let Some(minimum) = minimum_wei(&usd, &usd_per_grt) else {
            tracing::error!(%usd, %usd_per_grt, "The minimum query fee is too large to use");
            continue;
        };
        MIN_QUERY_FEE_GRT.set(minimum as f64 / WEI_PER_GRT as f64);
        if minimum > max_receipt_value {
            tracing::error!(
                min_query_fee = format_grt(minimum),
                max_receipt_value_grt = format_grt(max_receipt_value),
                "The minimum query fee is above service.tap.max_receipt_value_grt, so the \
                service refuses every paid query"
            );
        }
        if sender.borrow().current != Some(minimum) {
            tracing::info!(
                %usd,
                %usd_per_grt,
                min_query_fee_grt = format_grt(minimum),
                "Minimum query fee set"
            );
        }
        sender.send_modify(|current| {
            *current = std::mem::take(current).changed_to(minimum, Instant::now())
        });
        if let PriceSource::Fixed(_) = source {
            break;
        }
    }
}

/// The price of 1 GRT in US dollars, or an error if `source` takes longer than `timeout`.
async fn read_price(source: &mut PriceSource, timeout: Duration) -> anyhow::Result<BigDecimal> {
    tokio::time::timeout(timeout, source.read())
        .await
        .unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "the price feed did not answer within {timeout:?}"
            ))
        })
}

enum PriceSource {
    Chainlink(ChainlinkFeed),
    Fixed(BigDecimal),
}

impl PriceSource {
    /// The price of 1 GRT in US dollars.
    async fn read(&mut self) -> anyhow::Result<BigDecimal> {
        match self {
            PriceSource::Chainlink(feed) => feed.read().await,
            PriceSource::Fixed(usd_per_grt) => Ok(usd_per_grt.clone()),
        }
    }
}

struct ChainlinkFeed {
    provider: RootProvider,
    /// Read once, along with a check that the RPC serves Arbitrum One.
    decimals: Option<u8>,
}

impl ChainlinkFeed {
    fn new(rpc_url: Url) -> Self {
        Self {
            provider: RootProvider::new_http(rpc_url),
            decimals: None,
        }
    }

    async fn read(&mut self) -> anyhow::Result<BigDecimal> {
        let decimals = match self.decimals {
            Some(decimals) => decimals,
            None => {
                let chain_id = self
                    .provider
                    .get_chain_id()
                    .await
                    .context("reading the chain id from service.min_query_fee.rpc_url")?;
                ensure!(
                    chain_id == ARBITRUM_ONE_CHAIN_ID,
                    "service.min_query_fee.rpc_url serves chain {chain_id}, not Arbitrum One"
                );
                let output = self.call(decimalsCall {}.abi_encode()).await?;
                let decimals = decimalsCall::abi_decode_returns(&output)
                    .context("decoding the price feed's decimals")?;
                *self.decimals.insert(decimals)
            }
        };
        let output = self.call(latestRoundDataCall {}.abi_encode()).await?;
        let round = latestRoundDataCall::abi_decode_returns(&output)
            .context("decoding the price feed's latest round")?;
        ensure!(
            round.answer.is_positive(),
            "the price feed reports a price of {}",
            round.answer
        );
        let answer = BigInt::from_str(&round.answer.to_string())?;
        Ok(BigDecimal::new(answer, decimals.into()))
    }

    async fn call(&self, input: Vec<u8>) -> anyhow::Result<Bytes> {
        let request = TransactionRequest::default()
            .with_to(GRT_USD_PRICE_FEED)
            .with_input(input);
        self.provider
            .call(request)
            .await
            .context("calling the GRT/USD price feed through service.min_query_fee.rpc_url")
    }
}

/// `usd` US dollars in GRT wei, at `usd_per_grt` US dollars per GRT, rounded up.
fn minimum_wei(usd: &BigDecimal, usd_per_grt: &BigDecimal) -> Option<u128> {
    if *usd_per_grt <= BigDecimal::from(0) {
        return None;
    }
    (usd * BigDecimal::from(WEI_PER_GRT) / usd_per_grt)
        .with_scale_round(0, RoundingMode::Ceiling)
        .to_u128()
}

/// `default => x;` with `x` the minimum in GRT, written out in full so gateways read it exactly.
fn cost_model(minimum: u128) -> String {
    format!("default => {};", format_grt(minimum))
}

fn format_grt(wei: u128) -> String {
    let fraction = format!("{:018}", wei % WEI_PER_GRT);
    let fraction = fraction.trim_end_matches('0');
    match fraction {
        "" => format!("{}", wei / WEI_PER_GRT),
        _ => format!("{}.{fraction}", wei / WEI_PER_GRT),
    }
}

/// Warns about cost models left in the database, which no longer set a price, so an indexer
/// that relied on one learns to set `service.min_query_fee` instead.
pub async fn warn_about_unused_cost_models(pool: PgPool) {
    match count_cost_models(&pool).await {
        Ok(0) => {}
        Ok(count) => tracing::warn!(
            count,
            "Cost models in the database no longer set a minimum query fee. Set \
            service.min_query_fee in the config instead"
        ),
        Err(error) => tracing::debug!(%error, "Could not count cost models in the database"),
    }
}

async fn count_cost_models(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(r#"SELECT COUNT(*) FROM "CostModels" WHERE model IS NOT NULL"#)
        .fetch_one(pool)
        .await
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use bigdecimal::BigDecimal;
    use serde_json::{json, Value};
    use wiremock::{matchers::method, Mock, MockServer, Request, ResponseTemplate};

    use super::*;

    fn usd(value: &str) -> BigDecimal {
        BigDecimal::from_str(value).unwrap()
    }

    #[test]
    fn turns_us_dollars_into_grt_wei_rounded_up() {
        // $0.00001 at $0.01353404 per GRT is 0.000738877674367742... GRT.
        assert_eq!(
            minimum_wei(&usd("0.00001"), &usd("0.01353404")),
            Some(738_877_674_367_743)
        );
        assert_eq!(
            minimum_wei(&usd("0.01"), &usd("0.5")),
            Some(20_000_000_000_000_000)
        );
        assert_eq!(minimum_wei(&usd("0.01"), &usd("0")), None);
    }

    #[test]
    fn writes_the_minimum_as_a_cost_model_gateways_read() {
        assert_eq!(
            cost_model(738_877_674_367_743),
            "default => 0.000738877674367743;"
        );
        assert_eq!(cost_model(20_000_000_000_000_000), "default => 0.02;");
        assert_eq!(cost_model(2 * WEI_PER_GRT), "default => 2;");
    }

    #[test]
    fn a_minimum_applies_once_gateways_have_had_time_to_see_it() {
        let start = Instant::now();
        let minimum = Minimum::default().changed_to(1_000_000_000, start);

        assert_eq!(minimum.lowest_accepted(start), MINIMAL_VALUE);
        let later = start + MIN_QUERY_FEE_GRACE_PERIOD;
        assert_eq!(minimum.lowest_accepted(later), 1_000_000_000 - 1_000);
    }

    #[test]
    fn the_old_minimum_is_accepted_for_a_while_after_it_rises() {
        let start = Instant::now();
        let minimum = Minimum::default()
            .changed_to(1_000_000_000, start)
            .changed_to(2_000_000_000, start + Duration::from_secs(600));

        let just_after = start + Duration::from_secs(601);
        assert_eq!(minimum.lowest_accepted(just_after), 1_000_000_000 - 1_000);
        let later = just_after + MIN_QUERY_FEE_GRACE_PERIOD;
        assert_eq!(minimum.lowest_accepted(later), 2_000_000_000 - 2_000);
    }

    #[test]
    fn every_minimum_replaced_within_the_grace_period_is_accepted() {
        let start = Instant::now();
        let minimum = Minimum::default()
            .changed_to(1_000_000_000, start)
            .changed_to(2_000_000_000, start + Duration::from_secs(600))
            .changed_to(3_000_000_000, start + Duration::from_secs(660));

        // A gateway may still pay the first minimum, replaced only 61 seconds ago.
        let just_after = start + Duration::from_secs(661);
        assert_eq!(minimum.lowest_accepted(just_after), 1_000_000_000 - 1_000);
        let later = start + Duration::from_secs(600) + MIN_QUERY_FEE_GRACE_PERIOD;
        assert_eq!(minimum.lowest_accepted(later), 2_000_000_000 - 2_000);
    }

    #[test]
    fn no_minimum_accepts_any_fee_but_zero() {
        assert_eq!(Minimum::default().lowest_accepted(Instant::now()), 1);
        assert_eq!(MinQueryFee::of(Minimum::default()).cost_model(), None);
    }

    /// A JSON-RPC server for Chainlink's feed: chain id, 8 decimals and a price of $0.01353404.
    async fn price_feed_rpc(chain_id: u64) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let input = body["params"][0]["input"]
                    .as_str()
                    .or(body["params"][0]["data"].as_str())
                    .unwrap_or_default()
                    .to_string();
                let result = match body["method"].as_str().unwrap() {
                    "eth_chainId" => json!(format!("{chain_id:#x}")),
                    "eth_call" if input.starts_with("0x313ce567") => json!(format!("0x{:064x}", 8)),
                    "eth_call" => json!(format!(
                        "0x{:064x}{:064x}{:064x}{:064x}{:064x}",
                        1, 1_353_404, 0, 0, 1
                    )),
                    other => panic!("unexpected RPC method {other}"),
                };
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc": "2.0", "id": body["id"], "result": result}))
            })
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn reads_the_price_of_grt_from_the_chainlink_feed() {
        let server = price_feed_rpc(ARBITRUM_ONE_CHAIN_ID).await;
        let mut feed = ChainlinkFeed::new(server.uri().parse().unwrap());
        assert_eq!(feed.read().await.unwrap(), usd("0.01353404"));
    }

    #[tokio::test]
    async fn refuses_a_price_feed_on_another_chain() {
        let server = price_feed_rpc(1).await;
        let mut feed = ChainlinkFeed::new(server.uri().parse().unwrap());
        let error = feed.read().await.unwrap_err();
        assert!(error.to_string().contains("not Arbitrum One"), "{error:#}");
    }

    #[tokio::test]
    async fn gives_up_on_a_price_feed_that_does_not_answer() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(60)))
            .mount(&server)
            .await;
        let mut source = PriceSource::Chainlink(ChainlinkFeed::new(server.uri().parse().unwrap()));

        let read = read_price(&mut source, Duration::from_millis(100));
        let error = tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .expect("the read should give up on its own")
            .unwrap_err();
        assert!(error.to_string().contains("did not answer"), "{error:#}");
    }

    #[tokio::test]
    async fn a_fixed_price_sets_the_minimum() {
        let config = MinQueryFeeConfig {
            usd: usd("0.01"),
            rpc_url: None,
            fixed_grt_price_usd: Some(usd("0.5")),
        };
        let fee = MinQueryFee::start(Some(&config), u128::MAX);
        let mut receiver = fee.0.clone();
        receiver
            .wait_for(|minimum| minimum.current.is_some())
            .await
            .unwrap();
        assert_eq!(fee.cost_model().unwrap(), "default => 0.02;");
    }

    #[tokio::test]
    async fn counts_the_cost_models_left_in_the_database() {
        let test_db = test_assets::setup_shared_test_db().await;
        sqlx::query(r#"INSERT INTO "CostModels" (deployment, model) VALUES ('global', 'default => 0.0001;')"#)
            .execute(&test_db.pool)
            .await
            .unwrap();
        assert_eq!(count_cost_models(&test_db.pool).await.unwrap(), 1);
    }
}
