// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! The lowest fee the service accepts for a paid query, set in US dollars and turned into GRT
//! with the price of GRT, read every minute. Replicas sharing a database share each price they
//! read through Postgres notifications, so a replica whose reads fail still charges the same fee.

use std::{
    str::FromStr,
    sync::LazyLock,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{ensure, Context};
use bigdecimal::{num_bigint::BigInt, BigDecimal, RoundingMode, ToPrimitive};
use indexer_config::MinQueryFeeConfig;
use indexer_watcher::notifications::{recv_notification, RECONNECT_DELAY};
use prometheus::{register_counter, register_gauge, Counter, Gauge};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sqlx::{postgres::PgListener, PgPool};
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

/// The Postgres notification channel on which replicas share the price of GRT.
const PRICE_CHANNEL: &str = "indexer_service_grt_price";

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

/// A read of Chainlink's GRT/USD price feed, by this replica or another.
#[derive(Clone, Debug, PartialEq)]
struct Price {
    /// The feed's round. A later round holds a newer price.
    round: u128,
    usd_per_grt: BigDecimal,
    read_at: SystemTime,
}

impl Price {
    /// When a minimum from this price stops applying, if no later read replaces it, or `None` if
    /// the read is already too old to use.
    fn applies_until(&self, now: Instant, wall_now: SystemTime) -> Option<Instant> {
        let age = wall_now.duration_since(self.read_at).unwrap_or_default();
        MIN_QUERY_FEE_STALE_AFTER
            .checked_sub(age)
            .filter(|left| !left.is_zero())
            .map(|left| now + left)
    }
}

/// What a replica sends the others on [`PRICE_CHANNEL`].
#[derive(Debug, PartialEq)]
enum Message {
    /// A read of the price of GRT.
    Price(Price),
    /// A replica that has just started asks the others for the price they use.
    Request,
}

/// [`Message`] as JSON, with numbers as text so none loses digits.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Payload {
    Price {
        round: String,
        usd_per_grt: String,
        read_at_ms: u64,
    },
    Request,
}

impl Message {
    fn to_payload(&self) -> String {
        let payload = match self {
            Message::Price(price) => Payload::Price {
                round: price.round.to_string(),
                usd_per_grt: price.usd_per_grt.to_string(),
                read_at_ms: price
                    .read_at
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
            },
            Message::Request => Payload::Request,
        };
        serde_json::to_string(&payload).expect("the payload is plain JSON")
    }

    fn from_payload(payload: &str) -> anyhow::Result<Self> {
        Ok(match serde_json::from_str(payload)? {
            Payload::Price {
                round,
                usd_per_grt,
                read_at_ms,
            } => {
                let usd_per_grt = BigDecimal::from_str(&usd_per_grt)?;
                ensure!(
                    usd_per_grt > BigDecimal::from(0),
                    "a price of {usd_per_grt} US dollars per GRT"
                );
                Message::Price(Price {
                    round: round.parse()?,
                    usd_per_grt,
                    read_at: UNIX_EPOCH + Duration::from_millis(read_at_ms),
                })
            }
            Payload::Request => Message::Request,
        })
    }
}

/// The minimum fee and the minimums it recently replaced, in GRT wei.
#[derive(Clone, Debug, Default, PartialEq)]
struct Minimum {
    /// `None` until the price of GRT has been read.
    current: Option<u128>,
    /// Each minimum replaced within the last [`MIN_QUERY_FEE_GRACE_PERIOD`], with when.
    replaced: Vec<(u128, Instant)>,
    /// When a live minimum stops applying unless another read succeeds. `None` for a fixed price.
    applies_until: Option<Instant>,
    /// The live price `current` comes from. `None` for a fixed price.
    price: Option<Price>,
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

    /// Notes a good read of a live price at `now`, whose minimum applies until `until`.
    fn read_at(mut self, now: Instant, until: Instant) -> Self {
        // The service accepted any fee while reads failed, as it does before the first read.
        if self.is_stale(now) {
            self.replaced.push((MINIMAL_VALUE, now));
        }
        // A replica may share a read older than the last, from the same round.
        self.applies_until = Some(self.applies_until.map_or(until, |later| later.max(until)));
        self
    }

    /// Uses `price`, which gives `minimum` until `until`.
    fn priced_at(self, price: Price, minimum: u128, now: Instant, until: Instant) -> Self {
        let mut minimum = self.changed_to(minimum, now).read_at(now, until);
        minimum.price = Some(price);
        minimum
    }

