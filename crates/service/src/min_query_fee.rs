// Copyright 2023-, Edge & Node, GraphOps, and Semiotic Labs.
// SPDX-License-Identifier: Apache-2.0

//! The lowest fee the service accepts for a paid query. The indexer sets it in US dollars, along
//! with the price of GRT that turns it into GRT.

use std::{sync::LazyLock, time::Instant};

use bigdecimal::{BigDecimal, RoundingMode, ToPrimitive};
use indexer_config::MinQueryFeeConfig;
use prometheus::{register_gauge, Gauge};

use crate::constants::MIN_QUERY_FEE_GRACE_PERIOD;

/// The lowest value any receipt may carry, in GRT wei.
const MINIMAL_VALUE: u128 = 1;

/// Gateways turn the published minimum into wei with floating-point maths, which can land a few
/// wei short of it. A receipt may therefore fall short of it by up to 1 part in this many.
const TOLERANCE: u128 = 1_000_000;

const WEI_PER_GRT: u128 = 1_000_000_000_000_000_000;

static MIN_QUERY_FEE_GRT: LazyLock<Gauge> = LazyLock::new(|| {
    register_gauge!(
        "indexer_min_query_fee_grt",
        "Minimum query fee in GRT served to gateways"
    )
    .unwrap()
});

/// The minimum fee in GRT wei, and when it starts to apply.
#[derive(Clone, Copy, Debug)]
struct Minimum {
    wei: u128,
    applies_from: Instant,
}

impl Minimum {
    /// A minimum set at `now`. A gateway can take up to [`MIN_QUERY_FEE_GRACE_PERIOD`] to see
    /// it, so until then the service goes on accepting any fee.
    fn set_at(wei: u128, now: Instant) -> Self {
        Self {
            wei,
            applies_from: now + MIN_QUERY_FEE_GRACE_PERIOD,
        }
    }

    /// The lowest receipt value to accept at `now`.
    fn lowest_accepted(&self, now: Instant) -> u128 {
        if now < self.applies_from {
            return MINIMAL_VALUE;
        }
        (self.wei - self.wei / TOLERANCE).max(MINIMAL_VALUE)
    }
}

/// The minimum fee for a paid query, if the indexer set one.
#[derive(Clone)]
pub struct MinQueryFee(Option<Minimum>);

impl MinQueryFee {
    /// Turns the minimum in `config` into GRT, or sets none if `config` is `None`.
    pub fn start(config: Option<&MinQueryFeeConfig>, max_receipt_value: u128) -> Self {
        let Some(config) = config else {
            tracing::info!("No minimum query fee is set, so the service accepts any fee");
            return Self(None);
        };
        let usd = &config.usd;
        let usd_per_grt = &config.fixed_grt_price_usd;
        let Some(minimum) = minimum_wei(usd, usd_per_grt) else {
            tracing::error!(
                %usd,
                %usd_per_grt,
                "The minimum query fee is too large to use, so the service accepts any fee"
            );
            return Self(None);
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
        tracing::info!(
            %usd,
            %usd_per_grt,
            min_query_fee_grt = format_grt(minimum),
            "Minimum query fee set"
        );
        Self(Some(Minimum::set_at(minimum, Instant::now())))
    }

    /// The lowest receipt value to accept now, in GRT wei.
    pub fn lowest_accepted(&self) -> u128 {
        self.0.map_or(MINIMAL_VALUE, |minimum| {
            minimum.lowest_accepted(Instant::now())
        })
    }

    /// The minimum as a cost model that gateways read, or `None` if the indexer set none.
    pub fn cost_model(&self) -> Option<String> {
        self.0.map(|minimum| cost_model(minimum.wei))
    }

    /// A minimum of `wei` that applies in full.
    #[cfg(test)]
    pub fn fixed_for_test(wei: u128) -> Self {
        let now = Instant::now();
        Self(Some(Minimum {
            wei,
            applies_from: now,
        }))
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
        let minimum = Minimum::set_at(1_000_000_000, start);

        assert_eq!(minimum.lowest_accepted(start), MINIMAL_VALUE);
        let later = start + MIN_QUERY_FEE_GRACE_PERIOD;
        assert_eq!(minimum.lowest_accepted(later), 1_000_000_000 - 1_000);
    }

    #[test]
    fn a_minimum_at_the_receipt_value_cap_refuses_every_receipt() {
        assert!(refuses_every_receipt(1_000, 1_000));
        assert!(refuses_every_receipt(1_001, 1_000));
        assert!(!refuses_every_receipt(999, 1_000));
    }

    #[test]
    fn no_minimum_accepts_any_fee_but_zero() {
        let fee = MinQueryFee::start(None, u128::MAX);
        assert_eq!(fee.lowest_accepted(), 1);
        assert_eq!(fee.cost_model(), None);
    }

    #[test]
    fn a_fixed_price_sets_the_minimum() {
        let config = MinQueryFeeConfig {
            usd: usd("0.01"),
            fixed_grt_price_usd: usd("0.5"),
        };
        let fee = MinQueryFee::start(Some(&config), u128::MAX);
        assert_eq!(fee.cost_model().unwrap(), "default => 0.02;");
    }
}
