// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! The lowest fee the service accepts for a paid query. The indexer sets it in US dollars, and
//! the service turns it into GRT with the price of GRT, which it reads again every minute.

use std::{
    str::FromStr,
    sync::LazyLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{ensure, Context};
use bigdecimal::{num_bigint::BigInt, BigDecimal, RoundingMode, ToPrimitive};
use indexer_config::MinQueryFeeConfig;
use prometheus::{register_counter, register_gauge, Counter, Gauge};
use reqwest::Url;
use thegraph_core::alloy::{
    network::TransactionBuilder,
    primitives::{address, Address, Bytes},
    providers::{Provider, RootProvider},
    rpc::types::TransactionRequest,
    sol,
    sol_types::SolCall,
};
use tokio::{sync::watch, time::sleep};

use crate::constants::{
    GRT_PRICE_READ_INTERVAL, GRT_PRICE_READ_TIMEOUT, MIN_QUERY_FEE_GRACE_PERIOD,
    MIN_QUERY_FEE_STALE_AFTER,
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
    /// When a live minimum stops applying unless another read succeeds. `None` for a fixed price.
    applies_until: Option<Instant>,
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

    /// Notes a good read of a live price at `now`.
    fn read_at(mut self, now: Instant) -> Self {
        // The service accepted any fee while reads failed, as it does before the first read.
        if self.is_stale(now) {
            self.replaced.push((MINIMAL_VALUE, now));
        }
        self.applies_until = Some(now + MIN_QUERY_FEE_STALE_AFTER);
        self
    }

    /// Whether the minimum will have stopped applying by the read after the one at `now`.
    fn stale_by_next_read(&self, now: Instant) -> bool {
        self.is_stale(now + GRT_PRICE_READ_INTERVAL)
    }

    /// Whether the price reads have failed for so long that the minimum no longer applies.
    fn is_stale(&self, now: Instant) -> bool {
        self.applies_until.is_some_and(|until| now >= until)
    }

    /// The lowest receipt value to accept at `now`. A gateway can take up to
    /// [`MIN_QUERY_FEE_GRACE_PERIOD`] to see a change, so the lowest minimum in force at any
    /// time in that period applies.
    fn lowest_accepted(&self, now: Instant) -> u128 {
        let Some(current) = self.current.filter(|_| !self.is_stale(now)) else {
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
            ..Minimum::default()
        })
    }
}