    /// Whether to use `price` at `now`: it is from the round in use or a later one, or the price
    /// in use has stopped applying.
    fn takes(&self, price: &Price, now: Instant) -> bool {
        match &self.price {
            Some(in_use) if !self.is_stale(now) => price.round >= in_use.round,
            _ => true,
        }
    }

    /// The price in use, to send a replica that asks, while its minimum still applies.
    fn price_to_share(&self, now: Instant) -> Option<Price> {
        self.price.clone().filter(|_| !self.is_stale(now))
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
    /// Starts keeping the minimum up to date, or sets none if `config` is `None`. Replicas that
    /// share `database` share the price of GRT they read.
    pub fn start(
        config: Option<&MinQueryFeeConfig>,
        max_receipt_value: u128,
        database: PgPool,
    ) -> Self {
        let Some(config) = config else {
            tracing::info!("No minimum query fee is set, so the service accepts any fee");
            return Self(watch::channel(Minimum::default()).1);
        };
        // Report 0 until a price is read, so an alert can tell a missing price from a missing series.
        GRT_PRICE_USD.set(0.0);
        MIN_QUERY_FEE_GRT.set(0.0);
        LazyLock::force(&GRT_PRICE_READ_FAILURES);
        let (sender, receiver) = watch::channel(Minimum::default());
        match (&config.rpc_url, &config.fixed_grt_price_usd) {
            (Some(rpc_url), None) => {
                tokio::spawn(follow_other_replicas(
                    database.clone(),
                    config.usd.clone(),
                    sender.clone(),
                ));
                tokio::spawn(keep_up_to_date(
                    config.usd.clone(),
                    ChainlinkFeed::new(rpc_url.clone()),
                    max_receipt_value,
                    sender,
                    database,
                ));
            }
            (None, Some(usd_per_grt)) => {
                set_fixed(&config.usd, usd_per_grt, max_receipt_value, &sender)
            }
            _ => unreachable!("the config allows exactly 1 source for the price of GRT"),
        }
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

/// Sets the minimum from a fixed price of GRT, which never stops applying.
fn set_fixed(
    usd: &BigDecimal,
    usd_per_grt: &BigDecimal,
    max_receipt_value: u128,
    sender: &watch::Sender<Minimum>,
) {
    GRT_PRICE_USD.set(usd_per_grt.to_f64().unwrap_or_default());
    let Some(minimum) = minimum_wei(usd, usd_per_grt) else {
        tracing::error!(%usd, %usd_per_grt, "The minimum query fee is too large to use");
        return;
    };
    MIN_QUERY_FEE_GRT.set(minimum as f64 / WEI_PER_GRT as f64);
    log_if_refuses_every_receipt(minimum, max_receipt_value);
    tracing::info!(
        %usd,
        %usd_per_grt,
        min_query_fee_grt = format_grt(minimum),
        "Minimum query fee set"
    );
    sender.send_modify(|current| {
        *current = std::mem::take(current).changed_to(minimum, Instant::now());
    });
}

/// Reads the price of GRT every minute, uses it, and sends it to the other replicas.
async fn keep_up_to_date(
    usd: BigDecimal,
    mut feed: ChainlinkFeed,
    max_receipt_value: u128,
    sender: watch::Sender<Minimum>,
    database: PgPool,
) {
    let mut first_read = true;
    loop {
        if !first_read {
            sleep(until_next_read(SystemTime::now())).await;
        }
        first_read = false;
        let price = match read_price(&mut feed, GRT_PRICE_READ_TIMEOUT).await {
            Ok(price) => price,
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
                        "Neither this replica nor another has read the price of GRT for 2 \
                        minutes, so the service accepts any fee until a read succeeds"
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
        match use_and_share(&sender, &usd, &database, price.clone()).await {
            Offer::Used => {}
            Offer::Older => tracing::debug!(
                round = price.round,
                "Kept the price of GRT from a later round than this read"
            ),
            Offer::TooLarge => {
                tracing::error!(
                    %usd,
                    usd_per_grt = %price.usd_per_grt,
                    "The minimum query fee is too large to use"
                );
                continue;
            }
        }
        let minimum = sender.borrow().current;
        if let Some(minimum) = minimum {
            log_if_refuses_every_receipt(minimum, max_receipt_value);
        }
    }
}

/// Uses the prices of GRT other replicas read, and sends the price in use to a replica that asks.
async fn follow_other_replicas(database: PgPool, usd: BigDecimal, sender: watch::Sender<Minimum>) {
    let mut listener = loop {
        match listen(&database).await {
            Ok(listener) => break listener,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Could not listen for the price of GRT other replicas read; retrying"
                );
                sleep(RECONNECT_DELAY).await;
            }
        }
    };
    loop {
        let notification = match recv_notification(&mut listener, RECONNECT_DELAY).await {
            Ok(notification) => notification,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "Could not receive the price of GRT other replicas read; retrying"
                );
                sleep(RECONNECT_DELAY).await;
                continue;
            }
        };
        match Message::from_payload(notification.payload()) {
            Ok(Message::Price(price)) => {
                let round = price.round;
                match offer(&sender, &usd, price, "another replica") {
                    Offer::Used | Offer::Older => {}
                    Offer::TooLarge => tracing::warn!(
                        round,
                        "Ignored a price of GRT from another replica that makes the minimum \
                        query fee too large to use"
                    ),
                }
            }
            Ok(Message::Request) => {
                let price = sender.borrow().price_to_share(Instant::now());
                if let Some(price) = price {
                    share(&database, &Message::Price(price)).await;
                }
            }
            Err(error) => tracing::warn!(
                error = format!("{error:#}"),
                payload = notification.payload(),
                "Ignored a message about the price of GRT that could not be read"
            ),
        }
    }
}