async fn keep_up_to_date(
    usd: BigDecimal,
    mut source: PriceSource,
    max_receipt_value: u128,
    sender: watch::Sender<Minimum>,
) {
    let mut first_read = true;
    loop {
        if !first_read {
            sleep(until_next_read(SystemTime::now())).await;
        }
        first_read = false;
        let usd_per_grt = match read_price(&mut source, GRT_PRICE_READ_TIMEOUT).await {
            Ok(usd_per_grt) => usd_per_grt,
            Err(error) => {
                GRT_PRICE_READ_FAILURES.inc();
                let is_stale = sender.borrow().stale_by_next_read(Instant::now());
                if sender.borrow().current.is_none() {
                    tracing::error!(
                        error = format!("{error:#}"),
                        "Could not read the price of GRT, so no minimum query fee is in force \
                        and the service accepts any fee"
                    );
                } else if is_stale {
                    tracing::error!(
                        error = format!("{error:#}"),
                        "Could not read the price of GRT for 2 minutes, so the service accepts \
                        any fee until a read succeeds"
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
        if refuses_every_receipt(minimum, max_receipt_value) {
            tracing::error!(
                min_query_fee = format_grt(minimum),
                max_receipt_value_grt = format_grt(max_receipt_value),
                "The minimum query fee is at or above service.tap.max_receipt_value_grt, so \
                the service refuses every paid query"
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
        let is_fixed = matches!(source, PriceSource::Fixed(_));
        let now = Instant::now();
        sender.send_modify(|current| {
            let changed = std::mem::take(current).changed_to(minimum, now);
            *current = if is_fixed {
                changed
            } else {
                changed.read_at(now)
            };
        });
        if is_fixed {
            break;
        }
    }
}

/// How long from `now` until the next read of the price of GRT. Every replica reads at the same
/// clock times, so replicas behind 1 URL switch to a new minimum together rather than up to a
/// minute apart, when 1 would refuse the fee another already serves.
fn until_next_read(now: SystemTime) -> Duration {
    let interval = GRT_PRICE_READ_INTERVAL.as_millis();
    let since_epoch = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    Duration::from_millis((interval - since_epoch % interval) as u64)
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
    rpc_url: Url,
    /// Read once, along with a check that the RPC serves Arbitrum One.
    decimals: Option<u8>,
}

impl ChainlinkFeed {
    fn new(rpc_url: Url) -> Self {
        Self {
            provider: RootProvider::new_http(rpc_url.clone()),
            rpc_url,
            decimals: None,
        }
    }

    /// Reads the price, with the RPC URL cut down to its origin in any error, since the HTTP
    /// client names the full URL and its path or query can hold an API key.
    async fn read(&mut self) -> anyhow::Result<BigDecimal> {
        let origin = format!("{}/…", self.rpc_url.origin().ascii_serialization());
        // The HTTP client sends any user name and password as a header, and names the URL without.
        let mut without_login = self.rpc_url.clone();
        let _ = without_login.set_username("");
        let _ = without_login.set_password(None);
        let urls = [self.rpc_url.to_string(), without_login.to_string()];
        self.read_unredacted().await.map_err(|error| {
            let message = urls.iter().fold(format!("{error:#}"), |message, url| {
                message.replace(url, &origin)
            });
            anyhow::anyhow!(message)
        })
    }

    async fn read_unredacted(&mut self) -> anyhow::Result<BigDecimal> {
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

/// Whether a minimum leaves no receipt the receipt value cap accepts, since it refuses a receipt
/// worth `max_receipt_value` or more.
fn refuses_every_receipt(minimum: u128, max_receipt_value: u128) -> bool {
    minimum >= max_receipt_value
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
    fn every_replica_reads_the_price_at_the_start_of_each_minute() {
        let at = |millis: u64| UNIX_EPOCH + Duration::from_millis(millis);
        assert_eq!(
            until_next_read(at(1_800_000_000_000)),
            GRT_PRICE_READ_INTERVAL
        );
        assert_eq!(
            until_next_read(at(1_800_000_015_500)),
            Duration::from_millis(44_500)
        );
    }

    #[test]
    fn a_live_minimum_stops_applying_once_2_reads_in_a_row_fail() {
        let start = Instant::now();
        let read = start + Duration::from_secs(600);
        let minimum = Minimum::default()
            .changed_to(1_000_000_000, start)
            .read_at(read);

        let stale = read + MIN_QUERY_FEE_STALE_AFTER;
        let just_before = stale - Duration::from_secs(1);
        assert_eq!(minimum.lowest_accepted(just_before), 1_000_000_000 - 1_000);
        assert_eq!(minimum.lowest_accepted(stale), MINIMAL_VALUE);
    }

    #[test]
    fn a_minimum_back_from_failed_reads_applies_once_gateways_have_had_time_to_see_it() {
        let start = Instant::now();
        let back = start + Duration::from_secs(600);
        let minimum = Minimum::default()
            .changed_to(1_000_000_000, start)
            .read_at(start)
            .changed_to(1_000_000_000, back)
            .read_at(back);
        assert_eq!(minimum.lowest_accepted(back), MINIMAL_VALUE);

        let next_read = back + Duration::from_secs(120);
        let minimum = minimum
            .changed_to(1_000_000_000, next_read)
            .read_at(next_read);
        let later = back + MIN_QUERY_FEE_GRACE_PERIOD;
        assert_eq!(minimum.lowest_accepted(later), 1_000_000_000 - 1_000);
    }

    #[test]
    fn the_second_failed_read_in_a_row_reports_that_any_fee_is_accepted() {
        let start = Instant::now();
        let minimum = Minimum::default()
            .changed_to(1_000_000_000, start)
            .read_at(start);

        let first_failure = start + GRT_PRICE_READ_INTERVAL;
        assert!(!minimum.stale_by_next_read(first_failure));
        assert!(minimum.stale_by_next_read(first_failure + GRT_PRICE_READ_INTERVAL));
    }

    #[test]
    fn a_fixed_minimum_never_stops_applying() {
        let start = Instant::now();
        let minimum = Minimum::default().changed_to(1_000_000_000, start);
        let next_day = start + Duration::from_secs(86_400);
        assert_eq!(minimum.lowest_accepted(next_day), 1_000_000_000 - 1_000);
    }

    #[test]
    fn a_minimum_at_the_receipt_value_cap_refuses_every_receipt() {
        assert!(refuses_every_receipt(1_000, 1_000));
        assert!(refuses_every_receipt(1_001, 1_000));
        assert!(!refuses_every_receipt(999, 1_000));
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
    async fn keeps_the_rpc_url_out_of_read_errors() {
        // A port that was just free refuses the connection, and that error names the URL.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let rpc_url = format!("http://127.0.0.1:{port}/v2/SECRET_API_KEY");
        let mut feed = ChainlinkFeed::new(rpc_url.parse().unwrap());

        let error = format!("{:#}", feed.read().await.unwrap_err());
        assert!(!error.contains("SECRET_API_KEY"), "{error}");
        assert!(error.contains(&format!("127.0.0.1:{port}")), "{error}");
    }

    #[tokio::test]
    async fn keeps_the_rpc_url_path_out_of_read_errors_when_it_holds_a_login() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let rpc_url = format!("http://user:SECRET_PASSWORD@127.0.0.1:{port}/v3/SECRET_API_KEY");
        let mut feed = ChainlinkFeed::new(rpc_url.parse().unwrap());

        let error = format!("{:#}", feed.read().await.unwrap_err());
        assert!(!error.contains("SECRET"), "{error}");
        assert!(error.contains(&format!("127.0.0.1:{port}")), "{error}");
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
}