/// Listens for what other replicas send, then asks them for the price they use, since a replica
/// that has just started may fail to read it itself.
async fn listen(database: &PgPool) -> sqlx::Result<PgListener> {
    let mut listener = PgListener::connect_with(database).await?;
    listener.listen(PRICE_CHANNEL).await?;
    share(database, &Message::Request).await;
    Ok(listener)
}

/// Uses `price`, read by this replica, and sends it to the other replicas. A read of an earlier
/// round than the price in use still keeps their minimum applying, so it is sent as well.
async fn use_and_share(
    sender: &watch::Sender<Minimum>,
    usd: &BigDecimal,
    database: &PgPool,
    price: Price,
) -> Offer {
    let offered = offer(sender, usd, price.clone(), "this replica");
    if offered != Offer::TooLarge {
        share(database, &Message::Price(price)).await;
    }
    offered
}

/// Sends `message` to every replica that shares `database`, this one included.
async fn share(database: &PgPool, message: &Message) {
    let sent = sqlx::query("SELECT pg_notify($1, $2)")
        .bind(PRICE_CHANNEL)
        .bind(message.to_payload())
        .execute(database)
        .await;
    if let Err(error) = sent {
        tracing::warn!(%error, "Could not share the price of GRT with other replicas");
    }
}

/// What became of a price of GRT offered to a replica.
#[derive(Debug, PartialEq)]
enum Offer {
    Used,
    /// The replica keeps a price from a later round, or the read is too old to use.
    Older,
    /// The price makes the minimum too large to hold in GRT wei.
    TooLarge,
}

/// Uses `price`, read by this replica or another, unless the replica uses a later one.
fn offer(sender: &watch::Sender<Minimum>, usd: &BigDecimal, price: Price, read_by: &str) -> Offer {
    let now = Instant::now();
    let Some(until) = price.applies_until(now, SystemTime::now()) else {
        return Offer::Older;
    };
    let Some(minimum) = minimum_wei(usd, &price.usd_per_grt) else {
        return Offer::TooLarge;
    };
    let usd_per_grt = price.usd_per_grt.clone();
    let mut changed = false;
    let mut used = false;
    sender.send_if_modified(|current| {
        if !current.takes(&price, now) {
            // A good read of an earlier round still shows the price can be read.
            *current = std::mem::take(current).read_at(now, until);
            return false;
        }
        changed = current.current != Some(minimum);
        used = true;
        *current = std::mem::take(current).priced_at(price, minimum, now, until);
        true
    });
    if !used {
        return Offer::Older;
    }
    GRT_PRICE_USD.set(usd_per_grt.to_f64().unwrap_or_default());
    MIN_QUERY_FEE_GRT.set(minimum as f64 / WEI_PER_GRT as f64);
    if changed {
        tracing::info!(
            %usd,
            %usd_per_grt,
            min_query_fee_grt = format_grt(minimum),
            read_by,
            "Minimum query fee set"
        );
    }
    Offer::Used
}

fn log_if_refuses_every_receipt(minimum: u128, max_receipt_value: u128) {
    if refuses_every_receipt(minimum, max_receipt_value) {
        tracing::error!(
            min_query_fee = format_grt(minimum),
            max_receipt_value_grt = format_grt(max_receipt_value),
            "The minimum query fee is at or above service.tap.max_receipt_value_grt, so \
            the service refuses every paid query"
        );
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

/// The price of 1 GRT in US dollars, or an error if `feed` takes longer than `timeout`.
async fn read_price(feed: &mut ChainlinkFeed, timeout: Duration) -> anyhow::Result<Price> {
    tokio::time::timeout(timeout, feed.read())
        .await
        .unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "the price feed did not answer within {timeout:?}"
            ))
        })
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
    async fn read(&mut self) -> anyhow::Result<Price> {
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

    async fn read_unredacted(&mut self) -> anyhow::Result<Price> {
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
        Ok(Price {
            round: round.roundId.to::<u128>(),
            usd_per_grt: BigDecimal::new(answer, decimals.into()),
            read_at: SystemTime::now(),
        })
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
    use sqlx::postgres::PgPoolOptions;
    use wiremock::{matchers::method, Mock, MockServer, Request, ResponseTemplate};

    use super::*;

    fn usd(value: &str) -> BigDecimal {
        BigDecimal::from_str(value).unwrap()
    }

    fn price(round: u128, usd_per_grt: &str, read_at: SystemTime) -> Price {
        Price {
            round,
            usd_per_grt: usd(usd_per_grt),
            read_at,
        }
    }

    /// A database for a service that never connects to it.
    fn unused_database() -> PgPool {
        PgPoolOptions::new()
            .connect_lazy("postgres://127.0.0.1:1/unused")
            .unwrap()
    }

    /// A URL on a port that was just free, so every read from it fails.
    fn closed_port_url(path: &str) -> String {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        format!("http://127.0.0.1:{port}{path}")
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
            .read_at(read, read + MIN_QUERY_FEE_STALE_AFTER);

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
            .read_at(start, start + MIN_QUERY_FEE_STALE_AFTER)
            .changed_to(1_000_000_000, back)
            .read_at(back, back + MIN_QUERY_FEE_STALE_AFTER);
        assert_eq!(minimum.lowest_accepted(back), MINIMAL_VALUE);

        let next_read = back + Duration::from_secs(120);
        let minimum = minimum
            .changed_to(1_000_000_000, next_read)
            .read_at(next_read, next_read + MIN_QUERY_FEE_STALE_AFTER);
        let later = back + MIN_QUERY_FEE_GRACE_PERIOD;
        assert_eq!(minimum.lowest_accepted(later), 1_000_000_000 - 1_000);
    }

    #[test]
    fn the_second_failed_read_in_a_row_reports_that_any_fee_is_accepted() {
        let start = Instant::now();
        let minimum = Minimum::default()
            .changed_to(1_000_000_000, start)
            .read_at(start, start + MIN_QUERY_FEE_STALE_AFTER);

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
        let price = feed.read().await.unwrap();
        assert_eq!(price.usd_per_grt, usd("0.01353404"));
        assert_eq!(price.round, 1);
    }

    #[tokio::test]
    async fn keeps_the_rpc_url_out_of_read_errors() {
        // A port that was just free refuses the connection, and that error names the URL.
        let rpc_url = closed_port_url("/v2/SECRET_API_KEY");
        let port = rpc_url.parse::<Url>().unwrap().port().unwrap();
        let mut feed = ChainlinkFeed::new(rpc_url.parse().unwrap());

        let error = format!("{:#}", feed.read().await.unwrap_err());
        assert!(!error.contains("SECRET_API_KEY"), "{error}");
        assert!(error.contains(&format!("127.0.0.1:{port}")), "{error}");
    }

    #[tokio::test]
    async fn keeps_the_rpc_url_path_out_of_read_errors_when_it_holds_a_login() {
        let rpc_url = closed_port_url("/v3/SECRET_API_KEY")
            .replace("http://", "http://user:SECRET_PASSWORD@");
        let port = rpc_url.parse::<Url>().unwrap().port().unwrap();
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
        let mut feed = ChainlinkFeed::new(server.uri().parse().unwrap());

        let read = read_price(&mut feed, Duration::from_millis(100));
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
        let fee = MinQueryFee::start(Some(&config), u128::MAX, unused_database());
        let mut receiver = fee.0.clone();
        receiver
            .wait_for(|minimum| minimum.current.is_some())
            .await
            .unwrap();
        assert_eq!(fee.cost_model().unwrap(), "default => 0.02;");
    }

    #[test]
    fn a_replica_uses_the_latest_round_any_replica_read() {
        let now = Instant::now();
        let read_at = SystemTime::now();
        let until = now + MIN_QUERY_FEE_STALE_AFTER;
        let minimum =
            Minimum::default().priced_at(price(5, "0.01", read_at), 1_000_000_000, now, until);

        assert!(!minimum.takes(&price(4, "0.02", read_at), now));
        assert!(minimum.takes(&price(5, "0.01", read_at), now));
        assert!(minimum.takes(&price(6, "0.02", read_at), now));
        // Once the minimum stops applying any round is taken, so 1 bad round cannot hold it.
        assert!(minimum.takes(&price(4, "0.02", read_at), until));
    }

    #[test]
    fn a_price_another_replica_read_keeps_the_minimum_applying() {
        // This replica last read the price at `own_read`, and every read of its own failed after.
        let start = Instant::now();
        let read_at = SystemTime::now();
        let own_read = start + Duration::from_secs(600);
        let minimum = Minimum::default()
            .changed_to(1_000_000_000, start)
            .priced_at(
                price(1, "0.01", read_at),
                1_000_000_000,
                own_read,
                own_read + MIN_QUERY_FEE_STALE_AFTER,
            );
        let past_own_reads = own_read + MIN_QUERY_FEE_STALE_AFTER;
        assert_eq!(minimum.lowest_accepted(past_own_reads), MINIMAL_VALUE);

        // Another replica read the same round 2 minutes later.
        let later = own_read + Duration::from_secs(120);
        let shared = price(1, "0.01", read_at + Duration::from_secs(120));
        let until = shared
            .applies_until(later, read_at + Duration::from_secs(120))
            .unwrap();
        let minimum = minimum.priced_at(shared, 1_000_000_000, later, until);
        assert_eq!(
            minimum.lowest_accepted(past_own_reads),
            1_000_000_000 - 1_000
        );
    }

    #[test]
    fn a_good_read_of_an_earlier_round_keeps_the_minimum_applying() {
        let now = Instant::now();
        let wall_now = SystemTime::now();
        let in_use = Minimum::default().priced_at(
            price(2, "0.01", wall_now - Duration::from_secs(100)),
            1_000_000_000,
            now,
            now + Duration::from_secs(30),
        );
        let (sender, _receiver) = watch::channel(in_use);

        // An RPC backend that lags behind serves the round before.
        let offered = offer(
            &sender,
            &usd("0.00001"),
            price(1, "0.02", wall_now),
            "this replica",
        );

        assert_eq!(offered, Offer::Older);
        let minimum = sender.borrow();
        assert_eq!(minimum.price.as_ref().unwrap().round, 2);
        assert!(minimum.applies_until.unwrap() > now + Duration::from_secs(120));
    }

    #[test]
    fn a_shared_price_applies_only_while_its_read_is_recent() {
        let now = Instant::now();
        let wall_now = SystemTime::now();
        let read = |ago: u64| price(1, "0.01", wall_now - Duration::from_secs(ago));

        assert_eq!(
            read(0).applies_until(now, wall_now),
            Some(now + MIN_QUERY_FEE_STALE_AFTER)
        );
        assert_eq!(
            read(100).applies_until(now, wall_now),
            Some(now + MIN_QUERY_FEE_STALE_AFTER - Duration::from_secs(100))
        );
        assert_eq!(
            read(MIN_QUERY_FEE_STALE_AFTER.as_secs()).applies_until(now, wall_now),
            None
        );
    }

    #[test]
    fn replicas_read_the_messages_they_send_each_other() {
        let read_at = UNIX_EPOCH + Duration::from_millis(1_800_000_000_000);
        let latest_possible_round = (1 << 80) - 1;
        for message in [
            Message::Price(price(latest_possible_round, "0.01353404", read_at)),
            Message::Request,
        ] {
            assert_eq!(
                Message::from_payload(&message.to_payload()).unwrap(),
                message
            );
        }

        let no_price = r#"{"kind":"price","round":"1","usd_per_grt":"0","read_at_ms":0}"#;
        assert!(Message::from_payload(no_price).is_err());
        assert!(Message::from_payload("not json").is_err());
    }

    /// The next message on `listener`, or a panic after 10 seconds.
    async fn next_message(listener: &mut PgListener) -> Message {
        let notification = tokio::time::timeout(Duration::from_secs(10), listener.recv())
            .await
            .expect("a message should arrive within 10 seconds")
            .unwrap();
        Message::from_payload(notification.payload()).unwrap()
    }

    async fn listen_as_another_replica(database: &PgPool) -> PgListener {
        let mut listener = PgListener::connect_with(database).await.unwrap();
        listener.listen(PRICE_CHANNEL).await.unwrap();
        listener
    }

    #[tokio::test]
    async fn a_replica_sends_the_others_each_price_it_uses() {
        let test_db = test_assets::setup_shared_test_db().await;
        let mut other_replica = listen_as_another_replica(&test_db.pool).await;
        let (sender, _receiver) = watch::channel(Minimum::default());

        // Messages carry the read time to the millisecond.
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let read = price(
            7,
            "0.01353404",
            UNIX_EPOCH + Duration::from_millis(now_ms as u64),
        );
        let offered = use_and_share(&sender, &usd("0.00001"), &test_db.pool, read.clone()).await;

        assert_eq!(offered, Offer::Used);
        assert_eq!(next_message(&mut other_replica).await, Message::Price(read));
    }

    #[tokio::test]
    async fn a_replica_sends_the_others_a_read_of_an_earlier_round_too() {
        let test_db = test_assets::setup_shared_test_db().await;
        let mut other_replica = listen_as_another_replica(&test_db.pool).await;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let read_at = UNIX_EPOCH + Duration::from_millis(now_ms as u64);
        let now = Instant::now();
        let in_use = Minimum::default().priced_at(
            price(2, "0.01", read_at),
            1_000_000_000,
            now,
            now + MIN_QUERY_FEE_STALE_AFTER,
        );
        let (sender, _receiver) = watch::channel(in_use);

        let earlier = price(1, "0.02", read_at);
        let offered = use_and_share(&sender, &usd("0.00001"), &test_db.pool, earlier.clone()).await;

        assert_eq!(offered, Offer::Older);
        assert_eq!(
            next_message(&mut other_replica).await,
            Message::Price(earlier)
        );
    }

    #[tokio::test]
    async fn a_starting_replica_asks_the_others_for_the_price_they_use() {
        let test_db = test_assets::setup_shared_test_db().await;
        let mut other_replica = listen_as_another_replica(&test_db.pool).await;

        let _listener = listen(&test_db.pool).await.unwrap();

        assert_eq!(next_message(&mut other_replica).await, Message::Request);
    }

    #[tokio::test]
    async fn a_replica_whose_reads_fail_uses_the_price_another_replica_read() {
        let test_db = test_assets::setup_shared_test_db().await;
        let mut observer = listen_as_another_replica(&test_db.pool).await;
        let server = price_feed_rpc(ARBITRUM_ONE_CHAIN_ID).await;
        let config = |rpc_url: String| MinQueryFeeConfig {
            usd: usd("0.00001"),
            rpc_url: Some(rpc_url.parse().unwrap()),
            fixed_grt_price_usd: None,
        };
        let has_minimum = |minimum: &Minimum| minimum.current.is_some();

        let healthy =
            MinQueryFee::start(Some(&config(server.uri())), u128::MAX, test_db.pool.clone());
        // The healthy replica asks for the price once it listens, so it hears the next request.
        while next_message(&mut observer).await != Message::Request {}
        healthy.0.clone().wait_for(has_minimum).await.unwrap();

        let failing = MinQueryFee::start(
            Some(&config(closed_port_url("/rpc"))),
            u128::MAX,
            test_db.pool.clone(),
        );
        tokio::time::timeout(
            Duration::from_secs(10),
            failing.0.clone().wait_for(has_minimum),
        )
        .await
        .expect("the failing replica should receive the price within 10 seconds")
        .unwrap();
        assert_eq!(failing.cost_model(), healthy.cost_model());
        assert!(!failing.0.borrow().is_stale(Instant::now()));
    }
}
